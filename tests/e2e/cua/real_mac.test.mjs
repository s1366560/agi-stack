import assert from 'node:assert/strict';
import test from 'node:test';
import { verifyState, validateLine } from './real_mac.mjs';

test('TextEdit setup accepts a short plain line and rejects multiline or empty test data', () => {
  assert.doesNotThrow(() => validateLine('Calm 4829 Green'));
  for (const text of ['test\nother', '', ' ', 't'.repeat(37), '\t', 'x\0z', 'é', '  two']) {
    assert.throws(() => validateLine(text));
  }
});

test('TextEdit observations stay bound to this editor instance, round and capture space', () => {
  const state = {
    pid: 232,
    text: 'note 483',
    round: 1,
    foreground: 9,
    pointerX: 50,
    pointerY: 103,
    interference: false,
    selectionStart: 8,
    selectionEnd: 8,
    words: [
      { word: 'note', x: 50, y: 62 },
      { word: '483', x: 90, y: 62 },
    ],
  };
  assert.equal(verifyState(state, 232, 1), state);
  for (const patch of [
    { pid: 101 },
    { round: 2 },
    { selectionStart: 9 },
    { selectionEnd: 0 },
    { pointerX: null },
    { foreground: 0 },
    { words: [{ word: 'note', x: 1050, y: 62 }] },
    { words: [{ word: 'other', x: 50, y: 62 }] },
  ]) {
    assert.throws(() => verifyState({ ...state, ...patch }, 232, 1));
  }
  assert.equal(verifyState({ ...state, words: [], interference: true }, 232, 1).interference, true);
});
