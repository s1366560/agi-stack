// Host-side write protection must survive switching the signed guest in either direction.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {join} from 'node:path';
import test from 'node:test';
import {startHost} from './lib/host_process.mjs';
import {installLocalPluginAndWait} from './lib/scenario_helpers.mjs';
import {signedPackages} from './lib/signed_packages.mjs';
import {release} from './lib/stream_upgrade.mjs';

const skills = '/api/v1/p/agistack.skills-rules/skills';
const control = '/api/v1/plugins/agistack.skills-rules';
const name = 'rollback-notes';
const markdown = text => `---\nname: ${name}\ndescription: Release notes\n---\n${text}\n`;

test('signed skills rollback preserves newer content, disabled state and edit conflicts after restart',
  {timeout:600000}, async t => {
    const kit = signedPackages();
    let host;
    t.after(async () => {
      await host?.stop();
      kit.cleanup();
    });

    const [first, second] = release(kit, 'skills-rules', [
      ['backend/src/policy.rs', 'SKILL_PREFIX: &str = ""', 'SKILL_PREFIX: &str = "v2-"'],
    ]);
    const file = join(kit.options.workspaceDir, '.agents/skills', name, 'SKILL.md');
    host = await startHost(kit.options);
    kit.trust(host.dataDir, host.profile);
    const install = async pkg => {
      const task = await installLocalPluginAndWait(host, pkg, {acceptRisk:false});
      assert.equal(task.status, 'done', task.error);
      assert.equal(task.needs_restart, false);
      return host.json('GET', control + '/release');
    };

    const v1 = await install(first);
    const scan = await host.request('GET', skills);
    assert.equal(scan.status, 200);
    const {workspace_token} = JSON.parse(scan.headers.get('x-agistack-skills-scan'));
    assert.ok(workspace_token);
    const create = text => ({operation:'create', name, markdown:markdown(text), workspace_token});
    const post = json => host.request('POST', skills, {json});
    const contenders = [create('draft A'), create('draft B')];
    const attempts = await Promise.all(contenders.map(post));
    assert.deepEqual(attempts.map(r => r.status).sort(), [200, 409]);
    const winner = attempts.findIndex(r => r.ok);
    const original = attempts[winner].json;
    assert.equal(readFileSync(file, 'utf8'), contenders[winner].markdown);
    assert.ok(original.file_version);

    const v2 = await install(second);
    assert.notEqual(v2.artifact, v1.artifact);
    assert.equal(v2.previous_artifact, v1.artifact);
    const edit = text => ({
      operation:'edit', name, markdown:markdown(text), expected_file_version:original.file_version,
    });
    const newer = await host.json('POST', skills, {json:edit('approved after upgrade')});
    assert.ok(newer.file_version);
    assert.notEqual(newer.file_version, original.file_version);
    await host.json('PUT', skills + '/' + name, {json:{enabled:false}});

    const verify = async () => {
      const refused = [
        {name, content:markdown('legacy overwrite')},
        {name, content:markdown('wrong revision'), expected_revision:original.revision},
        create('duplicate create'),
        edit('stale edit'),
      ];
      for (const request of refused) {
        assert.equal((await post(request)).status, 409);
        assert.equal(readFileSync(file, 'utf8'), markdown('approved after upgrade'));
      }
      const detail = await host.json('GET', skills + '/' + name);
      assert.equal(detail.content, newer.content);
      assert.equal(detail.file_version, newer.file_version);
      assert.equal(detail.summary.enabled, false);
    };
    await verify();

    const pid = host.child.pid;
    const job = await host.json('POST', control + '/rollback/' + v2.revision);
    const task = await host.pollPluginTask(job.id);
    assert.equal(task.status, 'done', task.error);
    assert.equal(task.needs_restart, false);
    assert.equal(host.child.pid, pid);
    assert.equal((await host.json('GET', control + '/release')).artifact, v1.artifact);
    await verify();

    await host.stop({keepDirs:true});
    host = await startHost(kit.options);
    assert.equal((await host.json('GET', control + '/release')).artifact, v1.artifact);
    await verify();
  });
