// A tiny HTTP server: the "npm run dev" end of wrapper.js's process tree.
//
// Runs as `node child-server.js` with no arguments, the way an npm script starts it, so it takes
// its settings from the environment:
//   MWST_SERVER_INFO     file to write {"pid", "ppid", "port"} to once listening (required)
//   MWST_SERVER_PORT     port on 127.0.0.1 (default 0: any free port)
//   MWST_SERVER_MAX_MS   its own deadline (default 300000), so a tree that outlives its kill
//                        still ends
//
// GET /hold answers one line, `child-server pid=<pid>`, and never ends the response: a client
// holding it sees the connection drop the moment this process ends. Any other path answers
// `child-server pid=<pid> path=<path>` and closes.

'use strict';

const fs = require('fs');
const http = require('http');
const common = require('./common');

const PROBE = 'child-server';
const DEFAULT_MAX_MS = 300000;
const HOST = '127.0.0.1';

function main() {
  const infoPath = process.env.MWST_SERVER_INFO;
  const port = Number(process.env.MWST_SERVER_PORT || 0);
  const maxMs = Number(process.env.MWST_SERVER_MAX_MS || DEFAULT_MAX_MS);
  if (!infoPath) {
    common.writeLine(common.STDERR_FD, `FAIL ${PROBE}: setup: MWST_SERVER_INFO isn't set`);
    process.exitCode = common.EXIT_SETUP_ERROR;
    return;
  }
  common.armDeadline(PROBE, maxMs);

  const server = http.createServer((request, response) => {
    response.writeHead(200, { 'Content-Type': 'text/plain' });
    if (request.url === '/hold') {
      response.write(`child-server pid=${process.pid}\n`);
      return;
    }
    response.end(`child-server pid=${process.pid} path=${request.url}\n`);
  });
  server.on('error', (error) => {
    common.writeLine(common.STDERR_FD, `FAIL ${PROBE}: listen on ${HOST}:${port}: ${error.message}`);
    process.exit(common.EXIT_CHECK_FAILED);
  });
  server.listen(port, HOST, () => {
    const info = { pid: process.pid, ppid: process.ppid, port: server.address().port };
    // Written whole, then renamed, so a reader never sees half a file.
    const partial = `${infoPath}.partial`;
    fs.writeFileSync(partial, JSON.stringify(info));
    fs.renameSync(partial, infoPath);
    common.writeLine(common.STDOUT_FD, `child-server listening on ${HOST}:${info.port} pid=${info.pid}`);
  });
}

main();
