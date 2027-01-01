// Each round keeps its session and data through install, replacement and rollback.
// Only external services are fixtures. Dispatch still crosses the model, tool,
// session and plugin boundaries of the running host.
import assert from 'node:assert/strict';
import {realpathSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {randomUUID} from 'node:crypto';
import {createServer} from 'node:http';
import {startMockLlm} from './mock_llm.mjs';
import {businessProbe} from './public_upgrade_probes.mjs';
import {processProbe} from './public_upgrade_process.mjs';
import {approveFixtureTools,findToolResults} from './scenario_helpers.mjs';

const base = '/api/v1/p/agistack.';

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

export async function fixtureModel(lifecycle, replicas) {
  const mock = await startMockLlm();
  lifecycle.after(() => mock.close());
  for (const {host,auth} of replicas) {
    assert.ok((await host.configureMockLlm(mock,{auth})).ok);
  }
  return mock;
}

export async function exerciseBusiness({host,auth}, mock, name, workspaceDir) {
  const profile = auth ? 'cloud' : 'desktop';
  const get = path => host.json('GET',path,{auth});
  const post = (path,json) => host.json('POST',path,{auth,json,timeoutMs:90000});
  const id = 'agistack.' + name;
  const {session_id:sessionId} = await host.createSession({title:'Delivery ' + name},auth);
  const session = base + 'agent-runtime/sessions/' + sessionId;
  const ctx = {
    profile,host,auth,get,post,id,sessionId,workspaceDir,mock,
    editableMemory:true,delegatedManagement:true,durableVolume:!!auth,botTimeoutMs:90000,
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
    assert.equal(rows[0].is_error,false,tool);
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
      return async stage => {
        const selected = stage === 'updated' ? 'delivery-model' : 'default';
        if (name === 'llm-router') {
          // Do not supply a model. Check the guest-selected default at the
          // actual provider boundary, including the rollback generation.
          const bound = await host.configureMockLlm(mock,{auth,model:''});
          assert.equal(bound.model_id, selected);
          assert.equal((await get(base + 'llm-router/status')).model,selected);
        }
        const from = mock.requests.length;
        const reply = name + '-' + stage + '-' + randomUUID();
        mock.enqueueTurn({text:reply});
        const turn = await post(session + '/messages',{message:'echo ' + reply});
        assert.equal(turn.final_text,reply);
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
        assert.ok(result.includes('main.c'));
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
    case 'tools-workspace':
      if (!auth) return processProbe(ctx);
      return async () => {
        const {tools} = await get(base + 'tools-workspace/status');
        assert.ok(tools.includes('read'));
      };
    case 'cua': {
      const path = base + 'cua/access/';
      const decision = {id:'com.demo.blocked',decision:'always_deny'};
      return async stage => {
        if (stage === 'original') {
          const result = await host.request('POST',path + 'decision',{auth,json:decision});
          assert.equal(result.status, auth ? 403 : 200);
        }
        const system = await get(path + 'system');
        if (auth) assert.equal(system.helper_available,false);
        else {
          assert.equal(system.helper_available,true,system.helper_error);
          assert.match(await invoke('cua',{method:'getCapabilities',params:{}}),/AgiStackComputerUseIPC-4/);
          assert.ok((await get(path + 'applications')).refusals.some(row => row.id === decision.id));
        }
      };
    }
    case 'rightbar':
      return processProbe(ctx);
    default:
      return businessProbe(ctx);
  }
}
