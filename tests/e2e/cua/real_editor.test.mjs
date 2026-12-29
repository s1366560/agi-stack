import assert from 'node:assert/strict';
import test from 'node:test';
import { editorRequest, editorTasks, editorCall, judgeEditor } from './real_editor.mjs';

const doc = 'Alfa Mint Book 1234';
const words = doc.split(' ').map((word, i) => ({ word, x: 50 * i, y: 88 }));
const call = (decision, mapping = words, id = 'com.apple.TextEdit', title = 'CUA-01234567-abc') =>
  editorCall(id, title, decision, doc, mapping);

test('editor tasks expose every action to the model without telling it the expected result', () => {
  const tasks = editorTasks();
  assert.equal(tasks.length, 10);
  assert.equal(new Set(tasks.map((t) => t.seed)).size, 10);
  assert.equal(new Set(tasks.map((t) => editorRequest(t.seed, 'act', t.prompt).grammar)).size, 1);
  for (const t of tasks) {
    const req = editorRequest(t.seed, 'act', t.prompt);
    assert.match(req.grammar, /select.*replace/);
    assert(req.messages.at(-1).content.includes(t.prompt));
    assert(req.messages.at(-1).content.includes(t.seed));
    assert.doesNotMatch(editorRequest(t.seed, 'verify').grammar, /observe|select/);
  }
});

test('readback grammar preserves token boundaries without embedding the answer', () => {
  const grammar = editorRequest(doc, 'verify').grammar;
  assert.doesNotMatch(grammar, /Alfa|1234|\[A-Za-z0-9 \]/);
  assert.equal(grammar, editorRequest('Desk Open File 318072', 'verify').grammar);
  for (const invalid of [' ' + doc, doc + ' ', doc.replace(' ', '  '), doc + ' extra']) {
    assert.throws(() => editorRequest(invalid, 'verify'));
  }
});

test('only exact safe input on the named document, unambiguous visible words and valid coordinates', () => {
  const select = { action: 'select', word: 'Mint' };
  assert.match(call(select).code, /getScreenshot.*click\(\[50,88\].*clickCount.*2/s);
  assert.match(call({ action: 'hold' }).code, /down.*finally.*up/s);
  assert.match(call({ action: 'observe' }).code, /getSnapshot/);
  for (const value of [
    { action: 'activate' },
    { ...select, word: 'Other' },
    { ...select, system: true },
    { action: 'type', code: '; injection' },
    { action: 'replace', word: 'Mint', code: '123456' },
  ])
    assert.throws(() => call(value));
  for (const mapping of [
    [...words, words[1]],
    [],
    [...words.slice(0, 1), { ...words[1], y: -1 }, ...words.slice(2)],
  ])
    assert.throws(() => call(select, mapping));
  assert.throws(() => call(select, words, 'com.apple.Other'));
  assert.throws(() => call(select, words, undefined, ''));
});

test('readback must independently confirm selection, unchanged focus, cursor and released inputs', () => {
  const task = { seed: doc, kind: 'select', word: 'Mint', round: 1 };
  const before = {
    pid: 5,
    round: 1,
    foreground: 4,
    pointerX: 12,
    pointerY: 67,
    interference: false,
    text: doc,
    selectionStart: doc.length,
    selectionEnd: doc.length,
  };
  const after = { ...before, selectionStart: 5, selectionEnd: 9 };
  const trace = {
    reply: doc,
    actual: ['click'],
    held: 0,
    dispatch: [{ virtualCursor: { width: 620, height: 300, x: 10, y: 44 }, overlayVisible: true }],
  };
  judgeEditor(task, before, after, trace);
  judgeEditor(task, before, { ...after, selectionEnd: 10 }, trace);
  for (const patch of [
    { pid: 8 },
    { round: 0 },
    { interference: true },
    { foreground: 2 },
    { pointerY: 0 },
    { selectionEnd: 5 },
    { selectionStart: 0 },
    { text: doc + '0' },
  ]) {
    assert.throws(() => judgeEditor(task, before, { ...after, ...patch }, trace));
  }
  for (const patch of [{ reply: 'Anything' }, { held: 1 }, { actual: ['typeText'] }, { dispatch: [] }]) {
    assert.throws(() => judgeEditor(task, before, after, { ...trace, ...patch }));
  }
});

test('Notepad readback excludes Edit controls in the status bar and rejects ambiguous documents', async () => {
  const { code } = call({ action: 'observe' }, words, 'windows.123.456', 'CuaNote123456789abc');
  const elements = [
    { role: 'ControlType.Document', value: doc },
    ...['Ln 1, Col 20', '100 %', 'Windows (CRLF)', 'UTF-8'].map((value) => ({
      role: 'ControlType.Edit',
      value,
    })),
  ];
  const win = {
    title: '*CuaNote123456789abc.txt - Notepad',
    getSnapshot: async () => ({ elements }),
    getInputCapabilities: async () => ({ screenshot: true, coordinateSpace: 'screenshot' }),
  };
  const app = { getWindows: async () => [win] };
  const AsyncFunction = Object.getPrototypeOf(async () => {}).constructor;
  const observe = new AsyncFunction('cua', code).bind(null, { getApp: async () => app });
  assert.equal((await observe()).tree, doc);
  elements.push(elements[0]);
  await assert.rejects(observe, /EDITOR_DOCUMENT_AMBIGUOUS/);
  elements.pop();
  elements.shift();
  await assert.rejects(observe, /EDITOR_DOCUMENT_MISSING/);
});
