// Each round keeps its session and data through install, replacement and rollback.
// Only external services are fixtures. Dispatch still crosses the model, tool,
// session and plugin boundaries of the running host.
import assert from 'node:assert/strict';
import {realpathSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {randomUUID} from 'node:crypto';
import {createServer} from 'node:http';
import {startMockCubeSandboxServer} from './phase_mocks.mjs';
import {startMockLlm} from './mock_llm.mjs';
import {businessProbe} from './public_upgrade_probes.mjs';
import {processProbe} from './public_upgrade_process.mjs';
import {renderRightbar} from './delivery_client.mjs';
import {approveFixtureTools,findToolResults,findEventsByType} from './scenario_helpers.mjs';

const base = '/api/v1/p/agistack.';

// A deliberate regression must fail the very same business assertion as a
// normal candidate. A generic HTTP failure or a missing probe cannot pass it.
export async function exerciseUpdate(run, negative, subject) {
  if (!negative) return run('updated');
  const expected = {
    workflows: /create workflow updated HTTP 400 .*CREATE_REGRESSION/,
    cua: /decision updated HTTP 404/,
    rightbar: /AUDIT_RENDER_FAILURE/,
  }[subject];
  assert.ok(expected,subject);
  await assert.rejects(() => run('updated'), expected);
}

// A real credential-free evaluation catalog round trip. Only the external
// evaluation control service is substituted. The host supplies the identity.
export async function evaluationService(lifecycle) {
  const token = randomUUID();
  const control = createServer(async (req,res) => {
    if (req.method !== 'POST' || req.url !== '/internal/v1/evals' ||
        req.headers.authorization !== 'Bearer ' + token) {
      res.writeHead(403).end();
      return;
    }
    let raw = '';
    for await (const chunk of req) raw += chunk;
    const payload = JSON.parse(raw);
    if (payload.path === '/credentials/active') {
      res.writeHead(200,{'content-type':'application/json'});
      res.end(JSON.stringify({deepseek:null,openai:null}));
      return;
    }
    if (payload.path !== '/catalog' || payload.method !== 'GET' || !payload.user_id ||
        !payload.project_id || payload.tenant_id === 'untrusted' || raw.includes(token)) {
      res.writeHead(400).end();
      return;
    }
    res.writeHead(200,{'content-type':'application/json'});
    res.end(JSON.stringify({request_id:randomUUID(),user_id:payload.user_id}));
  });
  await new Promise((resolve,reject) => control.once('error',reject).listen(0,'127.0.0.1',resolve));
  lifecycle.after(() => new Promise(resolve => {
    control.close(resolve);
    control.closeAllConnections();
  }));
  return {
    AGISTACK_EVALS_CONTROL_URL:'http://127.0.0.1:' + control.address().port,
    AGISTACK_EVALS_CONTROL_TOKEN:token,
  };
}

export async function fixtureWorkspace(lifecycle) {
  const workspaceFiles=new Map();
  const cube=await startMockCubeSandboxServer({workspaceFiles});
  lifecycle.after(()=>cube.close());
  return {...cube,workspaceFiles};
}

export async function fixtureModel(lifecycle, replicas) {
  const mock = await startMockLlm();
  lifecycle.after(() => mock.close());
  for (const {host,auth} of replicas) {
    assert.ok((await host.configureMockLlm(mock,{auth})).ok);
  }
  return mock;
}

export async function exerciseBusiness(replica, mock, name, workspaceDir) {
  const checks = [];
  const run = await scenario(replica, mock, name, workspaceDir, check => checks.push(check));
  run.restore = async ({host,auth}) => {
    const get = path => host.json('GET',path,{auth});
    const post = (path,json) => host.json('POST',path,{auth,json,timeoutMs:90000});
    for (const check of checks) await check(get,post);
  };
  return run;
}

async function scenario(replica, mock, name, workspaceDir, onRestore) {
  const {host,auth,cube} = replica;
  const profile = auth ? 'cloud' : 'desktop';
  const get = path => host.json('GET',path,{auth});
  const post = (path,json) => host.json('POST',path,{auth,json,timeoutMs:90000});
  const id = 'agistack.' + name;
  if (cube && ['tools-workspace','cloud-sandbox'].includes(name)) {
    const path=base+'cloud-sandbox';
    const status=await get(path+'/status');
    onRestore(async get=>{
      const saved=await get(path+'/status');
      assert.equal(saved.active_provider,'cubesandbox');
      assert.equal(saved.cubesandbox_api_url,cube.url);
    });
    if (status.cubesandbox_api_url!==cube.url) {
      const result=await post(path+'/configure',{active_provider:'cubesandbox',
        cubesandbox_api_url:cube.url,cubesandbox_proxy_node_ip:cube.proxyNodeIp,
        cubesandbox_proxy_port:cube.proxyPort});
      assert.equal(result.ok,true);
    }
  }
  const {session_id:sessionId} = await host.createSession({title:'Delivery ' + name},auth);
  const session = base + 'agent-runtime/sessions/' + sessionId;
  onRestore(async get => { await get(session + '/events'); });
  const ctx = {
    onRestore,
    profile,host,auth,get,post,id,sessionId,workspaceDir,mock,
    delivery:true,editableMemory:true,delegatedManagement:true,durableVolume:!!auth,botTimeoutMs:90000,
  };
  async function invoke(tool,args) {
    const call = randomUUID();
    mock.enqueueTurns([{toolCalls:[{id:call,name:tool,arguments:args}]},{text:'done'}]);
    const [turn] = await Promise.all([
      post(session + '/messages',{message:'Exercise ' + call}),
      tool === 'cua' ? approveFixtureTools(host,sessionId,[[call,tool]],{auth,timeoutMs:60000}) : undefined,
    ]);
    assert.equal(turn.reason,'completed',tool);
    const rows = findToolResults(await get(session + '/events'),call);
    assert.equal(rows.length,1,tool);
    assert.equal(rows[0].is_error,false,tool+' '+rows[0].content[0].text.slice(0,200));
    return rows[0].content[0].text;
  }
  switch (name) {
    case 'evals': {
      if (!auth) return businessProbe(ctx);
      const seen = new Set();
      return async () => {
        const catalog = await host.json('GET',base + 'evals/catalog',{auth,query:{tenant_id:'untrusted'}});
        assert.ok(catalog.user_id);
        assert.ok(catalog.request_id && !seen.has(catalog.request_id));
        seen.add(catalog.request_id);
      };
    }
    case 'agent-runtime':
    case 'llm-router':
      if (name==='llm-router') onRestore(async get=>{
        assert.equal((await get(base+'llm-router/status')).model,'default');
      });
      return async stage => {
        const selected = stage === 'updated' ? 'delivery-model' : 'default';
        if (name === 'llm-router') {
          // Do not supply a model. Check the guest-selected default at the
          // actual provider boundary, including the rollback generation.
          if (stage!=='cold') {
            const bound = await host.configureMockLlm(mock,{auth,model:''});
            assert.equal(bound.model_id, selected);
          }
          assert.equal((await get(base + 'llm-router/status')).model,selected);
        }
        const from = mock.requests.length;
        const reply = name + '-' + stage + '-' + randomUUID();
        mock.enqueueTurn({text:reply});
        const turn = await post(session + '/messages',{message:'echo ' + reply});
        assert.equal(turn.final_text,reply);
        onRestore(async read=>{
          const events=await read(session + '/events');
          for (const [kind,text] of [['user_message','echo '+reply],['assistant_message',reply]]) {
            assert.equal(findEventsByType(events,kind).filter(row=>JSON.stringify(row).includes(text)).length,1,kind);
          }
        });
        assert.equal(turn.reason,'completed');
        if (name === 'llm-router') {
          const call = mock.requests.slice(from).find(r => r.body?.messages);
          assert.equal(call?.body.model,selected);
        } else if (!auth) {
          const {workspace_id,revision,current_root} = await get(base + 'dev-workspace/workspace');
          const workspace_binding = {workspace_id,revision,folders:[
            {source_root:current_root,path:current_root,branch:null,head:null},
          ]};
          const action = stage === 'updated' ? 'test' : 'files';
          mock.enqueueTurn({toolCalls:[{id:randomUUID(),name:'choose_starter',arguments:{action}}]});
          const result = await post(base + 'agent-runtime/starters',{workspace_binding,recommend:true});
          assert.equal(result.recommended,action);
          const choice = mock.requests.slice(from).find(r=>r.body?.tools?.some(t=>t.function.name==='choose_starter'));
          assert.ok(choice);
          assert.equal(JSON.stringify(choice.body.messages).includes('Python project'),stage === 'updated');
        }
      };
    case 'dev-workspace':
      return async stage => {
        const root = await get(base + 'dev-workspace/workspace');
        assert.equal(root.current_root,realpathSync(workspaceDir));
        const path = 'delivered-' + stage + '.txt';
        writeFileSync(join(workspaceDir,path),stage);
        assert.ok((await invoke('read',{path})).includes(stage));
      };
    case 'browser':
      return async () => {
        const tabs = await invoke('mcp__agistack_browser__browser_list_tabs',{backend:'chrome'});
        assert.ok(tabs.includes('Delivery fixture'));
      };
    case 'lsp':
      return async () => {
        const result = await invoke('mcp__agistack_lsp__lsp',{
          operation:'goToDefinition',file_path:'main.c',line:2,character:26,
        });
        const [definition]=JSON.parse(result.split('<system-reminder>')[0].trim());
        assert.equal(fileURLToPath(definition.uri),realpathSync(join(workspaceDir,'main.c')));
        assert.deepEqual(definition.range.start,{line:0,character:4});
      };
    case 'mcp':
      return async () => {
        const caps = await get(base + 'mcp/capabilities');
        assert.equal(caps.transports.includes('stdio'),!auth);
        const servers = await get(base + 'mcp/servers');
        if (auth) {
          const denied = await host.request('POST',base + 'mcp/servers',{
            auth,json:{name:'blocked',transport:'stdio',command:'no-such-command'},
          });
          assert.equal(denied.status,403);
          assert.deepEqual(await get(base + 'mcp/servers'),servers);
        } else {
          assert.ok((await invoke('mcp__agistack_browser__browser_list_tabs',{backend:'chrome'}))
            .includes('Delivery fixture'));
        }
      };
    case 'cloud-sandbox':
    case 'tools-workspace': {
      if (name==='tools-workspace' && !auth) return processProbe(ctx);
      const status = name==='cloud-sandbox' ? await businessProbe(ctx) : async () => {
        const {tools} = await get(base + 'tools-workspace/status');
        assert.ok(tools.includes('read'));
      };
      return async stage => {
        await status(stage);
        if (!cube) return;
        const from=cube.requests.length;
        const result=await post(base+'cloud-sandbox/test');
        assert.equal(result.healthy,true,JSON.stringify(result));
        assert.ok(cube.requests.slice(from).some(r=>r.path==='/sandboxes'));
        const file='delivery-'+randomUUID()+'.txt';
        const content='fixture-'+randomUUID();
        cube.workspaceFiles.set(file,'before-'+content+'\n'+content+'\nafter-'+content);
        const output=await invoke('read',{path:file,offset_line:2,limit_lines:1});
        assert.ok(output.includes('2 | '+content),'requested sandbox line missing');
        assert.ok(!output.includes('before-'+content) && !output.includes('after-'+content),
          'read returned data outside the requested sandbox lines');
        assert.ok(cube.requests.slice(from).some(r=>r.path==='/files'));
        assert.equal(output.includes('[delivery-v2]'),name==='tools-workspace' && stage==='updated');
      };
    }
    case 'cua': {
      const path = base + 'cua/access/';
      const decisions = new Set();
      async function verify(read) {
        const applications = await read(path + 'applications');
        for (const id of decisions) {
          assert.equal(applications.refusals.filter(row=>row.id===id).length,auth ? 0 : 1,id);
        }
      }
      onRestore(verify);
      return async stage => {
        const id = 'com.demo.delivery'+randomUUID().replaceAll('-','');
        const result = await host.request('POST',path+'decision',{auth,json:{id,decision:'always_deny'}});
        assert.equal(result.status,auth ? 403 : 200,'decision '+stage+' HTTP '+result.status);
        decisions.add(id);
        const system = await get(path + 'system');
        if (auth) assert.equal(system.helper_available,false);
        else {
          assert.equal(system.helper_available,true,system.helper_error);
          assert.match(await invoke('cua',{method:'getCapabilities',params:{}}),/AgiStackComputerUseIPC-4/);
        }
        await verify(get);
      };
    }
    case 'rightbar': {
      const checkSlots = await processProbe(ctx);
      return async stage => {
        await checkSlots(stage);
        const {slots} = await get('/api/v1/ui/assembly');
        const row = (await get('/api/v1/plugins')).plugins.find(p=>p.id===id);
        const {module_url:entry} = slots.find(s=>s.plugin_id===id && s.slot==='workspace.rightbar');
        const lease = await post('/api/v1/ui/leases',{plugin_id:id,entry,scope:sessionId});
        try {
          const module = await host.request('GET',lease.entry,{auth});
          assert.equal(module.status,200);
          assert.ok(module.text.length);
          assert.equal(await get(base+'rightbar/layout?width=768'),stage==='updated'?2:3);
          await renderRightbar(replica,row.version);
        } finally {
          await host.json('DELETE','/api/v1/ui/leases/'+lease.lease_id,{auth});
        }
      };
    }
    default:
      return businessProbe(ctx);
  }
}
