// Offline protocol smoke test only. No desktop rounds are credited here.
import test from 'node:test';
import assert from 'node:assert/strict';
import { tmpdir } from 'node:os';
import { editorRequest, editorTasks } from './real_editor.mjs';
import { startModel } from './background_model.mjs';
import { infer } from './background_transport.mjs';

test(
  'check live llama grammar and word grounding on example observations',
  {
    skip: process.env.AGISTACK_REAL_PROBE !== '1',
  },
  async (t) => {
    const url = await startModel(t, tmpdir());
    const failures = [];
    for (const { kind, seed, prompt, code, word } of editorTasks()) {
      const { decision } = await infer(url, seed, 'act', editorRequest(seed, 'act', prompt));
      t.diagnostic(JSON.stringify({ kind, seed, code, word, decision }));
      if (decision.action !== kind || decision.code !== code || decision.word !== word) failures.push(kind);
      const { decision: result } = await infer(url, seed, 'verify', editorRequest(seed, 'verify'));
      if (result.receipt !== seed) failures.push({ seed, result });
    }
    assert.deepEqual(failures, []);
  },
);
