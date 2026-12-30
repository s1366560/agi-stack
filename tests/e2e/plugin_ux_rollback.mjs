// Host-side write protection must survive switching the signed guest in either direction.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {join} from 'node:path';
import test from 'node:test';
import {startHost} from './lib/host_process.mjs';
import {installLocalPluginAndWait} from './lib/scenario_helpers.mjs';
import {signedPackages} from './lib/signed_packages.mjs';
import {release} from './lib/stream_upgrade.mjs';

const id = 'agistack.skills-rules';
const skills = '/api/v1/p/' + id + '/skills';
const control = '/api/v1/plugins/' + id;
const leases = '/api/v1/ui/leases';
const name = 'rollback-notes';
const markdown = text => `---\nname: ${name}\ndescription: Release notes\n---\n${text}\n`;

async function checkUi(host, hasNavigation) {
  const assembly = await host.json('GET', '/api/v1/ui/assembly');
  const owned = row => row.plugin_id === id;
  const slot = assembly.slots.find(row => owned(row) && row.slot === 'workspace.resources');
  const settings = assembly.settings_sections.find(owned);
  assert.ok(slot?.module_url);
  assert.equal(settings?.settings_module_url, slot.module_url);
  const views = assembly.views.filter(owned);
  const commands = assembly.commands.filter(owned);
  assert.equal(views.length, Number(hasNavigation));
  assert.equal(commands.length, Number(hasNavigation));
  if (hasNavigation) {
    assert.equal(views[0].module_url, slot.module_url);
    assert.equal(commands[0].command.id, 'open-skills');
    assert.equal(commands[0].command.view_id, views[0].full_view_id);
  }
  return slot.module_url;
}

test('signed skills navigation upgrade and rollback preserve content, disabled state and edit conflicts after restart',
  {timeout:600000}, async t => {
    const kit = signedPackages();
    let host;
    t.after(async () => {
      await host?.stop();
      kit.cleanup();
    });

    const [first, second] = release(kit, 'skills-rules', [
      ['backend/src/policy.rs', 'SKILL_PREFIX: &str = ""', 'SKILL_PREFIX: &str = "v2-"'],
    ], false, {
      // Older parallel releases exposed only the workspace panel and Settings.
      firstManifest: source => source.replace(/^\[\[ui\.views\]\][\s\S]*?(?=^\[\[ui\.slots\]\])/m, ''),
    });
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
    const entry = await checkUi(host, false);
    const lease = await host.json('POST', leases, {json:{plugin_id:id, scope:'skills-panel', entry}});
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
    await host.json('PUT', skills + '/' + name, {json:{enabled:false}});

    const v2 = await install(second);
    assert.notEqual(v2.artifact, v1.artifact);
    assert.equal(v2.previous_artifact, v1.artifact);
    await checkUi(host, true);
    assert.equal((await host.request('GET', lease.entry)).status, 200);
    const headers = {'x-agistack-ui-lease':lease.lease_id, 'x-agistack-plugin-generation':lease.generation};
    for (const options of [{headers}, {}]) {
      const detail = await host.json('GET', skills + '/' + name, options);
      assert.equal(detail.content, original.content);
      assert.equal(detail.file_version, original.file_version);
      assert.equal(detail.summary.enabled, false);
    }
    await host.json('DELETE', leases + '/' + lease.lease_id);
    const edit = text => ({
      operation:'edit', name, markdown:markdown(text), expected_file_version:original.file_version,
    });
    const newer = await host.json('POST', skills, {json:edit('approved after upgrade')});
    assert.ok(newer.file_version);
    assert.notEqual(newer.file_version, original.file_version);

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
    await checkUi(host, false);
    await verify();

    await host.stop({keepDirs:true});
    host = await startHost(kit.options);
    assert.equal((await host.json('GET', control + '/release')).artifact, v1.artifact);
    await checkUi(host, false);
    await verify();

    // Replacing a disabled installation must not activate the new view or
    // reset individual skills when the user later enables the plugin.
    const toggle = enabled => host.json('POST', control + '/toggle', {json:{enabled,cascade:false}});
    await toggle(false);
    const disabled = await install(second);
    assert.equal(disabled.artifact, v2.artifact);
    const assembly = await host.json('GET', '/api/v1/ui/assembly');
    assert.ok(!assembly.active_plugins.includes(id));
    assert.ok(!assembly.views.some(row => row.plugin_id === id));
    assert.equal((await host.request('GET', skills)).status, 503);
    await toggle(true);
    await checkUi(host, true);
    await verify();
  });
