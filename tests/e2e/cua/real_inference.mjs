// Offline protocol smoke test only. No desktop rounds are credited here.
import test from 'node:test';
import assert from 'node:assert/strict';
import { tmpdir } from 'node:os';
import { appendPrompt, editorRequest, editorTasks } from './real_editor.mjs';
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
    for (const phase of ['start', 'readback']) {
      const { decision } = await infer(url, '', phase, editorRequest('', phase));
      if (decision.action !== 'observe') failures.push({ phase, decision });
    }
    for (const { kind, seed, prompt, code, word } of editorTasks()) {
      const { decision } = await infer(url, seed, 'act', editorRequest(seed, 'act', prompt));
      t.diagnostic(JSON.stringify({ kind, seed, code, word, decision }));
      if (decision.action !== kind || decision.code !== code || decision.word !== word) failures.push(kind);
      const { decision: result } = await infer(url, seed, 'verify', editorRequest(seed, 'verify'));
      if (result.receipt !== seed) failures.push({ seed, result });
    }
    const doc = 'Blue Bay Order 5676';
    const { decision: appended } = await infer(
      url,
      doc,
      'act',
      editorRequest(doc, 'act', appendPrompt('90')),
    );
    if (appended.action !== 'type' || appended.code !== '90') failures.push({ doc, appended });
    // Regression for extra whitespace in an unbounded Qwen transcription.
    for (const sample of [
      'Blue Bay Order 8105',
      'Red Pine Room 5897',
      'Vale Rose Item 1193',
      'East Park Zone 8197',
    ]) {
      const { decision } = await infer(url, sample, 'verify', editorRequest(sample, 'verify'));
      if (decision.receipt !== sample) failures.push({ sample, decision });
    }
    assert.deepEqual(failures, []);
  },
);
