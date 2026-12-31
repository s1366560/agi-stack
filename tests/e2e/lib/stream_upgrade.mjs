// Change signed package sources only. Both versions use the same host,
// transport, browser, model endpoint and principal.
import { chat, sessionList } from './plugin_frames.mjs';
import assert from 'node:assert/strict';
import {writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {fixtureSource,stageCuaFixture} from './packaged_fixture.mjs';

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
  if (firstManifest) writeFileSync(join(dir,manifest),firstManifest(read(manifest)));
  const one=pack(1);
  const version=read(manifest).replace(/^(version = "\d+\.\d+\.)(\d+)"/m,
    (_,base,n)=>base+(Number(n)+1)+'"');
  assert.notEqual(version,read(manifest));
  writeFileSync(join(dir,manifest),version);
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
  if (id==='agent-runtime') {
    previous = previous.replace('agent-runtime = "^1.1.0"', 'agent-runtime = "^1.0.0"')
      .replace(/^    "event:request:(?:cua\.permission|opensky\.sharing)\.check",\n/gm, '');
    // The 0.2.6 signer never granted a dedicated continuation route.
    assert.doesNotMatch(previous, /\/operations\/\{id\}\/resume/);
  }
  writeFileSync(join(dir,manifest),previous);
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
