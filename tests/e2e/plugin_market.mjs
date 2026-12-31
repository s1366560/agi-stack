// Complete publisher-to-runtime exercise, using a new keyring and no registry.
import assert from 'node:assert/strict';
import test from 'node:test';
import {basename, join} from 'node:path';
import {copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync} from 'node:fs';
import {signedPackages} from './lib/signed_packages.mjs';
import {assertBinaryExists, DEFAULT_TIMEOUT_MS} from './lib/env.mjs';
import {buildAutomationRelease} from './lib/automation_release.mjs';
import {parseToml} from '../../scripts/plugin-governance/toml.mjs';
import {verifyPublication} from '../../scripts/check-market-publication.mjs';
import {startHost} from './lib/host_process.mjs';
import {startMockLlm} from './lib/mock_llm.mjs';
import {approveFixtureTools, extractToolResultText, findToolResults, startCloudWithSuperadmin} from './lib/scenario_helpers.mjs';

test('6. signed offline market, DSH previews and full package restart', async t => {
  const kit = signedPackages();
  const {stage,cli} = kit;
  let host;
  const model = await startMockLlm();
  t.after(async () => {
    await host?.stop();
    await model.close();
    kit.cleanup();
  });
  const preview = data => {
    const file = join(stage,'preview.json');
    writeFileSync(file, JSON.stringify(data));
    return JSON.parse(cli('preview',file,'--base-url','https://market.example/index.json'));
  };
  const sources = [{type:'npm'},{type:'git',url:'https://git.example/p',commit:'a'.repeat(40)}];
  const dsh = preview({format:1,title:'M',plugins:[{name:'p',icon:'p.svg',versions:sources.map((source,i) =>
    ({version:'1.0.'+i,publishTimestamp:1,source,download_url:'https://untrusted.example/artifact'}))}]});
  assert.equal(dsh.kind,'dsh');
  assert.equal(dsh.items[0].install_spec,'');
  assert.equal(dsh.items[0].icon_url,'https://market.example/p.svg');
  assert.equal(dsh.items[0].versions[0].version,'1.0.1');
  assert.ok(dsh.items[0].versions.every(v => !v.download_url));
  const bundle = preview({name:'example', version:'1.0.0', dsh:{bundle:{patch:['./first.yml','./more/next.yml']}}});
  assert.deepEqual(bundle.patches,['first.yml','more/next.yml']);
  assert.equal(bundle.installable,false);

  const packages = join(stage,'packages');
  mkdirSync(packages);
  const envelope = 'agistack.automations';
  const ids = readdirSync('plugins').filter(dir => dir !== envelope && dir.startsWith('agistack.') && existsSync(join('plugins',dir,'agistack-plugin.toml')));
  assert.ok(ids.length >= 22);
  const files = new Map();
  const signedPaths = await kit.packAll(ids.map(id => id.slice('agistack.'.length)));
  for (let i = 0; i < ids.length; i += 1) {
    const id = ids[i];
    const target = join(packages, basename(signedPaths[i]));
    copyFileSync(signedPaths[i], target);
    files.set(id, target);
  }
  const automationFile = buildAutomationRelease(kit,files,packages);
  const [first,second] = files.values();
  const compare = file => cli('verify',first,'--trusted-keys',join(stage,'trusted.json'),'--same-payload-as',file);
  compare(first);
  assert.throws(() => compare(second),/payload|different|mismatch|changed/i);
  const input = join(stage,'sources.yaml');
  const index = join(stage,'index.json');
  writeFileSync(input,'trusted_keys: trusted.json\nsources:\n  - kind: directory\n    path: packages\n    base_url: https://cdn.example.org/packages\n');
  const v2 = join(stage,'v2','index.json');
  const v3 = join(stage,'v3','index.json');
  cli('index-gen','--input',input,'--output',index,'--v2-output',v2,'--v3-output',v3,'--sign-key',join(stage,'publisher.key'));
  cli('index-verify',index,'--trusted-keys',join(stage,'trusted.json'));
  cli('index-verify',v2,'--trusted-keys',join(stage,'trusted.json'));
  verifyPublication({host:assertBinaryExists('host'),index:v3,keys:join(stage,'trusted.json'),plugins:'plugins'});
  const parsed = JSON.parse(cli('preview',index,'--base-url','https://market.example/index.json'));
  assert.equal(parsed.kind,'agistack');
  const legacy = ids.filter(id => !parseToml(readFileSync(join('plugins',id,'agistack-plugin.toml'),'utf8')).delivery);
  assert.deepEqual(parsed.items.map(p=>p.id).sort(),legacy.sort());
  const listed = file => JSON.parse(readFileSync(file,'utf8')).packages.map(p=>p.id).sort();
  assert.deepEqual(listed(v2), [...legacy, envelope].sort());
  assert.deepEqual(listed(v3), [...ids, envelope].sort());
  ids.sort();
  assert.ok(parsed.items.every(p=>p.install_spec===p.id && p.versions[0].signer_key_id));

  // Keep the original signed releases for older hosts. Run the whole new
  // install through the physical distribution, including bundled members.
  const distribution = join(stage, 'distribution');
  cli('bundle', packages, '--out-dir', distribution, '--key', join(stage, 'publisher.key'));
  const outputs = readdirSync(distribution);
  const children = ['agistack.orchestration', 'agistack.workflows'];
  const families = [
    ['agistack.agent-runtime', 'agistack.deliverables', 'agistack.bot-agent-bridge'],
    ['agistack.plan-todo', 'agistack.subagent-team'],
    [envelope, ...children],
  ];
  const standalone = ids.filter(id => !families.flat().includes(id));
  const bundles = families.slice(0, 2).map(([root]) => root + '.agibundle');
  const expected = [...bundles, basename(automationFile), ...standalone.map(id => basename(files.get(id)))];
  assert.deepEqual(outputs.sort(), expected.sort());
  assert.equal(outputs.length, ids.length - 4);
  assert.deepEqual(readFileSync(join(distribution, basename(automationFile))), readFileSync(automationFile));
  for (const file of [...bundles, basename(automationFile)]) {
    cli('verify', join(distribution, file), '--trusted-keys', join(stage, 'trusted.json'));
  }
  kit.trust(kit.options.dataDir,kit.options.profile);
  host = await startHost({...kit.options,skipDefaultPlugins:true,extraArgs:['--seed-plugins-dir',distribution]});
  const packs = () => host.json('GET','/api/v1/plugins/market/packs');
  const initial = await packs();
  assert.equal(initial.filter(p=>p.category!=='bundle').length,4);
  const products = initial.filter(p=>p.category==='bundle');
  assert.equal(products.length, families.length);
  for (const family of families) {
    assert.deepEqual(products.find(p=>p.id===family[0])?.plugin_ids.toSorted(), family.toSorted());
  }
  assert.ok(initial.every(p=>p.installed_count===0));
  assert.ok(initial.find(p=>p.id==='developer-workstation')?.plugin_ids.includes('agistack.rightbar'));
  // The old memory preset names the independent children. Install the new
  // envelope only after its runtime provider is active, then replay all presets.
  const selected = initial.filter(p=>p.id!==envelope && p.id!=='memory-and-workflows');
  const grouped = new Set(selected.flatMap(p=>p.plugin_ids));
  const independent = ids.filter(id=>!children.includes(id));
  const specs = [...selected.map(p=>'pack:'+p.id), ...independent.filter(id=>!grouped.has(id))];
  const catalogTimeout = Math.max(DEFAULT_TIMEOUT_MS,ids.length * 12000);
  const resolve = specs => host.json('POST','/api/v1/plugins/market/plan',{json:{specs},timeoutMs:catalogTimeout});
  async function installPlan(specs, targets) {
    const plan = await resolve(specs);
    assert.deepEqual(plan.unresolved,[]);
    assert.equal(plan.to_install_count,targets.length);
    const order = plan.steps.map(s=>s.plugin_id);
    assert.deepEqual(order.toSorted(),targets.toSorted());
    const batch = await host.json('POST','/api/v1/plugins/install/batch',{json:{specs,plan_sha256:plan.plan_sha256},timeoutMs:catalogTimeout});
    assert.equal(batch.enqueued_tasks.length,targets.length);
    for (const entry of batch.enqueued_tasks) {
      const task=await host.pollPluginTask(entry.id,{timeoutMs:Math.max(60000,DEFAULT_TIMEOUT_MS)});
      assert.equal(task.status,'done',entry.plugin_id+' '+(task.error||task.status));
    }
    return order;
  }
  const order = await installPlan(specs,independent);
  assert.ok(order.indexOf('agistack.mcp') < order.indexOf('agistack.lsp'));
  await installPlan(['pack:'+envelope],[envelope]);
  const all = [...ids,envelope].sort();
  const rows = async () => (await host.json('GET','/api/v1/plugins')).plugins;
  const assertAutomation = async enabled => {
    const installed = new Map((await rows()).map(row=>[row.id,row]));
    assert.deepEqual(installed.get(envelope).permissions_granted,[]);
    for (const id of children) {
      const row = installed.get(id);
      assert.equal(row.source,'component:'+envelope);
      assert.equal(row.can_uninstall,false);
      assert.equal(row.enabled,enabled.includes(id));
      assert.equal(row.permissions_granted.includes('ui:notify'),false);
      if (row.enabled) assert.deepEqual(row.permissions_granted.toSorted(),row.permissions_required.toSorted());
    }
  };
  await assertAutomation([]);
  for (const [index,id] of children.entries()) {
    await host.json('POST','/api/v1/plugins/'+id+'/toggle',{json:{enabled:true,cascade:false}});
    await assertAutomation(children.slice(0,index+1));
  }
  const replay = await resolve(initial.map(p=>'pack:'+p.id));
  assert.deepEqual(replay.unresolved,[]);
  assert.equal(replay.to_install_count,0);
  assert.deepEqual(replay.steps.map(s=>s.plugin_id).sort(),[...new Set(initial.flatMap(p=>p.plugin_ids))].sort());
  assert.ok((await packs()).every(p=>p.installed_count===p.total_count));
  const assertStates = async state => {
    const plugins = await rows();
    assert.deepEqual(plugins.map(r=>r.id).sort(),all);
    assert.deepEqual(plugins.filter(r=>r.state===state).map(r=>r.id).sort(),all);
    if (state==='active') await assertAutomation(children);
  };
  await assertStates('active');
  const {slots} = await host.json('GET','/api/v1/ui/assembly');
  const tabs = slots.filter(s=>s.slot==='rightbar.tab.body' && s.tab && s.module_url);
  for (const pair of ['agistack.dev-workspace:files','agistack.dev-workspace:terminal',
    'agistack.deliverables:changes','agistack.plan-todo:plan']) {
    assert.ok(tabs.some(s=>s.plugin_id+':'+s.id===pair), 'missing signed panel '+pair);
  }
  t.diagnostic(all.length+' signed components active in '+outputs.length+' products');
  const api='/api/v1/p/agistack.';
  const get = path => host.json('GET',api+path);
  const {session_id} = await host.createSession({title:'delivery'});
  const session='agent-runtime/sessions/'+session_id;
  const workflows=api+'workflows/workflows';
  await host.json('POST',workflows,{json:{id:'json-output',name:'Structured output',steps:[
    {kind:'ptc_script',id:'object',source:'return {ok:true};'},
    {kind:'ptc_script',id:'array',source:'return [42,false,null];'},
    {kind:'ptc_script',id:'last',source:'return "done";'},
  ]}});
  const run=await host.json('POST',workflows+'/json-output/run',{json:{session_id}});
  assert.equal(run.status,'completed',JSON.stringify(run.steps));
  assert.deepEqual(run.steps.map(step=>step.output),['{"ok":true}','[42,false,null]','done']);
  await host.configureMockLlm(model);
  model.enqueueTurns([{toolCalls:[
    {id:'deny-diagnostics',name:'runtime_inspect',arguments:{scope:'diagnostics'}},
    {id:'present',name:'present_deliverable',arguments:{kind:'report',title:'Report',content:'Package result'}},
    {id:'inspect',name:'runtime_inspect',arguments:{scope:'services'}},
    {id:'deny-inspect',name:'plugin_manager',arguments:{action:'inspect'}},
    {id:'list',name:'plugin_manager',arguments:{action:'list'}},
    {id:'deny-install',name:'plugin_manager',arguments:{action:'disable',plugin_id:'agistack.observability'}},
  ]},{text:'Done'}]);
  // A stale model can still propose removed options. Reject these before
  // prompting while retaining the normal approval policy for an allowed call.
  await Promise.all([
    host.json('POST',api+session+'/messages',{json:{message:'Show report'}}),
    // The first turn cold-starts multiple on-demand workers in the full catalog.
    approveFixtureTools(host,session_id,[['list','plugin_manager']],{timeoutMs:DEFAULT_TIMEOUT_MS}),
  ]);
  const events=await get(session+'/events');
  for(const call of ['present','inspect','list']) {
    const [result]=findToolResults(events,call);
    assert.equal(result?.is_error,false, result ? extractToolResultText(result).slice(0,120):call);
  }
  for(const call of ['deny-diagnostics','deny-inspect','deny-install']) {
    const [result]=findToolResults(events,call);
    assert.equal(result?.error?.code,'SESSION_MANAGEMENT_DENIED',call);
    assert.equal(result?.error?.effect,'none',call);
    assert.match(extractToolResultText(result),call==='deny-diagnostics' ? /tools/ : /list/);
  }
  const tools=model.requests.find(req=>req.body?.tools?.some(t=>t.function?.name==='runtime_inspect'))?.body.tools;
  const schema=name=>tools?.find(t=>t.function?.name===name)?.function.parameters.properties;
  assert.deepEqual(schema('plugin_manager')?.action.enum,['list']);
  assert.ok(!schema('runtime_inspect').scope.enum.includes('diagnostics'));
  await assertStates('active');
  const items=()=>get('deliverables/sessions/'+session_id+'/deliverables');
  assert.equal((await items())[0].content,'Package result');
  const firstPage = await get('deliverables/sessions/'+session_id+'/deliverables?limit=1');
  assert.equal(firstPage.items[0].id,'call-present');
  assert.equal(firstPage.next_cursor,null);
  assert.ok((await get('observability/summary')).total_turns>0);
  await host.stop();
  // Safe mode still reads and verifies the installed catalog on disk.
  host=await startHost({...kit.options,disableExternalPlugins:true,bootTimeoutMs:catalogTimeout});
  await assertStates('disposed');
  await host.stop();
  host=await startHost({...kit.options,bootTimeoutMs:catalogTimeout});
  await assertStates('active');
  assert.equal((await items())[0].content,'Package result');
  assert.ok((await get('subagent-team/status')).active);
});

test('fresh automation bootstrap orders a later runtime provider before its disabled components', async t => {
  const kit = signedPackages();
  t.after(kit.cleanup);
  const components = ['orchestration', 'workflows'];
  const files = new Map(components.map(name => ['agistack.' + name, kit.pack(name)]));
  const bundle = buildAutomationRelease(kit, files, kit.stage);
  kit.trust(kit.options.dataDir, 'desktop');
  const bootstrap = (...files) => startHost({
    ...kit.options, extraArgs: files.flatMap(file => ['--plugin-package', file]),
  });
  // An unrelated valid package cannot satisfy this dependency. The whole
  // preflight must fail before even that first package is installed.
  await assert.rejects(async () => {
    const unexpected = await bootstrap(kit.pack('llm-router'), bundle);
    await unexpected.stop();
  }, /capability:agent-runtime/);
  // Repeating the same bootstrap must not activate either component.
  for (let boot = 0; boot < 2; boot++) {
    const host = await bootstrap(bundle, kit.pack('agent-runtime'));
    try {
      const { plugins } = await host.json('GET', '/api/v1/plugins');
      assert.ok(!plugins.some(row => row.id === 'agistack.llm-router'));
      assert.equal(plugins.find(row => row.id === 'agistack.agent-runtime')?.enabled, true);
      for (const id of files.keys()) {
        const row = plugins.find(item => item.id === id);
        assert.equal(row?.source, 'component:agistack.automations', id);
        assert.equal(row.enabled, false, id);
      }
    } finally {
      await host.stop();
    }
  }
});

test('signed automation package adopts a workflow run and preserves grants across restart', async t => {
  const kit=signedPackages();
  let host;
  t.after(async () => {
    await host?.stop();
    kit.cleanup();
  });
  const envelope = 'agistack.automations';
  const services = ['orchestration','workflows'];
  const components = services.map(name=>'agistack.'+name);
  const archives = join(kit.stage,'automation');
  mkdirSync(archives);
  const options = {...kit.options,extraArgs:['--local-market-dir',archives]};
  host=await startHost(options);
  await kit.install(host,['llm-router','agent-runtime','ptc-wasm',...services],undefined,{notifications:['workflows']});
  const files = new Map(components.map((id,i)=>[id,kit.pack(services[i])]));
  for (const file of files.values()) copyFileSync(file, join(archives,basename(file)));
  buildAutomationRelease(kit,files,archives);
  const api='/api/v1/plugins';
  const market=async ()=>(await host.json('GET',api+'/market/search?index_id=agistack-local')).items;
  const initial=await market();
  assert.equal(initial.length,3);
  const spec=initial.find(row=>row.id===envelope).install_spec;
  const { session_id } = await host.createSession({title:'Migration'});
  const base = '/api/v1/p/agistack.workflows';
  await host.json('POST',base+'/workflows',{json:{id:'example',name:'Example',steps:[
    {kind:'ptc_script',id:'value',source:'return 42;'},
  ]}});
  const run = await host.json('POST',base+'/workflows/example/run',{json:{session_id}});
  assert.equal(run.status,'completed');
  assert.ok(run.run_id);
  const preview=await host.json('POST',api+'/inspect',{json:{spec}});
  assert.ok(preview.trusted && preview.entries_valid,preview.entry_error);
  assert.deepEqual(preview.permissions_required,[]);
  const task=await host.json('POST',api+'/install',{json:{spec,expected_sha256:preview.package_sha256}});
  const adopted=await host.pollPluginTask(task.id);
  assert.equal(adopted.status,'done',adopted.error);
  const check=async managed=>{
    const offers=await market();
    if (managed) assert.deepEqual(offers.map(row=>row.id),[envelope]);
    else assert.equal(offers.length,3);
    const rows=(await host.json('GET',api)).plugins.filter(row=>components.includes(row.id));
    assert.deepEqual(rows.map(row=>row.id).sort(),components);
    for (const row of rows) {
      assert.equal(row.source,managed?'component:'+envelope:'local');
      assert.equal(row.enabled,true);
      assert.equal(row.can_uninstall,!managed);
      assert.equal(row.permissions_granted.includes('ui:notify'),row.id===components[1]);
    }
    const history=await host.json('GET',base+'/runs?session_id='+encodeURIComponent(session_id));
    assert.ok(history.some(entry=>entry.run_id===run.run_id && entry.status==='completed'));
  };
  await check(true);
  await host.stop();
  // A cold debug Host revalidates all five signed Wasm packages on restart.
  host=await startHost({...options,bootTimeoutMs:90_000});
  await check(true);
  const detach=await host.json('DELETE',api+'/'+envelope);
  const detached=await host.pollPluginTask(detach.id);
  assert.equal(detached.status,'done',detached.error);
  await check(false);
});

test('Cloud keeps development market DNS separate from persistent per-purpose rules', async t => {
  const path = '/api/v1/security/network-policy';
  const {host, adminAuth: auth} = await startCloudWithSuperadmin(t, {
    hostOpts: {extraArgs: ['--dev-market-fake-dns']},
  });
  const get = () => host.json('GET', path, {auth});
  const original = await get();
  assert.equal(original.dev_market_fake_dns, true);
  assert.equal(original.policy.mode, 'strict');
  assert.equal(original.policy.allow_synthetic_dns, false);
  assert.equal(original.policy.synthetic_dns_grants, undefined);
  const save = (revision, policy) => host.request('PUT', path, {auth, json:{revision, policy}});
  const base = {...original.policy, mode:'custom', blocked_hosts:['s1366560.github.io']};
  const rules = {market:['GitHub.COM'], web_fetch:['docs.example.org'], mcp:['tools.example.org']};
  const invalid = await save(original.revision, {...base, synthetic_dns_grants:{market:['*.example.org']}});
  assert.equal(invalid.status, 400);
  assert.equal((await get()).revision, original.revision);
  const updated = await save(original.revision, {...base, synthetic_dns_grants:rules});
  assert.equal(updated.status, 200);
  assert.deepEqual(updated.json.policy.synthetic_dns_grants, {...rules,market:['github.com']});
  assert.equal((await save(original.revision, original.policy)).status,409);

  // No DNS or external server is required. The explicit block beats the dev overlay.
  const probe = (purpose,url) => host.request('POST',path+'/test',{auth,json:{purpose,url}});
  const denied = await probe('market','https://s1366560.github.io/');
  assert.equal(denied.json.allowed,false);
  assert.match(denied.json.reason,/blocklist/);
  assert.equal((await probe('other','https://s1366560.github.io/')).status,400);
  for (const purpose of ['general','market','web_fetch','mcp']) {
    assert.equal((await probe(purpose,'https://198.18.0.1')).json.allowed,false);
  }
  const inspect = await host.request('POST','/api/v1/plugins/inspect',{
    auth,json:{spec:'agistack.cloud-edge@0.2.8'},
  });
  assert.equal(inspect.status,400);
  assert.match(inspect.json.error,/MARKET_NETWORK_DENIED.*s1366560\.github\.io/);
  assert.doesNotMatch(inspect.json.error,/package path not found/);

  await host.stop({keepDirs:true});
  let restarted;
  t.after(async () => {
    await restarted?.host.stop();
    await host.cleanupDirs();
  });
  restarted = await startCloudWithSuperadmin(t, {
    hostOpts: {dataDir:host.dataDir,workspaceDir:host.workspaceDir},
  });
  const active = await restarted.host.json('GET', path, {auth:restarted.adminAuth});
  assert.ok(!active.dev_market_fake_dns);
  assert.deepEqual(active.policy,updated.json.policy);
  const reset = await restarted.host.json('PUT', path, {
    auth:restarted.adminAuth,json:{revision:active.revision,policy:original.policy},
  });
  assert.deepEqual(reset.policy,original.policy);
});
