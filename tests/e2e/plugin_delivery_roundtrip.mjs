// Build and sign two distinct releases of every first-party plugin. Use the
// real local market and installation queue, and keep one host running through
// all switches. No checkout versions or persistent publisher keys are changed.
import assert from 'node:assert/strict';
import {clientArgs} from './lib/delivery_client.mjs';
import {accessSync, constants, cpSync, lstatSync, mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs';
import {basename, join} from 'node:path';
import test from 'node:test';
import {backup,DatabaseSync} from 'node:sqlite';
import {startMockBrowserBridgeServer} from './lib/mcp_stdio.mjs';
import {startHost} from './lib/host_process.mjs';
import {releaseTimeout} from './lib/signed_packages.mjs';
import {connectDeliveryMarket} from './lib/delivery_remote.mjs';
import {exerciseBusiness,exerciseUpdate,fixtureModel} from './lib/delivery_business.mjs';
import {brokenVersion,descriptor} from './lib/delivery_patch.mjs';
import {api, prefix, control, envelope, children, digest, livePeers, publishCatalog, probeRelease} from './lib/delivery_catalog.mjs';

function peerSnapshot(host, except) {
  // Some profiles store Agent and Plan members inside component groups.
  const ledger = JSON.parse(readFileSync(join(host.dataDir, 'profiles/desktop/installed-versions.json')));
  const records = {};
  for (const row of Object.values(ledger.packages)) {
    for (const pkg of row.components ? Object.values(row.components) : [row]) {
      const id = pkg.plugin_id;
      assert.ok(id);
      if (except.includes(id)) continue;
      const slot = pkg.parallel ?? ledger.parallel?.[id];
      records[id] = [pkg.version, pkg.sha256, slot?.revision, slot?.previous?.sha256];
    }
  }
  assert.ok(Object.keys(records).length > 1);
  return records;
}

test('every signed plugin upgrades and rolls back independently on one standalone host', {
  timeout: releaseTimeout(7200000, 52),
}, async t => {
  const clangd = process.env.AGISTACK_TEST_CLANGD || '/usr/bin/clangd';
  accessSync(clangd, constants.X_OK);
  const {kit,lifecycle,binary,frozen,order,current,next,old,patch,siblingPatch,broken,brokenEnvelope,regressions} = publishCatalog(t,'desktop');
  let host, bridge;
  lifecycle.after(async () => {
    await host?.stop();
    await bridge?.close();
  });
  kit.trust(kit.options.dataDir, 'desktop');
  // A live replacement must acquire its actual MCP transport before commit.
  // Supply an isolated Bridge and workspace. Never contact a user's browser.
  bridge = await startMockBrowserBridgeServer({tabs:[
    {tabId:7,windowId:1,title:'Delivery fixture',url:'http://127.0.0.1/',active:true},
  ]});
  Object.assign(kit.options.env, {
    AGISTACK_BROWSER_BRIDGE_URL: bridge.wsUrl, AGISTACK_BROWSER_BRIDGE_TOKEN: undefined,
    AGISTACK_LSP_LANGUAGE: undefined, AGISTACK_LSP_COMMAND: undefined, AGISTACK_LSP_ARGS: undefined,
  });
  writeFileSync(join(kit.options.workspaceDir, 'main.c'), 'int value = 5;\nint main(void) { return value; }\n');
  // This optional permission must be granted before the first publication
  // callback. The signed package and the default install keep it optional.
  const opensky = descriptor('opensky');
  const skill = 'event:request:skills.register_runtime';
  assert.ok(opensky.permissions.optional.includes(skill));
  const openskyGrants = [...opensky.permissions.required, skill];
  writeFileSync(join(kit.options.dataDir, 'profiles/desktop/profile.patch.yaml'), JSON.stringify({
    version: 2, revision: 0, rows: {
      'agistack.browser': {config: {bridge_url: bridge.wsUrl}},
      // An independently built LSP is not the host sibling. Use the approved
      // settings mapping instead of relying on sibling environment forwarding.
      'agistack.lsp': {config: {command: clangd, language: 'c'}},
      [opensky.id]: {granted_permissions: openskyGrants},
    },
  }), {flag: 'wx'});
  const options = {...kit.options, extraArgs:clientArgs(), skipDefaultPlugins:true};
  host = await startHost(options);
  let pid = host.child.pid;
  const get = path => host.json('GET', path);
  const post = (path, json) => host.json('POST', path, {json});
  const view = id => get(control(id) + '/release');
  const programs = async () => (await get(api)).plugins;
  function applied(task, id) {
    assert.equal(task.status, 'done', id + ' ' + task.error);
    assert.equal(task.needs_restart, false, id);
    assert.equal(host.child.pid, pid);
  }
  const remote = await connectDeliveryMarket(kit,lifecycle,[{host}]);
  async function install(file) {
    const job = await remote.install(file);
    applied(await host.pollPluginTask(job.id,{timeoutMs:120000}), basename(file));
  }
  for (const id of order) await install(current.get(prefix(id)));
  const grants = new Map((await programs()).map(p => [p.id, [...p.permissions_granted].sort()]));
  assert.deepEqual(grants.get(opensky.id), openskyGrants.toSorted());
  const {session_id} = await host.createSession({title:'Delivery continuity'});
  const mock = await fixtureModel(lifecycle,[{host}]);

  async function probe(id, patched, negative=false) {
    const row = (await programs()).find(p => p.id === prefix(id));
    return probeRelease(host,undefined,row,id,patched,grants,session_id,negative ? brokenVersion(id) : undefined);
  }

  // Verify the exact rollback point without stopping the long-lived consumer.
  // Never share the live SQLite, vault, or plugin ledger with the cold reader.
  async function recover(id,subject,run,originalStatus) {
    const dir=mkdtempSync(join(kit.stage,'restore-'));
    const snapshot=peerSnapshot(host,[]);
    const dataDir=join(dir,'data');
    let fresh;
    try {
      // A live WAL can checkpoint between copying the database and the log.
      // Each backup holds a consistent read snapshot of the committed pages.
      const dbs=['agistack.db','identity.db'];
      const liveFiles=new Set(dbs.flatMap(name=>['','-wal','-shm','-journal']
        .map(suffix=>join(host.dataDir,name+suffix))));
      cpSync(host.dataDir,dataDir,{recursive:true,mode:constants.COPYFILE_FICLONE,
        filter:file=>!liveFiles.has(file) && !lstatSync(file).isSocket()});
      for (const name of dbs) {
        const db=new DatabaseSync(join(host.dataDir,name),{readOnly:true});
        try {
          await backup(db,join(dataDir,name));
        } finally {
          db.close();
        }
      }
      fresh=await startHost({...options,dataDir});
      assert.notEqual(fresh.child.pid,pid);
      assert.deepEqual(peerSnapshot(fresh,[]),snapshot);
      const rows=(await fresh.json('GET',api)).plugins;
      const row=rows.find(p=>p.id===prefix(subject));
      assert.equal(await probeRelease(fresh,undefined,row,subject,false,grants,session_id),originalStatus);
      await run.restore({host:fresh});
      const cold=await exerciseBusiness({host:fresh},mock,subject,kit.options.workspaceDir);
      await cold('cold');
      assert.equal(host.child.exitCode,null);
      assert.deepEqual(peerSnapshot(host,[]),snapshot);
      console.log('Desktop cold rollback',id,subject);
    } finally {
      await fresh?.stop();
      rmSync(dir,{recursive:true,force:true});
    }
  }

  async function roundTrip(id, member = "workflows", negative = false) {
    const bundle = id === envelope;
    const subject = bundle ? member : id;
    const other = children.find(name=>name!==subject);
    const changing = (bundle ? [envelope, ...children] : [id]).map(prefix);
    const otherLives = async () => livePeers(await programs(),changing);
    const beforeLives = await otherLives();
    const fixed = peerSnapshot(host, changing);
    const before = await view(id);
    const sibling = bundle && await view(other);
    const run = await exerciseBusiness({host},mock,subject,kit.options.workspaceDir);
    const originalStatus = await probe(subject, false);
    await run('original');
    const second = bundle && member === 'orchestration';
    const packagePath = negative ? (bundle ? brokenEnvelope : regressions.get(id) ?? broken) : bundle ? (second ? siblingPatch : patch) : next.get(prefix(id));
    const update = await remote.update(packagePath,host);
    applied(await host.pollPluginTask(update.id,{timeoutMs:120000}), id);
    const live = await view(id);
    assert.equal(live.previous_artifact, before.artifact, id);
    assert.notEqual(live.artifact, before.artifact, id);
    assert.ok(BigInt(live.revision) > BigInt(before.revision), id);
    const patchedStatus = await probe(subject, true, negative);
    await exerciseUpdate(run,negative,subject);
    if (descriptor(id).runtime.kind === 'mcp') assert.notEqual(patchedStatus,originalStatus,id);
    assert.deepEqual(peerSnapshot(host, changing), fixed);
    assert.deepEqual(await otherLives(), beforeLives, 'other plugin active state changed: '+id);
    if (bundle) assert.deepEqual(await view(other), sibling);

    const job = await post(control(id) + '/rollback/' + live.revision);
    applied(await host.pollPluginTask(job.id,{timeoutMs:120000}), id);
    const back = await view(id);
    assert.equal(back.artifact, before.artifact, id);
    assert.equal(back.previous_artifact, live.artifact, id);
    assert.ok(BigInt(back.revision) > BigInt(live.revision), id);
    assert.equal(await probe(subject, false), originalStatus, id);
    await run('rollback');
    assert.deepEqual(peerSnapshot(host, changing), fixed);
    assert.deepEqual(await otherLives(), beforeLives, 'other plugin active state changed: '+id);
    if (bundle) assert.deepEqual(await view(other), sibling);
    await remote.withdraw(host);
    await recover(id,subject,run,originalStatus);
    console.log(negative?'Desktop rejected broken behavior and restored':'Desktop updated and restored',id);
  }
  for (const id of order) await roundTrip(id);
  for (const id of regressions.keys()) await roundTrip(id,id,true);
  await roundTrip('workflows','workflows',true);
  await install(old);
  await roundTrip(envelope);
  await roundTrip(envelope, 'orchestration');
  await roundTrip(envelope,'workflows',true);
  assert.equal(host.child.pid, pid);
  remote.assertDownloaded();
  const restored = peerSnapshot(host, []);
  await host.stop({keepDirs:true});
  host = await startHost(options);
  pid = host.child.pid;
  await remote.refresh({host});
  assert.deepEqual(peerSnapshot(host, []), restored);
  for (const id of order) {
    await probe(id, false);
    const run = await exerciseBusiness({host},mock,id,kit.options.workspaceDir);
    await run('cold');
  }
  await get('/api/v1/p/agistack.agent-runtime/sessions/' + session_id + '/events');
  assert.equal(digest(binary), frozen);
  t.diagnostic('full run and restart completed');
  const detached=await host.json('DELETE',control(envelope));
  const detachJob=await host.pollPluginTask(detached.id,{timeoutMs:120000});
  assert.equal(detachJob.status,'done',detachJob.error);
  for (const member of children) {
    const row=(await programs()).find(p=>p.id===prefix(member));
    assert.equal(row.source,'local');
    assert.equal(row.enabled,true);
    assert.equal(row.can_uninstall,true);
    await roundTrip(member);
  }
  await roundTrip('workflows','workflows',true);
  assert.equal(digest(binary), frozen);
  t.diagnostic('detached and independently updated and restored both children');
  if (process.env.AGISTACK_DELIVERY_BUILD==='release') {
    const {verifyPackagedUpdates} = await import('./lib/delivery_shell.mjs');
    await verifyPackagedUpdates({kit,lifecycle,order,current,next,old,patch,siblingPatch});
    assert.equal(digest(binary),frozen);
  }
});
