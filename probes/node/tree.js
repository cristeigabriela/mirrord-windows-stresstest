// Node process trees the way npm and build tools make them on Windows.
//
// Presses on: mirrord's CreateProcess hook through cmd.exe hops (node -> cmd -> node -> ...),
// every child_process API (spawn, exec, execFile, spawnSync, fork with IPC), and many spawns at once.
//
// Pass: every level of the tree reports back with exit 0, each API's child prints and exits
// exactly as told, the IPC message comes back doubled, every child's stderr is empty, and the
// 16 concurrent children exit with their own codes. `--tolerate-layer-banner` drops the layer's
// logger banner from stderr first; nothing else.

'use strict';

const path = require('path');
const { exec, execFile, fork, spawn, spawnSync } = require('child_process');
const { performance } = require('perf_hooks');
const common = require('./common');

const PROBE = 'node-tree';
const INNER = path.join(__dirname, 'inner.js');
const IPC_VALUE = 21;
const SYNC_EXIT_CODE = 4;

function parseArgs(argv) {
  const options = { depth: 3, concurrent: 16, timeoutMs: 60000, banner: common.LayerBanner.STRICT };
  for (let index = 0; index < argv.length; index += 1) {
    const name = argv[index];
    if (name === common.TOLERATE_BANNER_FLAG) options.banner = common.LayerBanner.TOLERATED;
    else if (name === '--depth') options.depth = Number(argv[++index]);
    else if (name === '--concurrent') options.concurrent = Number(argv[++index]);
    else if (name === '--timeout-ms') options.timeoutMs = Number(argv[++index]);
    // Accepted like every probe's; this one writes nothing.
    else if (name === '--root') index += 1;
    else throw new Error(`unknown argument ${name}`);
  }
  if (!Number.isInteger(options.depth) || options.depth < 1) throw new Error('--depth must be 1 or more');
  return options;
}

const hidden = { windowsHide: true };
const piped = { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] };

async function checkTree(checks, options) {
  const label = 'tree';
  const flags = options.banner === common.LayerBanner.TOLERATED ? ` ${common.TOLERATE_BANNER_FLAG}` : '';
  const command = `"${process.execPath}" "${INNER}" ${options.depth - 1} --timeout-ms ${options.timeoutMs}${flags}`;
  // shell: true is `cmd.exe /d /s /c "<command>"`, the command line npm builds for a script.
  const child = await common.runChild(
    checks, label, () => spawn(command, { ...piped, shell: true }), options.timeoutMs,
  );
  if (!child) return 0;
  checks.expectEmptyStderr(label, child.stderr);
  checks.expectEqual(label, 'exit code', 0, child.code);
  const line = /^level (\d+) ok banner_lines=(\d+)\n$/.exec(child.stdout);
  if (!line || Number(line[1]) !== options.depth - 1) {
    checks.fail(`${label}: stdout expected "level ${options.depth - 1} ok banner_lines=<n>", saw ${JSON.stringify(child.stdout)}`);
    return 0;
  }
  checks.bannerLines += Number(line[2]);
  return options.depth;
}

async function checkExec(checks, options) {
  const label = 'exec';
  const child = await common.runChild(
    checks, label, () => exec(`"${process.execPath}" -p 6*7`, hidden), options.timeoutMs,
  );
  if (!child) return;
  checks.expectEqual(label, 'stdout', '42\n', child.stdout);
  checks.expectEmptyStderr(label, child.stderr);
  checks.expectEqual(label, 'exit code', 0, child.code);
}

async function checkExecFile(checks, options) {
  const label = 'execFile';
  const child = await common.runChild(
    checks, label, () => execFile(process.execPath, ['-p', '6*7'], hidden), options.timeoutMs,
  );
  if (!child) return;
  checks.expectEqual(label, 'stdout', '42\n', child.stdout);
  checks.expectEmptyStderr(label, child.stderr);
  checks.expectEqual(label, 'exit code', 0, child.code);
}

function checkSpawnSync(checks, options) {
  const label = 'spawnSync';
  const started = performance.now();
  const child = spawnSync(
    process.execPath,
    ['-e', `process.stdout.write('sync'); process.exit(${SYNC_EXIT_CODE})`],
    { ...piped, timeout: options.timeoutMs, encoding: 'utf8' },
  );
  checks.spawnMs.push(performance.now() - started);
  if (child.error) {
    checks.fail(`${label}: ${child.error.message}`);
    return;
  }
  checks.expectEqual(label, 'stdout', 'sync', child.stdout);
  checks.expectEmptyStderr(label, child.stderr);
  checks.expectEqual(label, 'exit code', SYNC_EXIT_CODE, child.status);
}

async function checkFork(checks, options) {
  const label = 'fork';
  let reply = null;
  const child = await common.runChild(
    checks,
    label,
    // silent: true pipes the child's stdio, so its stderr can be checked like the others'.
    () => fork(INNER, ['ipc'], { silent: true, windowsHide: true }),
    options.timeoutMs,
    (forked) => {
      forked.once('message', (message) => { reply = message; });
      forked.send({ value: IPC_VALUE });
    },
  );
  if (!child) return;
  checks.expectEqual(label, 'IPC reply', JSON.stringify({ echo: IPC_VALUE * 2 }), JSON.stringify(reply));
  checks.expectEqual(label, 'stdout', '', child.stdout);
  checks.expectEmptyStderr(label, child.stderr);
  checks.expectEqual(label, 'exit code', 0, child.code);
}

async function checkConcurrent(checks, options) {
  const children = [];
  for (let index = 0; index < options.concurrent; index += 1) {
    const label = `concurrent ${index}`;
    const running = common.runChild(
      checks, label, () => spawn(process.execPath, ['-e', `process.exit(${index % 5})`], piped), options.timeoutMs,
    ).then((child) => {
      if (!child) return;
      checks.expectEmptyStderr(label, child.stderr);
      checks.expectEqual(label, 'exit code', index % 5, child.code);
    });
    children.push(running);
  }
  await Promise.all(children);
}

function percentile(values, fraction) {
  if (values.length === 0) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.min(sorted.length - 1, Math.ceil(fraction * sorted.length) - 1)];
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
  // Twice a child's timeout, so a stuck child is reported by name before the whole probe gives up.
  common.armDeadline(PROBE, 2 * options.timeoutMs);
  const started = performance.now();
  const checks = new common.Checks(PROBE, options.banner);

  const levels = await checkTree(checks, options);
  await checkExec(checks, options);
  await checkExecFile(checks, options);
  checkSpawnSync(checks, options);
  await checkFork(checks, options);
  await checkConcurrent(checks, options);

  common.writeLine(common.STDOUT_FD, `metric elapsed_ms=${Math.round(performance.now() - started)}`);
  common.writeLine(common.STDOUT_FD, `metric spawn_ms_p95=${Math.round(percentile(checks.spawnMs, 0.95))}`);
  if (options.banner === common.LayerBanner.TOLERATED) {
    common.writeLine(common.STDOUT_FD, `metric stderr_banner_lines=${checks.bannerLines}`);
  }
  if (!checks.report()) {
    process.exitCode = common.EXIT_CHECK_FAILED;
    return;
  }
  common.writeLine(
    common.STDOUT_FD,
    `ok ${PROBE} depth=${levels} apis=spawn,exec,execFile,spawnSync,fork concurrent=${options.concurrent} ipc=ok`,
  );
}

main();
