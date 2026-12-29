// Apple TextEdit owns the document and its native controls. The companion
// process can prepare a new line between rounds or observe the active round.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';
import { terminateChildProcess } from '../lib/env.mjs';

export function validateLine(text) {
  assert.equal(typeof text, 'string');
  assert.ok(text.length <= 36 && /^[!-~]+( [!-~]+)*$/.test(text), 'expected a short ASCII line');
}

export function verifyState(state, pid, round) {
  assert.equal(state.pid, pid);
  assert.equal(state.round, round);
  assert.equal(typeof state.text, 'string');
  assert.ok(Number.isInteger(state.foreground) && state.foreground > 0);
  assert.ok(Number.isFinite(state.pointerX) && Number.isFinite(state.pointerY));
  assert.equal(typeof state.interference, 'boolean');
  assert.ok(Number.isInteger(state.selectionStart) && Number.isInteger(state.selectionEnd));
  assert.ok(
    state.selectionStart >= 0 &&
      state.selectionStart <= state.selectionEnd &&
      state.selectionEnd <= state.text.length,
  );
  assert.ok(Array.isArray(state.words));
  for (const { word, x, y } of state.words) {
    assert.ok(typeof word === 'string' && word && state.text.includes(word));
    assert.ok([x, y].every((value) => Number.isInteger(value) && value >= 0 && value <= 999));
  }
  return state;
}

export async function startEditor(t, root) {
  assert.equal(process.platform, 'darwin');
  const dir = mkdtempSync(join(root, 'textedit-'));
  const title = 'CUA-' + randomUUID().slice(0, 12);
  const file = join(dir, title + '.txt');
  const executable = join(dir, 'monitor');
  const answer = join(dir, 'state.json');
  const env = { PATH: '/usr/bin:/bin', HOME: dir, TMPDIR: dir };
  let child,
    serial = 0,
    round = 0;
  async function command(action, text) {
    const id = ++serial;
    const staged = join(dir, 'command.tmp');
    writeFileSync(staged, JSON.stringify({ id, action, text }), { mode: 0o600 });
    renameSync(staged, join(dir, 'command.json'));
    const deadline = Date.now() + 20000;
    while (Date.now() < deadline) {
      let state;
      try {
        state = JSON.parse(readFileSync(answer, 'utf8'));
      } catch (err) {
        if (err.code !== 'ENOENT') throw err;
      }
      if (state?.id === id) {
        if (state.error) throw Error('TextEdit monitor: ' + state.error);
        const { id: requestId, ...result } = state;
        return result;
      }
      if (child.exitCode !== null || child.signalCode !== null)
        throw Error('TextEdit monitor exited before readback');
      await sleep(30);
    }
    throw Error('TextEdit monitor timed out during ' + action);
  }
  t.after(async () => {
    try {
      if (child && child.exitCode === null && child.signalCode === null) await command('close');
    } finally {
      if (child) await terminateChildProcess(child);
      rmSync(dir, { force: true, recursive: true });
    }
  });
  writeFileSync(file, 'CUA', { flag: 'wx', mode: 0o600 });
  const source = fileURLToPath(new URL('RealMac.swift', import.meta.url));
  execFileSync('/usr/bin/xcrun', ['swiftc', '-parse-as-library', source, '-o', executable], {
    timeout: 90000,
  });
  child = spawn(executable, [file], { env, stdio: ['ignore', 'inherit', 'inherit'] });
  const ready = await command('open');
  const pid = ready.pid;
  assert.ok(Number.isInteger(pid) && pid > 0 && ready.title.includes(title));
  return {
    pid,
    title,
    id: 'com.apple.TextEdit',
    async prepare(text) {
      validateLine(text);
      const state = verifyState(await command('prepare', text), pid, ++round);
      assert.ok(
        state.text === text && state.selectionStart === text.length && state.selectionEnd === text.length,
        'TextEdit line preparation failed',
      );
      assert.ok(!state.interference && state.foreground !== pid, 'TextEdit must remain in the background');
      return state;
    },
    async read() {
      return verifyState(await command('read'), pid, round);
    },
  };
}
