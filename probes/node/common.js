// Shared by tree.js and inner.js: running a child with piped stdio, and recording what failed.
//
// Output goes through fs.writeSync, so every line is out before the process exits, whatever
// stdout is connected to; process.stdout may buffer writes depending on that.

'use strict';

const fs = require('fs');
const { performance } = require('perf_hooks');

const EXIT_OK = 0;
const EXIT_CHECK_FAILED = 1;
const EXIT_SETUP_ERROR = 2;
const STDOUT_FD = 1;
const STDERR_FD = 2;

// The line mirrord 3.296.0's layer writes to every injected child's stderr, even with no MIRRORD_LOG.
const LAYER_BANNER_LINE = /^mirrord-layer initializing file logger for process .*(?:\r?\n|$)/gm;
const TOLERATE_BANNER_FLAG = '--tolerate-layer-banner';

// What to do with the layer's logger banner in a child's stderr.
const LayerBanner = Object.freeze({
  // Any stderr byte fails: mirrord must not add output to a child.
  STRICT: 'strict',
  // Drop banner lines first, so the tree and exit checks still run on releases that print it.
  TOLERATED: 'tolerated',
});

function writeLine(fd, text) {
  fs.writeSync(fd, `${text}\n`);
}

// Collects failures, banner lines and spawn() timings for one process.
class Checks {
  constructor(probe, banner) {
    this.probe = probe;
    this.banner = banner;
    this.failures = [];
    this.bannerLines = 0;
    this.spawnMs = [];
  }

  fail(message) {
    this.failures.push(message);
  }

  expectEqual(label, what, expected, seen) {
    if (expected !== seen) {
      this.fail(`${label}: ${what} expected ${JSON.stringify(expected)}, saw ${JSON.stringify(seen)}`);
    }
  }

  expectEmptyStderr(label, stderr) {
    let rest = stderr;
    if (this.banner === LayerBanner.TOLERATED) {
      rest = stderr.replace(LAYER_BANNER_LINE, () => {
        this.bannerLines += 1;
        return '';
      });
    }
    if (rest.length > 0) {
      this.fail(`${label}: stderr expected empty, saw ${rest.length} chars: ${JSON.stringify(rest.slice(0, 400))}`);
    }
  }

  // Print every failure; true when there were none.
  report() {
    for (const failure of this.failures) {
      writeLine(STDERR_FD, `FAIL ${this.probe}: ${failure}`);
    }
    return this.failures.length === 0;
  }
}

// Start a child with `start()` (spawn, exec, execFile or fork), then wait for it to close.
//
// The spawn() call itself is timed: libuv's CreateProcess runs inside it, mirrord's hook included.
// `onChild` runs right after the start, e.g. to send an IPC message.
function runChild(checks, label, start, timeoutMs, onChild) {
  return new Promise((resolve) => {
    const started = performance.now();
    let child;
    try {
      child = start();
    } catch (error) {
      checks.fail(`${label}: failed to start: ${error.message}`);
      resolve(null);
      return;
    }
    checks.spawnMs.push(performance.now() - started);
    const result = { pid: child.pid, stdout: '', stderr: '', code: null, signal: null, timedOut: false };
    if (child.stdout) child.stdout.on('data', (chunk) => { result.stdout += chunk.toString(); });
    if (child.stderr) child.stderr.on('data', (chunk) => { result.stderr += chunk.toString(); });
    const timer = setTimeout(() => {
      result.timedOut = true;
      checks.fail(`${label}: pid ${child.pid} still running after ${timeoutMs} ms`);
      child.kill();
    }, timeoutMs);
    child.on('error', (error) => checks.fail(`${label}: ${error.message}`));
    child.on('close', (code, signal) => {
      clearTimeout(timer);
      result.code = code;
      result.signal = signal;
      resolve(result);
    });
    if (onChild) onChild(child);
  });
}

// Fail the process if it's still running at its deadline; unref'd, so it never keeps it alive.
function armDeadline(probe, timeoutMs) {
  const timer = setTimeout(() => {
    writeLine(STDERR_FD, `FAIL ${probe}: still running at the ${timeoutMs} ms deadline`);
    process.exit(EXIT_CHECK_FAILED);
  }, timeoutMs);
  timer.unref();
}

function bannerFromArgs(args) {
  return args.includes(TOLERATE_BANNER_FLAG) ? LayerBanner.TOLERATED : LayerBanner.STRICT;
}

module.exports = {
  EXIT_OK,
  EXIT_CHECK_FAILED,
  EXIT_SETUP_ERROR,
  STDOUT_FD,
  STDERR_FD,
  TOLERATE_BANNER_FLAG,
  LayerBanner,
  Checks,
  armDeadline,
  bannerFromArgs,
  runChild,
  writeLine,
};
