// One level of tree.js's process tree, and its IPC echo child.
//
// `inner.js <depth>`: at depth 0, print `level 0 ok banner_lines=0`. Above 0, start
// `cmd /d /s /c "node inner.js <depth-1>"` the way npm runs scripts, with piped stdio, check the
// child's one line and exit code, then print `level <depth> ok banner_lines=<n>`, where n counts
// layer banner lines dropped in this subtree. Any failure goes to stderr with exit 1, so the
// level above sees it in the stderr it checks.
//
// `inner.js ipc`: the fork() child. Answer one `{ value }` message with `{ echo: value * 2 }`.

'use strict';

const { spawn } = require('child_process');
const common = require('./common');

const PROBE = 'node-inner';
const DEFAULT_TIMEOUT_MS = 60000;

function argValue(args, name, fallback) {
  const index = args.indexOf(name);
  return index >= 0 ? Number(args[index + 1]) : fallback;
}

function runIpcEcho() {
  common.armDeadline(PROBE, DEFAULT_TIMEOUT_MS);
  process.once('message', (message) => {
    process.send({ echo: message.value * 2 }, () => process.disconnect());
  });
}

async function runLevel(args) {
  const depth = Number(args[0]);
  const timeoutMs = argValue(args, '--timeout-ms', DEFAULT_TIMEOUT_MS);
  if (!Number.isInteger(depth) || depth < 0) {
    common.writeLine(common.STDERR_FD, `FAIL ${PROBE}: setup: depth must be a whole number, saw ${args[0]}`);
    process.exitCode = common.EXIT_SETUP_ERROR;
    return;
  }
  common.armDeadline(PROBE, timeoutMs);
  if (depth === 0) {
    common.writeLine(common.STDOUT_FD, 'level 0 ok banner_lines=0');
    return;
  }

  const checks = new common.Checks(PROBE, common.bannerFromArgs(args));
  const label = `level ${depth}`;
  const flags = checks.banner === common.LayerBanner.TOLERATED ? ` ${common.TOLERATE_BANNER_FLAG}` : '';
  const command = `"${process.execPath}" "${__filename}" ${depth - 1} --timeout-ms ${timeoutMs}${flags}`;
  // shell: true is `cmd.exe /d /s /c "<command>"`, the command line npm builds for a script.
  const child = await common.runChild(
    checks,
    label,
    () => spawn(command, { shell: true, windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] }),
    timeoutMs,
  );
  let below = 0;
  if (child) {
    const line = /^level (\d+) ok banner_lines=(\d+)\n$/.exec(child.stdout);
    if (!line || Number(line[1]) !== depth - 1) {
      checks.fail(`${label}: child stdout expected "level ${depth - 1} ok banner_lines=<n>", saw ${JSON.stringify(child.stdout)}`);
    } else {
      below = Number(line[2]);
    }
    checks.expectEmptyStderr(label, child.stderr);
    checks.expectEqual(label, 'exit code', 0, child.code);
  }
  if (!checks.report()) {
    process.exitCode = common.EXIT_CHECK_FAILED;
    return;
  }
  common.writeLine(common.STDOUT_FD, `level ${depth} ok banner_lines=${below + checks.bannerLines}`);
}

const args = process.argv.slice(2);
if (args[0] === 'ipc') {
  runIpcEcho();
} else {
  runLevel(args);
}
