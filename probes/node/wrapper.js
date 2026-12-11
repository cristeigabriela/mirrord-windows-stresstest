// A Node CLI that wraps `mirrord exec`, the way dev tools do, then ends it by killing only mirrord.
//
// The tree it builds, all with inherited stdio (the wrapper's own stdout and stderr):
//   node wrapper.js
//     mirrord exec -f CONFIG --injection-method M -- cmd.exe /d /s /c "node child-server.js"
//       cmd.exe                  the shell npm runs a script in
//         node child-server.js   listens on 127.0.0.1, writes its pid to a file under --root
//
// Presses on: whether ending the root mirrord process ends the whole tree it started. A tool
// that wraps mirrord stops it by killing the one process it spawned; if the app's server
// outlives that, it keeps its port and the tool's stdout, and the next start fails.
//
// Steps: spawn mirrord, wait for the server's info file, connect to the server and hold a
// request open (GET /hold), kill the mirrord process by the pid this wrapper spawned, then wait
// for the held connection to drop and for the server and its cmd.exe to be gone.
//
// Pass: the server answers, and within --max-s of the kill, mirrord, cmd.exe and the server have
// all exited. If any outlives the deadline, it fails, then ends the leftovers by their recorded
// pids, so nothing keeps running after it.
//
// The harness runs this without mirrord around it: the wrapper starts mirrord itself.
//   node wrapper.js --mirrord PATH --config PATH --injection-method M --root DIR
//                   [--max-s 15] [--start-timeout-s 120]
// --config should keep file access local (the server reads child-server.js and writes the info
// file under --root). `node` on cmd.exe's PATH is this wrapper's own node, as npm arranges it.

'use strict';

const fs = require('fs');
const net = require('net');
const path = require('path');
const { spawn } = require('child_process');
const { performance } = require('perf_hooks');
const common = require('./common');

const PROBE = 'node-wrapper';
const HOST = '127.0.0.1';
const POLL_MS = 50;
// Slack for the steps around the two bounded waits, before the whole probe gives up.
const DEADLINE_SLACK_MS = 30000;
// The server's own deadline, past which it exits even if nothing killed it.
const SERVER_MAX_MS = 300000;

function parseArgs(argv) {
  const options = { mirrord: null, config: null, method: null, root: null, maxS: 15, startTimeoutS: 120 };
  for (let index = 0; index < argv.length; index += 1) {
    const name = argv[index];
    const value = () => {
      index += 1;
      if (index >= argv.length) throw new Error(`${name} needs a value`);
      return argv[index];
    };
    if (name === '--mirrord') options.mirrord = value();
    else if (name === '--config') options.config = value();
    else if (name === '--injection-method') options.method = value();
    else if (name === '--root') options.root = value();
    else if (name === '--max-s') options.maxS = Number(value());
    else if (name === '--start-timeout-s') options.startTimeoutS = Number(value());
    else throw new Error(`unknown argument ${name}`);
  }
  for (const [flag, key] of [['--mirrord', 'mirrord'], ['--config', 'config'], ['--injection-method', 'method'], ['--root', 'root']]) {
    if (!options[key]) throw new Error(`${flag} is required`);
  }
  if (!fs.existsSync(options.mirrord)) throw new Error(`--mirrord ${options.mirrord} doesn't exist`);
  if (!fs.existsSync(options.root)) throw new Error(`--root ${options.root} doesn't exist`);
  if (!(options.maxS > 0)) throw new Error('--max-s must be more than 0');
  if (!(options.startTimeoutS > 0)) throw new Error('--start-timeout-s must be more than 0');
  return options;
}

// This process's environment, with node's folder first on PATH (npm does the same for scripts).
function childEnv(infoPath) {
  const env = { ...process.env, MWST_SERVER_INFO: infoPath, MWST_SERVER_MAX_MS: String(SERVER_MAX_MS) };
  // Windows keeps the name's own case, often "Path"; reuse it so there's only one.
  const pathKey = Object.keys(env).find((key) => key.toUpperCase() === 'PATH') || 'PATH';
  env[pathKey] = `${path.dirname(process.execPath)}${path.delimiter}${env[pathKey] || ''}`;
  return env;
}

function isAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    // EPERM: it exists, but this process may not open it.
    return error.code === 'EPERM';
  }
}

function delay(ms) {
  return new Promise((resolve) => { setTimeout(resolve, ms); });
}

// True once `pid` has exited, false if it's still running at `deadline` (a performance.now() time).
// Node can't wait on another process's handle, so this checks every POLL_MS.
async function waitGone(pid, deadline) {
  while (isAlive(pid)) {
    if (performance.now() >= deadline) return false;
    await delay(POLL_MS);
  }
  return true;
}

// `promise`'s value, or `fallback` if it hasn't settled by `deadline`.
function until(promise, deadline, fallback) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => resolve(fallback), Math.max(0, deadline - performance.now()));
    promise.then(
      (value) => { clearTimeout(timer); resolve(value); },
      (error) => { clearTimeout(timer); reject(error); },
    );
  });
}

// The server's info, once its file appears; watched, not polled. `cancel()` stops the watch.
function watchForInfo(infoPath, timeoutMs) {
  let cancel;
  const info = new Promise((resolve, reject) => {
    let watcher = null;
    let finished = false;
    const finish = (error, value) => {
      if (finished) return;
      finished = true;
      clearTimeout(timer);
      if (watcher) watcher.close();
      if (error) reject(error);
      else resolve(value);
    };
    const tryRead = () => {
      let text;
      try {
        text = fs.readFileSync(infoPath, 'utf8');
      } catch (error) {
        if (error.code === 'ENOENT') return;
        finish(error);
        return;
      }
      finish(null, JSON.parse(text));
    };
    const timer = setTimeout(
      () => finish(new Error(`the server wrote no ${path.basename(infoPath)} within ${timeoutMs} ms`)),
      timeoutMs,
    );
    cancel = () => finish(null, null);
    watcher = fs.watch(path.dirname(infoPath), (event, name) => {
      if (name === path.basename(infoPath)) tryRead();
    });
    // The file may already be there before the watch started.
    tryRead();
  });
  return { info, cancel };
}

// Connect, send GET /hold, and resolve once the server's pid line comes back.
// `closed` settles when the connection drops, which the server's exit causes.
function holdConnection(port, expectedPid, timeoutMs) {
  return new Promise((resolve, reject) => {
    const socket = net.connect({ host: HOST, port });
    const closed = new Promise((settle) => { socket.once('close', settle); });
    let seen = '';
    let lastError = null;
    const timer = setTimeout(() => {
      socket.destroy();
      reject(new Error(`no answer on /hold within ${timeoutMs} ms; saw ${JSON.stringify(seen)}`));
    }, timeoutMs);
    // The 'close' that follows any error is what the wrapper checks.
    socket.on('error', (error) => { lastError = error; });
    socket.on('connect', () => socket.write(`GET /hold HTTP/1.1\r\nHost: ${HOST}:${port}\r\n\r\n`));
    socket.on('data', (chunk) => {
      seen += chunk.toString();
      const line = /child-server pid=(\d+)\n/.exec(seen);
      if (!line) return;
      clearTimeout(timer);
      if (Number(line[1]) !== expectedPid) {
        socket.destroy();
        reject(new Error(`/hold answered pid ${line[1]}, the info file says ${expectedPid}`));
        return;
      }
      resolve({ socket, closed });
    });
    socket.once('close', () => {
      clearTimeout(timer);
      const why = lastError ? `: ${lastError.message}` : '';
      reject(new Error(`the connection to ${HOST}:${port} closed before the pid line${why}; saw ${JSON.stringify(seen)}`));
    });
  });
}

async function run(checks, options) {
  const infoPath = path.join(options.root, `child-server-${process.pid}.json`);
  fs.rmSync(infoPath, { force: true });
  const args = [
    'exec', '-f', options.config, '--injection-method', options.method,
    '--', 'cmd.exe', '/d', '/s', '/c', 'node child-server.js',
  ];
  const started = performance.now();
  // cwd: the server's folder, so the script line is npm's plain `node child-server.js`.
  const mirrord = spawn(options.mirrord, args, {
    stdio: 'inherit', windowsHide: true, cwd: __dirname, env: childEnv(infoPath),
  });
  let mirrordExit = null;
  const exited = new Promise((resolve) => {
    mirrord.once('exit', (code, signal) => {
      mirrordExit = { code, signal };
      resolve(mirrordExit);
    });
  });
  mirrord.once('error', (error) => checks.fail(`mirrord: failed to start: ${error.message}`));

  let info;
  let held;
  try {
    // Wait for the server, unless mirrord ends first.
    const watch = watchForInfo(infoPath, options.startTimeoutS * 1000);
    const first = await Promise.race([
      watch.info.then((value) => ({ info: value })),
      exited.then((exit) => ({ exit })),
    ]);
    if (first.exit) {
      watch.cancel();
      throw new Error(`mirrord exited (code ${first.exit.code}, signal ${first.exit.signal}) before the server was listening`);
    }
    info = first.info;
    held = await holdConnection(info.port, info.pid, options.startTimeoutS * 1000);
    if (mirrordExit) throw new Error(`mirrord exited (code ${mirrordExit.code}) while its server was still up`);
  } catch (error) {
    // Don't leave the tree running behind a failed start.
    if (!mirrordExit) mirrord.kill();
    throw error;
  }
  const startMs = Math.round(performance.now() - started);
  common.writeLine(common.STDOUT_FD, `server pid=${info.pid} cmd pid=${info.ppid} mirrord pid=${mirrord.pid} port=${info.port}`);
  common.writeLine(common.STDOUT_FD, `metric start_ms=${startMs}`);

  // The one kill: the root mirrord process, by the pid this wrapper spawned (TerminateProcess).
  const killedAt = performance.now();
  mirrord.kill();
  const deadline = killedAt + options.maxS * 1000;

  const dropped = await until(held.closed.then(() => true), deadline, false);
  const mirrordGone = await until(exited.then(() => true), deadline, false);
  const serverGone = await waitGone(info.pid, deadline);
  const cmdGone = await waitGone(info.ppid, deadline);
  const treeExitMs = Math.round(performance.now() - killedAt);

  const survivors = [];
  if (!mirrordGone) survivors.push(`mirrord pid ${mirrord.pid}`);
  if (!cmdGone) survivors.push(`cmd.exe pid ${info.ppid}`);
  if (!serverGone) survivors.push(`child-server pid ${info.pid}`);
  if (survivors.length > 0) {
    checks.fail(`${options.maxS} s after killing mirrord, still running: ${survivors.join(', ')}`);
    if (!dropped) checks.fail(`the held connection to the server on port ${info.port} is still open`);
    // End what's left of this wrapper's own tree, by the pids it recorded.
    for (const pid of [info.pid, info.ppid]) {
      if (isAlive(pid)) {
        try { process.kill(pid); } catch (error) { checks.fail(`ending leftover pid ${pid}: ${error.message}`); }
      }
    }
  } else {
    held.socket.destroy();
    common.writeLine(common.STDOUT_FD, `metric tree_exit_ms=${treeExitMs}`);
  }
  fs.rmSync(infoPath, { force: true });
  return { treeExitMs };
}

async function main() {
  let options;
  try {
    options = parseArgs(process.argv.slice(2));
  } catch (error) {
    common.writeLine(common.STDERR_FD, `FAIL ${PROBE}: setup: ${error.message}`);
    process.exitCode = common.EXIT_SETUP_ERROR;
    return;
  }
  common.armDeadline(PROBE, (options.startTimeoutS + options.maxS) * 1000 + DEADLINE_SLACK_MS);
  const checks = new common.Checks(PROBE, common.LayerBanner.STRICT);
  let result = null;
  try {
    result = await run(checks, options);
  } catch (error) {
    checks.fail(error.message);
  }
  if (!checks.report()) {
    process.exit(common.EXIT_CHECK_FAILED);
  }
  common.writeLine(
    common.STDOUT_FD,
    `ok ${PROBE} method=${options.method} tree_exit_ms=${result.treeExitMs} max_s=${options.maxS}`,
  );
  // Nothing of the tree is left to wait for; don't let a handle keep this process up.
  process.exit(common.EXIT_OK);
}

main();
