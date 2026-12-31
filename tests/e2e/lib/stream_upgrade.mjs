// Change signed package sources only. Both versions use the same host,
// transport, browser, model endpoint and principal.
import { chat, sessionList } from './plugin_frames.mjs';
import assert from 'node:assert/strict';
import {writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {fixtureSource,legacyServiceManifest,stageCuaFixture,writeFixtureManifest} from './packaged_fixture.mjs';

// Reproduce two real, independent history reads straddling the first turn.
// The snapshot is already back when we send. Let the page request reach the
// server only once the live stream is on screen, without editing any replies.
export async function sendDuringHistoryLoad(page,id,send) {
  const session='/api/v1/p/agistack.agent-runtime/sessions/'+encodeURIComponent(id);
  const history=url=>url.pathname===session+'/events' && url.searchParams.has('limit');
  const release=Promise.withResolvers();
  const hold=async route=>{await release.promise; await route.continue();};
  await page.route(history,hold);
  try {
    const [snapshot]=await Promise.all([
      page.waitForResponse(r=>r.request().method()==='GET' && new URL(r.url()).pathname===session),
      page.waitForRequest(r=>history(new URL(r.url()))),
      sessionList(page).getByTestId('session-item-'+id).locator('.session-item-hit').click(),
    ]);
    assert.equal((await snapshot.json()).current_turn,0);
    const live=await send();
    const response=page.waitForResponse(r=>history(new URL(r.url())));
    release.resolve();
    const events=await (await response).json();
    assert.ok(events.some(row=>row.event_type==='turn_start'),'history must contain the live turn');
    return live;
  } finally {
    release.resolve();
    await page.unroute(history,hold);
  }
}

export async function cancelLiveStream({page,sockets,wires},id) {
  const frame=wires.findLast(f=>f.session_id===id && f.wire==='stream_frame');
  assert.ok(frame,'expected a live stream before cancellation');
  const [sent]=await Promise.all([
    sockets[0].waitForEvent('framesent',{predicate:({payload})=>JSON.parse(String(payload)).type==='cancel'}),
    chat(page).locator('.composer-stop-btn').click(),
  ]);
  const command=JSON.parse(String(sent.payload));
  assert.equal(command.session_id,id);
  assert.equal(command.expected_turn,frame.frame.turn,'cancel must target the displayed stream');
}

// Reproduce pre-slot backend-only packages without inheriting the current
// UI's optional notification grant or its sandbox declaration.
export function withoutUi(manifest) {
  return manifest.replace(/^    "ui:.+",$\n/gm,'')
    .replace(/^optional = \["ui:notify"\]\n/m,'')
    .replace(/^\[ui\]\n[\s\S]*$/m,'[assets]\n');
}

export function release(kit,id,edits,legacy,{desktopHelper,firstManifest}={}) {
  const {dir,backend,read,manifest}=fixtureSource(kit.stage,id);
  const pack=version=>{
    if (id==='cua') {
      const fixture=desktopHelper ? desktopHelper(version) : kit.options.env.AGISTACK_CUA_HELPER_BIN;
      if (fixture) stageCuaFixture(dir,fixture);
    }
    return kit.pack(id,dir,{cacheKey:id+'-'+version});
  };
  if (firstManifest) writeFixtureManifest(dir,firstManifest(read(manifest)));
  // A fixture with unmodified sources is the immutable checkout. Reuse only
  // its unsigned build, then sign it with this test's isolated publisher key.
  const checkout=!firstManifest && !desktopHelper &&
    ['llm-router','agent-runtime','ptc-wasm','skills-rules','tools-workspace','dev-workspace',
      'cua','mcp','bot','bot-agent-bridge','bot-acp'].includes(id);
  const one=checkout ? kit.pack(id) : pack(1);
  const version=read(manifest).replace(/^(version = "\d+\.\d+\.)(\d+)"/m,
    (_,base,n)=>base+(Number(n)+1)+'"');
  assert.notEqual(version,read(manifest));
  writeFixtureManifest(dir,version);
  for (const [file,before,after] of edits) {
    const updated=read(file).replace(before,after);
    assert.notEqual(updated,read(file),'Missing test variant in '+file);
    writeFileSync(join(dir,file),updated);
  }
  const two=pack(2);
  if(!legacy) return [one,two];
  // Reproduce the pre-stream delegation ABI with the current SDK.
  for (const [file] of edits) writeFileSync(join(dir,file),read(file));
  const [name,old]={
    'agent-runtime':['AgentRuntimeGuest','0.2.6'],
    'llm-router':['LlmRouterGuest','0.2.4'],
    'bot':['BotGuest','0.2.3'],
    'bot-agent-bridge':['AgentBridgeGuest','0.2.2'],
    'bot-acp':['AcpBridgeGuest','0.2.2'],
  }[id];
  let previous=read(manifest).replace('parallel = true\n','').replace(/^version = ".+"$/m,'version = "'+old+'"');
  if (id==='bot' || id==='bot-acp') previous=previous.replace(/^max_(memory_bytes|fuel|wall_ms) = .+\n/gm,'');
  if (id==='bot') {
    previous=previous.replace('schema_version = "3.0"','schema_version = "2.1"')
      .replace(/\[delivery\][\s\S]*?\[compatibility\]/,'[compatibility]')
      .replace(/^required_capabilities = .+$/m,'[compatibility.service_contracts]\nbot = "^2.1.0"')
      .replace(/^version_range = .+\n/gm,'')
      .replace(/^    "event:request:host.journal_worker",[\s\S]*?^    "event:handle:bot.worker.tick.v1",/m,
        '    "event:request:host.service.bot",')
      .replace(/^\[\[events.handles\]\]\ntopic = "bot.worker.tick.v1"\ndescription = .+\n\n/m,'')
      .replace('[events]\n','[events]\nhandles = []\n');
    for (const [provider,capability] of [
      ['llm-router','llm'],['tools-workspace','workspace-tools'],['mcp','mcp'],
      ['bot-agent-bridge','bot.agent.v1'],['bot-acp','bot.acp.v1'],
    ]) previous=previous.replace('target = "agistack.'+provider+'"','target = "capability:'+capability+'"');
  }
  if (id==='bot-acp') {
    // The old ACP service owned its own sessions. It did not expose a
    // continuation or request a scoped duplex channel.
    previous=previous.replace('schema_version = "3.0"','schema_version = "2.1"')
      .replace(/\[delivery\][\s\S]*?\[compatibility\]/,'[compatibility]')
      .replace(/^required_capabilities = .+$/m,'[compatibility.service_contracts]\nbot-acp = "^1.0.0"')
      .replace(/^(execution|activation|subscribes) = .+\n/gm,'')
      .replace('"event:request:host.sandbox_duplex",','"event:request:host.service.bot-acp",')
      .replace('    "event:request:bot.acp.channel.v1",\n    "event:handle:bot.acp.channel.v1",',
        '    "event:subscribe:host.plugin.deactivated",')
      .replace(/\[\[events.handles\]\]\ntopic = "bot.acp.channel.v1"\ndescription = .+/,
        '[[events.subscribes]]\ntopic = "host.plugin.deactivated"\ndescription = "Stop live delegations when the requester or provider unloads"');
  }
  if (id==='bot-agent-bridge') {
    // The historical adapter delegated to the compiled service and used
    // the optional Agent capability before asynchronous Host tasks existed.
    previous=previous.replace('schema_version = "3.0"','schema_version = "2.1"')
      .replace(/\[delivery\][\s\S]*?\[compatibility\]/,'[compatibility]')
      .replace(/^required_capabilities = .+$/m,'[compatibility.service_contracts]\nbot-agent-bridge = "^1.0.0"')
      .replace(/^(execution|activation|version_range) = .+\n/gm,'')
      .replace('target = "agistack.agent-runtime"','target = "capability:agent-runtime"')
      .replace('"event:request:host.task",','"event:request:host.service.bot-agent-bridge",')
      .replace('    "event:request:agent.command.targets",','    "event:subscribe:host.plugin.deactivated",\n    "event:request:agent.command.targets",')
      .replace(/^subscribes = \[\]\n/m,'')
      .replace('[[events.handles]]','[[events.subscribes]]\ntopic = "host.plugin.deactivated"\ndescription = "Stop live delegations when the requester or provider unloads"\n\n[[events.handles]]');
  }
  if (id==='agent-runtime' || id==='llm-router') {
    previous=legacyServiceManifest(previous,id);
  }
  if (id==='agent-runtime') {
    previous = previous.replace('agent-runtime = "^1.1.0"', 'agent-runtime = "^1.0.0"')
      .replace(/^    "event:request:(?:cua\.permission|opensky\.sharing)\.check",\n/gm, '');
    // The 0.2.6 signer never granted a dedicated continuation route.
    assert.doesNotMatch(previous, /\/operations\/\{id\}\/resume/);
  }
  writeFixtureManifest(dir,previous);
  writeFileSync(join(backend,'src/guest.rs'),
    'agistack_plugin_sdk::delegate_service!('+name+', '+name+'Factory, "'+id+'");\n');
  return [one,two,pack('legacy')];
}

export async function streamPackages(kit,{legacy=false}={}) {
  const [model1,model2,oldModel]=release(kit,'llm-router',[
    ['backend/src/protocol.rs',/body\["stream_options"\]\s*=\s*json!\(\{"include_usage":\s*true\}\);/,
      '$&\n        body["store"] = json!(false);'],
    ['ui/src/styles/selector.css','font-weight: 500;','font-weight: 700;'],
  ],legacy);
  const [agent1,agent2,oldAgent]=release(kit,'agent-runtime',[
    ['backend/src/policy.rs','const USER_MESSAGE_PREFIX: &str = "";','const USER_MESSAGE_PREFIX: &str = "[V2] ";'],
    ['ui/src/ChatWorkbench.tsx','<div className="chat-topbar-right">',
      '<div className="chat-topbar-right" style={{flexDirection:"row-reverse"}}>'],
  ],legacy);
  return {model1,model2,agent1,agent2,oldModel,oldAgent};
}

// A successful operation alone does not establish that the v2 adapter was
// retired. Verify the authority actually mounted after promotion and rollback.
export async function assertResourceGrants(host, expected) {
  const {plugins} = await host.json('GET', '/api/v1/plugins');
  for (const [id, port] of Object.entries(expected)) {
    const plugin = plugins.find(item => item.id === id);
    assert.ok(plugin, 'missing plugin ' + id);
    const grants = plugin.permissions_granted;
    assert.ok(grants.includes('event:request:host.' + port), 'missing resource authority for ' + id);
    assert.deepEqual(grants.filter(cap => cap.startsWith('event:request:host.service.')), [], id);
  }
}
