// Strict local IPC transport for probes against disposable fixtures.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomBytes, createHmac } from 'node:crypto';
import { terminateChildProcess } from '../lib/env.mjs';

export async function native(t, exe) {
  const child = spawn(exe, ['--stdio'], { stdio: ['pipe', 'pipe', 'inherit'], windowsHide: true });
  t.after(async () => {
    child.stdin.end();
    await terminateChildProcess(child);
  });
  const stream = child.stdout[Symbol.asyncIterator]();
  let leftover = Buffer.alloc(0),
    id = 0;
  const scope = {};
  async function take(n) {
    while (leftover.length < n) {
      const { value, done } = await stream.next();
      if (done) throw Error('helper closed');
      leftover = Buffer.concat([leftover, value]);
    }
    const data = leftover.subarray(0, n);
    leftover = leftover.subarray(n);
    return data;
  }
  async function send(method, params = {}) {
    const body = Buffer.from(
      JSON.stringify({ id: ++id, jsonrpc: '2.0', method, params: { ...scope, ...params } }),
    );
    const size = Buffer.alloc(4);
    size.writeUInt32LE(body.length);
    child.stdin.write(Buffer.concat([size, body]));
    const length = (await take(4)).readUInt32LE();
    assert(length > 0 && length <= 8388608);
    const reply = JSON.parse((await take(length)).toString('utf8'));
    assert.equal(reply.id, id);
    if (reply.error) throw Error(method + ' ' + String(reply.error.data?.kind ?? 'failed').slice(0, 60));
    return reply.result;
  }
  const secret = randomBytes(32).toString('hex'),
    nonce = randomBytes(32).toString('hex');
  const hello = await send('initialize', { client_api_version: 'AgiStackComputerUseIPC-4', secret, nonce });
  assert.ok(hello.proof === createHmac('sha256', secret).update(nonce).digest('hex'));
  Object.assign(scope, { session_id: 'temporary-editor', input_mode: 'background' });
  scope.input_generation = (await send('begin_session')).input_generation;
  return send;
}
