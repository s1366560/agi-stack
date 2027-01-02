// Observe the same control preference that the text guest includes in its
// system prompt through the runtime skill. No display or microphone required.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {readFileSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';

const original = 'Prefer single-use `click_control` refs when available';
const updated = 'Check the visible control name before using a single-use `click_control` ref';

const lessonOriginal = 'Learned from sanitized desktop workflow session';
const lessonUpdated = 'Review the recorded gesture before replay';

export function patchOpensky(root) {
  const workflow = join(root, 'policy', 'workflow.rs');
  const lesson = readFileSync(workflow, 'utf8');
  assert.equal(lesson.split(lessonOriginal).length, 2);
  writeFileSync(workflow, lesson.replace(lessonOriginal, lessonUpdated));
  const path = join(root, 'policy', 'text.rs');
  const source = readFileSync(path, 'utf8');
  assert.equal(source.split(original).length, 2, 'one control preference in the signed guest');
  writeFileSync(path, source.replace(original, updated));
  const compiler = join(root, 'policy', 'compiler.rs');
  const code = readFileSync(compiler, 'utf8');
  const marker = 'let trimmed = line.trim();';
  assert.equal(code.split(marker).length, 2, 'single workflow DSL entry');
  writeFileSync(compiler, code.replace(marker, marker +
    '\n    let trimmed = if trimmed == "pause 1" { "wait 1" } else { trimmed };'));
}

export async function verifyOpensky(host, patched, auth) {
  await verifyWorkflows(host, patched, auth);
  await verifyLearning(host, patched, auth);
  const path = '/api/v1/p/agistack.skills-rules/skills/opensky-desktop';
  const expected = patched ? updated : original;
  // Published callbacks may still be registering the new runtime skill.
  const deadline = Date.now() + 10_000;
  for (;;) {
    const reply = await host.request('GET', path, {auth});
    const detail = reply.status === 200 ? JSON.parse(reply.text) : null;
    if (detail?.content?.includes(expected)) {
      assert.equal(detail.summary.source_scope, 'runtime:agistack.opensky');
      assert.deepEqual(detail.summary.allowed_tools, ['desktop']);
      assert.equal(detail.content.includes(patched ? original : updated), false);
      return;
    }
    assert.ok([200, 404].includes(reply.status), 'runtime skill returned HTTP ' + reply.status);
    assert.ok(Date.now() < deadline, 'expected the current Opensky control preference: ' + expected);
    await delay(200);
  }
}

// The patch accepts a new spelling of an existing action. Exercise the
// production CRUD path, including rollback and persistence, without replaying
// any desktop input or giving the package additional permissions.
const saved = new WeakMap();
async function verifyWorkflows(host, patched, auth) {
  const path = '/api/v1/p/agistack.opensky/workflows';
  async function write(method, url, json, accepted) {
    const response = await host.request(method, url, {auth, json});
    assert.equal(response.status, accepted ? 200 : 400, method + ' ' + url);
    const data = JSON.parse(response.text);
    if (!accepted) assert.equal(data.error, 'INVALID_WORKFLOW');
    return data;
  }
  if (!patched && saved.has(host)) {
    const previous = saved.get(host);
    assert.deepEqual(await host.json('GET', path + '/' + previous.id, {auth}), previous);
  }
  const name = '流'.repeat(27);
  const base = await write('POST', path, {name, lines:['wait 1']}, true);
  assert.equal(base.name, name);
  assert.equal(base.steps[0].duration_ms, 1);
  await write('POST', path, {name:'流'.repeat(81), lines:['wait 1']}, false);
  const created = await write('POST', path, {name:'timer', lines:['pause 1']}, patched);
  const url = path + '/' + base.id;
  const edited = await write('PUT', url, {name:'edited timer', lines:['pause 1']}, patched);
  const stored = await host.json('GET', url, {auth});
  assert.deepEqual(stored, patched ? edited : base);
  const listing = await host.json('GET', path, {auth});
  assert.deepEqual(listing.filter(item => item.id === stored.id), [stored]);
  if (patched) {
    assert.equal(edited.version, base.version + 1);
    assert.equal(edited.name, 'edited timer');
    for (const record of [created, edited]) {
      assert.deepEqual(record.steps, [{action:'wait', duration_ms:1, raw_line:'wait 1'}]);
    }
    saved.set(host, stored);
  }
}

// Review and save a corrected lesson without injecting actual desktop input.
// Unsupported gestures must leave the reviewed draft intact.
async function verifyLearning(host, patched, auth) {
  const root = '/api/v1/p/agistack.opensky/';
  const post = (path,json) => host.json('POST',root+'learning/'+path,{auth,json});
  const started = await post('start',{name:'learn-gesture'});
  const reviewed = await post('review',{});
  assert.ok(started.revision && started.revision === reviewed.revision);
  const expected_revision = reviewed.revision;
  for (const action of ['double_click','right_click','middle_click']) {
    const result = await host.request('POST',root+'learning/save',{
      auth,json:{expected_revision,lines:[action+' Save']},
    });
    assert.equal(result.status,400,action);
    assert.equal((await post('review',{})).revision,expected_revision);
  }
  const saved = await post('save',{expected_revision,lines:['click Save','click_control Save']});
  assert.equal(saved.description, patched ? lessonUpdated : lessonOriginal);
  assert.deepEqual(saved.steps.map(step=>step.raw_line),['click Save','click_control Save']);
  assert.deepEqual(await host.json('GET',root+'workflows/'+saved.id,{auth}),saved);
}

// Use the same two signed, verified archives as the desktop matrix. Only
// hardware and the approval dialog are simulated in this second kernel.
export function verifyRecordedOpensky(base, patch) {
  execFileSync('cargo', ['test', '--locked', '-p', 'agistack-guest-adapters',
    '--test', 'opensky_learning', '--', '--ignored'], {
    stdio:'inherit',
    env:{...process.env, AGISTACK_LESSON_BASE:base, AGISTACK_LESSON_PATCH:patch},
  });
}
