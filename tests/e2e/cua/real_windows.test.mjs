import assert from 'node:assert/strict';
import test from 'node:test';
import { validateLine, verifyState } from './real_windows.mjs';

test('Notepad setup accepts only a short single line', () => {
  for (const line of ['Calm 4829 Green', 'Window-03', 'A']) assert.equal(validateLine(line), line);
  for (const line of ['', ' starting', 'ending ', 'A  B', 'C\u0000D', 'bad\ninput', 'A'.repeat(37), null]) {
    assert.throws(() => validateLine(line));
  }
});

test('Notepad result checks process, round, selection, geometry and samples', () => {
  const state = {
    pid: 432,
    round: 2,
    text: 'Report 501',
    selectionStart: 7,
    selectionEnd: 10,
    foreground: 3025,
    pointerX: 25,
    pointerY: 30,
    interference: false,
    words: [
      { word: 'Report', x: 22, y: 125 },
      { word: '501', x: 126, y: 125 },
    ],
  };
  assert.equal(verifyState(state, 432, 2), state);
  for (const patch of [
    { pid: 0 },
    { round: 1 },
    { text: 123 },
    { selectionStart: -1 },
    { selectionEnd: 20 },
    { selectionStart: 9, selectionEnd: 8 },
    { foreground: 0 },
    { pointerX: '7' },
    { interference: 'false' },
    { words: [{ word: 'other', x: 0, y: 0 }] },
    { words: [{ word: 'Report', x: 1000, y: 25 }] },
  ]) {
    assert.throws(() => verifyState({ ...state, ...patch }, 432, 2));
  }
  assert.ok(verifyState({ ...state, interference: true, words: [] }, 432, 2).interference);
});
