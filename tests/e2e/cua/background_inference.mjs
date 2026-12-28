// Separately measure model selection on synthetic example tasks. This is
// diagnostic only and does not count as a Desktop round.
import assert from 'node:assert/strict';
import test from 'node:test';
import { tmpdir } from 'node:os';
import { generateTasks } from './background_actions.mjs';
import { startModel } from './background_model.mjs';
import { infer } from './background_transport.mjs';

test(
  'local command selection on sample control labels',
  {
    skip: process.env.AGISTACK_CUA_MODEL_CHECK !== '1',
    timeout: 1200000,
  },
  async (t) => {
    const url = await startModel(t, tmpdir());
    const errors = [];
    for (const task of generateTasks()) {
      const { decision, durationMs } = await infer(url, 'Window CUA Background\nLabel ' + task.prompt, 'act');
      const { action, ...args } = decision;
      const ok = task.kind === action && Object.entries(args).every(([key, value]) => task[key] === value);
      if (!ok) errors.push(task.kind);
      console.log('Command', task.kind, ok ? 'pass' : 'fail', JSON.stringify(decision), durationMs + 'ms');
    }
    const { decision } = await infer(url, 'Result OK-31fa29c7', 'verify');
    assert.deepEqual(decision, { action: 'report', receipt: 'OK-31fa29c7' });
    assert.deepEqual(errors, []);
  },
);
