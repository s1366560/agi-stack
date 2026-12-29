// Own one newly launched Notepad process. Native readback stays independent
// of the tool response, and only the test harness can prepare a new round.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { once } from 'node:events';
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';

export function validateLine(line) {
  assert.ok(typeof line === 'string' && line.length <= 36 && /^[!-~]+( [!-~]+)*$/.test(line), 'Invalid seed');
  return line;
}

export function verifyState(state, pid, round) {
  assert.equal(state.pid, pid);
  assert.equal(state.round, round);
  assert.equal(typeof state.text, 'string');
  assert.equal(typeof state.interference, 'boolean');
  const { foreground, pointerX, pointerY, selectionStart, selectionEnd } = state;
  assert.ok([foreground, pointerX, pointerY, selectionStart, selectionEnd].every(Number.isSafeInteger));
  assert.ok(foreground !== 0, 'A foreground window is required');
  assert.ok(selectionStart >= 0 && selectionEnd >= selectionStart && selectionEnd <= state.text.length);
  assert.ok(Array.isArray(state.words));
  for (const { word, x, y } of state.words) {
    assert.ok(state.text.split(/\s+/).includes(word), 'Word is missing from Notepad');
    assert.ok([x, y].every((v) => Number.isInteger(v) && v >= 0 && v <= 999));
  }
  return state;
}

export async function startEditor(t, root) {
  assert.equal(process.platform, 'win32');
  const title = 'CuaNote' + randomBytes(6).toString('hex');
  const file = join(root, title + '.txt');
  const exe = join(root, title + '.exe');
  const system = process.env.SystemRoot;
  // Preserve the account's real shell paths for Notepad's packaged-app
  // launcher. No build credentials, tokens or model settings are inherited.
  const names = new Set([
    'SYSTEMROOT',
    'SYSTEMDRIVE',
    'WINDIR',
    'APPDATA',
    'LOCALAPPDATA',
    'HOME',
    'HOMEDRIVE',
    'HOMEPATH',
    'USERPROFILE',
    'USERNAME',
    'USERDOMAIN',
    'PUBLIC',
    'PROGRAMDATA',
    'ALLUSERSPROFILE',
    'PROGRAMFILES',
    'PROGRAMFILES(X86)',
    'PROGRAMW6432',
    'COMMONPROGRAMFILES',
    'COMMONPROGRAMFILES(X86)',
    'COMMONPROGRAMW6432',
    'OS',
    'COMSPEC',
    'PROCESSOR_ARCHITECTURE',
    'PATHEXT',
    'TEMP',
    'TMP',
  ]);
  const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => names.has(k.toUpperCase())));
  env.PATH = [join(system, 'System32'), system, join(system, 'System32', 'Wbem')].join(';');
  writeFileSync(file, 'A new note', { flag: 'wx' });
  execFileSync(
    join(system, 'Microsoft.NET', 'Framework64', 'v4.0.30319', 'csc.exe'),
    [
      '/nologo',
      '/target:exe',
      '/optimize+',
      '/warnaserror+',
      '/langversion:5',
      '/out:' + exe,
      '/r:System.Drawing.dll',
      '/r:System.Web.Extensions.dll',
      fileURLToPath(new URL('RealWindows.cs', import.meta.url)),
    ],
    { env, windowsHide: true, stdio: 'inherit', timeout: 30000 },
  );

  const observer = spawn(exe, [file], {
    cwd: root,
    env,
    windowsHide: true,
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  const closed = once(observer, 'close').catch(() => {});
  const reader = createInterface({ input: observer.stdout, crlfDelay: Infinity });
  const iterator = reader[Symbol.asyncIterator]();
  observer.stdin.on('error', () => reader.close());
  t.after(async () => {
    observer.stdin.end();
    await Promise.race([closed, sleep(6000, undefined, { ref: false })]);
    if (observer.exitCode === null && observer.signalCode === null) {
      execFileSync(join(system, 'System32', 'taskkill.exe'), ['/pid', String(observer.pid), '/T', '/F'], {
        env,
        windowsHide: true,
        stdio: 'ignore',
        timeout: 10000,
      });
    }
    reader.close();
  });

  async function exchange(command, timeout = 5000) {
    if (command) observer.stdin.write(command + '\n');
    let timer;
    try {
      const response = await Promise.race([
        iterator.next(),
        new Promise((_, reject) => {
          timer = setTimeout(() => reject(Error('Notepad observer timed out')), timeout);
        }),
      ]);
      assert.ok(!response.done, 'Notepad observer closed');
      const data = JSON.parse(response.value);
      if (data.error) throw Error('Notepad observer failed: ' + data.error);
      return data;
    } finally {
      clearTimeout(timer);
    }
  }
  const launched = await exchange(null, 30000);
  const { pid, id } = launched;
  assert.ok(Number.isSafeInteger(pid) && pid > 0);
  assert.equal(launched.title, title);
  assert.match(id, /^windows\.\d+\.\d+$/);
  assert.equal(id.split('.')[1], String(pid));
  let round = 0;
  return {
    id,
    pid,
    title,
    async prepare(line) {
      const state = verifyState(await exchange('prepare ' + validateLine(line)), pid, ++round);
      assert.ok(
        state.text === line && state.selectionStart === line.length,
        'Notepad is not ready at line end',
      );
      return state;
    },
    async read() {
      return verifyState(await exchange('read'), pid, round);
    },
  };
}
