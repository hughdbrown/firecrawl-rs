// The interact sandbox's only process with a channel out of the container: a frame protocol on
// stdin/stdout (the container has no network). It runs code on request, and turns local TCP
// connections into multiplexed streams that ferrocrawl serves:
//
//   127.0.0.1:9222  the session's filtered CDP endpoint
//   127.0.0.1:3128  the fc-egress proxy
//
// Frame: u32 length (of everything after it), u8 type, u32 id, payload. Big endian.
// The protocol is described in crates/fc-interact/src/sandbox/frames.rs. ferrocrawl treats every
// frame sent from here as untrusted: sandboxed code shares this process's user.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';

const RUN = 1, KILL = 2, DATA = 3, END = 4, RESET = 5;
const READY = 16, STDOUT = 17, STDERR = 18, EXIT = 19, OPEN = 20;
const SERVICES = [{ kind: 0, port: 9222 }, { kind: 1, port: 3128 }];
const MAX_FRAME = 1024 * 1024;

const streams = new Map();
const runs = new Map();
let nextStream = 1;

function send(type, id, payload = Buffer.alloc(0)) {
  const head = Buffer.alloc(9);
  head.writeUInt32BE(5 + payload.length, 0);
  head.writeUInt8(type, 4);
  head.writeUInt32BE(id, 5);
  return process.stdout.write(Buffer.concat([head, payload]));
}

function listen({ kind, port }) {
  return new Promise((resolve, reject) => {
    const server = net.createServer({ allowHalfOpen: true }, (socket) => {
      const id = nextStream++;
      streams.set(id, socket);
      send(OPEN, id, Buffer.from([kind]));
      socket.on('data', (chunk) => {
        for (let at = 0; at < chunk.length; at += 32768) {
          if (!send(DATA, id, chunk.subarray(at, at + 32768))) {
            socket.pause();
            process.stdout.once('drain', () => socket.resume());
          }
        }
      });
      socket.on('end', () => { if (streams.has(id)) send(END, id); });
      socket.on('error', () => { if (streams.delete(id)) send(RESET, id); });
      socket.on('close', () => { if (streams.delete(id)) send(RESET, id); });
    });
    server.on('error', reject);
    server.listen(port, '127.0.0.1', resolve);
  });
}

const COMMANDS = {
  node: (file) => ['node', ['--no-warnings', '/opt/runner/node_runner.mjs', file]],
  python: (file) => ['python3', ['-I', '/opt/runner/python_runner.py', file]],
  bash: (file) => ['bash', [file]],
};

const ENV = {
  PATH: '/usr/local/bin:/usr/bin:/bin',
  HOME: '/tmp/home',
  TMPDIR: '/tmp',
  LANG: 'C.UTF-8',
  HTTP_PROXY: 'http://127.0.0.1:3128', HTTPS_PROXY: 'http://127.0.0.1:3128',
  http_proxy: 'http://127.0.0.1:3128', https_proxy: 'http://127.0.0.1:3128',
  NO_PROXY: '127.0.0.1,localhost', no_proxy: '127.0.0.1,localhost',
  NODE_USE_ENV_PROXY: '1',
  PYTHONUNBUFFERED: '1', PYTHONDONTWRITEBYTECODE: '1',
  AGENT_BROWSER_CDP: '9222',
};

function run(id, request) {
  const command = COMMANDS[request.language];
  if (!command || runs.has(id)) return;
  const file = `/tmp/code-${id}`;
  fs.writeFileSync(file, request.code);
  const [bin, args] = command(file);
  const child = spawn(bin, args, {
    cwd: '/tmp', env: ENV, detached: true, stdio: ['ignore', 'pipe', 'pipe', 'pipe'],
  });
  runs.set(id, child);
  const forward = (type, stream) => {
    let left = request.maxOutput;
    let cut = false;
    stream.on('data', (chunk) => {
      const keep = chunk.subarray(0, left);
      left -= keep.length;
      for (let at = 0; at < keep.length; at += 32768) send(type, id, keep.subarray(at, at + 32768));
      if (keep.length < chunk.length && !cut) {
        cut = true;
        send(type, id, Buffer.from('\n[output truncated]\n'));
      }
    });
    return new Promise((resolve) => stream.on('close', resolve));
  };
  let result = Buffer.alloc(0);
  child.stdio[3].on('data', (chunk) => {
    if (result.length < request.maxOutput * 2 + 4096) result = Buffer.concat([result, chunk]);
  });
  const drained = Promise.all([
    forward(STDOUT, child.stdout), forward(STDERR, child.stderr),
    new Promise((resolve) => child.stdio[3].on('close', resolve)),
  ]);
  let done = false;
  const finish = async (exitCode, signal, spawnError) => {
    if (done) return;
    done = true;
    // A daemon may hold the pipes open, so never wait long for them.
    await Promise.race([drained, new Promise((resolve) => setTimeout(resolve, 300))]);
    killGroup(child);
    runs.delete(id);
    fs.rmSync(file, { force: true });
    let report = {};
    try { report = JSON.parse(result.toString('utf8') || '{}'); } catch { /* not a runner report */ }
    send(EXIT, id, Buffer.from(JSON.stringify({
      exitCode, signal, result: report.result ?? null, error: report.error ?? spawnError ?? null,
    })));
  };
  child.on('error', (error) => finish(127, null, String(error.message)));
  child.on('exit', (code, signal) => finish(code, signal, null));
}

function killGroup(child) {
  try { process.kill(-child.pid, 'SIGKILL'); } catch { /* already gone */ }
}

function onFrame(type, id, payload) {
  switch (type) {
    case RUN: run(id, JSON.parse(payload.toString('utf8'))); break;
    case KILL: if (runs.has(id)) killGroup(runs.get(id)); break;
    case DATA: streams.get(id)?.write(payload); break;
    case END: streams.get(id)?.end(); break;
    case RESET: {
      const socket = streams.get(id);
      streams.delete(id);
      socket?.destroy();
      break;
    }
    default: break;
  }
}

let buffered = Buffer.alloc(0);
process.stdin.on('data', (chunk) => {
  buffered = buffered.length ? Buffer.concat([buffered, chunk]) : chunk;
  while (buffered.length >= 4) {
    const length = buffered.readUInt32BE(0);
    if (length < 5 || length > MAX_FRAME + 5) process.exit(2);
    if (buffered.length < 4 + length) break;
    onFrame(buffered.readUInt8(4), buffered.readUInt32BE(5), buffered.subarray(9, 4 + length));
    buffered = buffered.subarray(4 + length);
  }
});
// ferrocrawl went away: nothing may outlive it.
process.stdin.on('end', () => process.exit(0));

fs.mkdirSync('/tmp/home', { recursive: true });
await Promise.all(SERVICES.map(listen));
send(READY, 0);
