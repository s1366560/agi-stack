// Standalone native diagnostics. No result here counts toward live model acceptance.
import assert from 'node:assert/strict';
import test from 'node:test';
import { mkdtempSync, realpathSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { native } from './native_transport.mjs';

const windows = process.platform === 'win32';

test(
  'probe native editor compatibility with targeted virtual input',
  {
    skip: process.env.AGISTACK_REAL_PROBE !== '1',
    timeout: 210000,
  },
  async (t) => {
    const root = mkdtempSync(join(realpathSync(tmpdir()), 'real-editor-'));
    try {
      const { startEditor } = await import(windows ? './real_windows.mjs' : './real_mac.mjs');
      const editor = await startEditor(t, root);
      const exe = resolve('target/debug/agistack-cua-helper' + (windows ? '.exe' : ''));
      const send = await native(t, exe);
      const cases = [
        'text',
        'back',
        'left',
        'down',
        'insert',
        'correct',
        'replace',
        'double',
        'click',
        'toggle',
        'drag',
      ];
      const errors = [];
      for (const which of cases) {
        const sample = 'Alfa Mint Book 4523';
        const before = await editor.prepare(sample);
        try {
          const { appHandle } = await send('getApp', { selector: editor.id });
          const matched = (await send('listWindows', { appHandle })).filter((w) =>
            w.title.includes(editor.title),
          );
          assert.equal(matched.length, 1, 'expected one matching editor window');
          const { windowId } = matched[0];
          const call = (method, p = {}) => send(method, { appHandle, windowId, ...p });
          const caps = await call('getInputCapabilities');
          const view = await call('getState', { details: true });
          const visible = view.elements?.some((e) => e.value === sample);
          if (!windows) assert.ok(caps.limitations.some((item) => item.includes('TextEdit')));
          if (which === 'text') {
            console.log('Probe capabilities', JSON.stringify(caps), 'visible', visible);
            console.log(
              'Document structure',
              JSON.stringify(
                view.elements
                  .filter((e) => e.value)
                  .map((e) => [e.role, e.value?.length, e.value === sample]),
              ),
            );
          }
          if (!visible)
            console.log(
              'Probe missing document',
              view.elements.slice(0, 16).map((e) => [e.role, e.value?.length]),
            );
          const image = await call('screenshot');
          const [, a, b] = before.words;
          let receipt;
          if (which === 'text') receipt = await call('typeText', { text: 'X87' });
          if (which === 'back') receipt = await call('pressKey', { key: 'Backspace', modifiers: [] });
          if (which === 'left') receipt = await call('pressKey', { key: 'ArrowLeft', modifiers: [] });
          if (which === 'down') {
            await call('sendKeyEvent', { key: 'ArrowLeft', direction: 'down' });
            receipt = await call('sendKeyEvent', { key: 'ArrowLeft', direction: 'up' });
          }
          if (which === 'insert' || which === 'correct' || which === 'replace') {
            const word = before.words.at(-1);
            if (which === 'replace')
              await call('click', {
                x: word.x,
                y: word.y,
                mouseButton: 'left',
                relative: true,
                clickCount: 2,
              });
            else
              await call('pressKey', { key: which === 'insert' ? 'ArrowLeft' : 'Backspace', modifiers: [] });
            receipt = await call('typeText', { text: '87' });
          }
          if (which === 'click' || which === 'double') {
            receipt = await call('click', {
              x: a.x,
              y: a.y,
              mouseButton: 'left',
              relative: true,
              clickCount: which === 'double' ? 2 : 1,
            });
          }
          if (which === 'toggle') {
            await call('mouseMove', { x: a.x, y: a.y, relative: true });
            await call('toggleMouse', { mouseButton: 'left', direction: 'down' });
            receipt = await call('toggleMouse', { mouseButton: 'left', direction: 'up' });
          }
          if (which === 'drag')
            receipt = await call('drag', { fromX: a.x, fromY: a.y, toX: b.x, toY: b.y, relative: true });
          await sleep(350);
          const after = await editor.read();
          const state = await call('getState', { details: true });
          const readback = state.elements?.some((e) => e.value === after.text);
          console.log(
            'Probe result',
            which,
            JSON.stringify({
              width: image.width,
              height: image.height,
              x: a?.x,
              y: a?.y,
              text: after.text,
              selection: [after.selectionStart, after.selectionEnd],
              interference: after.interference,
              readback,
              overlay: receipt?.overlayVisible,
            }),
          );
          assert(visible && readback && !after.interference && receipt?.dispatched);
          if (windows || !['click', 'toggle', 'drag'].includes(which))
            assert(after.text !== before.text || after.selectionStart !== before.selectionStart);
          if (which === 'insert') assert.equal(after.text, sample.slice(0, -1) + '873');
          if (which === 'correct') assert.equal(after.text, sample.slice(0, -1) + '87');
          if (which === 'replace') assert.equal(after.text, 'Alfa Mint Book 87');
        } catch (err) {
          console.log('Probe error', which, err.message.slice(0, 120));
          errors.push(which);
          await send('releaseHeldInputs');
        }
      }
      await send('end_session');
      assert.deepEqual(errors, []);
    } finally {
      t.after(() => rmSync(root, { recursive: true, force: true, maxRetries: 5 }));
    }
  },
);
