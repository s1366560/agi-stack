// Exercise the active guest at each stage using a separate disposable session.
// Data created by the new release must still be visible after rollback.
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { waitUntil } from './env.mjs';
import { approveFixtureTools, findEventsByType, findToolResults, getEventData } from './scenario_helpers.mjs';

const api = '/api/v1/p/agistack.';
const bot = api + 'bot';
const acpTarget = 'acp:probe';

// One local ACP peer without workspace or network grants. Cloud must
// filter out a Desktop operator's local endpoint on both releases.
const peer = `
  const respond = (id, result) => console.log(JSON.stringify({ jsonrpc:'2.0', id, result }));
  require('node:readline').createInterface({ input:process.stdin }).on('line', line => {
    const { id, method, params } = JSON.parse(line);
    if (method === 'initialize') respond(id, { protocolVersion:1, agentCapabilities:{} });
    if (method === 'session/new') respond(id, { sessionId:'probe-' + process.pid });
    if (method === 'session/prompt') respond(id, {
      stopReason:'end_turn', text:'Peer received ' + params.prompt[0].text,
    });
  });
`;

export function publicProbeEnv(workspaceDir) {
  return {
    AGISTACK_EMBED_URL: undefined,
    AGISTACK_EMBED_API_KEY: undefined,
    OLLAMA_EMBED_MODEL: undefined,
    AGISTACK_BOT_ACP_ENDPOINTS: JSON.stringify([{
      name: 'probe', transport: 'local_stdio', tenant_id: 'default', user_id: 'local-owner',
      command: process.execPath, cwd: workspaceDir, args: ['-e', peer],
    }]),
  };
}

function botProbe({ id, profile, get, post, mock, onRestore, delivery, botTimeoutMs = 20000 }) {
  const target = id === 'agistack.bot-acp' ? acpTarget : id === 'agistack.bot-agent-bridge' ? 'agent:default' : null;
  const completed = new Map();
  onRestore?.(async get => {
    if (!completed.size) return;
    const {tasks}=await get(bot+'/snapshot');
    for (const [key,text] of completed) assert.ok(tasks.find(t=>t.task_id===key)?.result.includes(text),key);
  });
  return async stage => {
    const caps = await get(bot + '/capabilities');
    if (target === acpTarget && profile === 'cloud') {
      // A missing bridge leaves endpoints null. An authorized call into
      // the bridge returns an empty set for this unprovisioned Cloud user.
      assert.deepEqual(caps.endpoints, []);
      assert.ok(!caps.targets.includes(acpTarget));
      return;
    }
    if (target) assert.ok(caps.targets.includes(target), target);
    const tag = stage + '-' + randomUUID().slice(0, 8);
    const saved = await post(bot + '/bots', { name:'Probe ' + tag, targets:target ? [target] : [] });
    const message = { message_id:tag, conversation_id:'bot:' + saved.id, text:'Check ' + tag };
    const decide = args => ({ toolCalls:[{ id:randomUUID(), name:'bot_decide', arguments:args }] });
    const answer = 'Confirmed ' + tag;
    const objective = 'objective-' + tag;
    let assigned = false;
    const privateRequests = [];
    const decisions = [];
    mock.setDefaultTurn(({ body }) => {
      const tool = body.tools?.find(t => t.function?.name === 'bot_decide');
      if (!tool) {
        privateRequests.push(JSON.stringify(body.messages));
        return { text:'Agent received ' + objective };
      }
      decisions.push(JSON.stringify(body.messages));
      const actions = tool.function.parameters.properties.action.enum;
      if (target && !assigned && actions.includes('delegate')) {
        assigned = true;
        return decide({ action:'delegate', text:'Check', assignments:[{ target, objective }] });
      }
      if (target && actions.includes('wait')) return decide({ action:'wait', text:'' });
      return decide({ action:'answer', text:answer, verified:true, verification:'Read result' });
    });
    try {
      const receipt = await post(bot + '/messages', message);
      assert.equal(receipt.message_id, tag);
      const tasks = await waitUntil(async () => {
        const { tasks } = await get(bot + '/snapshot');
        const root = tasks.find(t => t.task_id === receipt.task_id);
        return ['completed', 'failed', 'unknown', 'cancelled'].includes(root?.state) && tasks;
      }, { timeoutMs:botTimeoutMs, label:id + ' ' + stage + ' response' });
      assert.equal(privateRequests.length, target === 'agent:default' ? 1 : 0);
      if (delivery && !target) {
        assert.ok(decisions.length);
        assert.equal(decisions[0].includes('[delivery-v2]'), stage==='updated');
      }
      if (delivery && target==='agent:default') {
        assert.equal(privateRequests[0].includes('[delivery-v2]'),stage==='updated');
      }
      if (privateRequests.length) {
        assert.ok(privateRequests[0].includes(objective));
        for (const prior of completed.values()) assert.ok(!privateRequests[0].includes(prior));
      }
      completed.set(receipt.task_id, answer);
      if (target) {
        const children = tasks.filter(t => t.root_task_id === receipt.task_id && t.target === target);
        assert.equal(children.length, 1);
        assert.ok(children[0].last_heartbeat_ms > 0, 'bridge push persisted');
        if (delivery && target===acpTarget) {
          assert.equal(children[0].result.includes('[delivery-v2]'),stage==='updated');
        }
        completed.set(children[0].task_id, objective);
      }
      for (const [key, text] of completed) {
        const task = tasks.find(t => t.task_id === key);
        assert.equal(task?.state, 'completed');
        assert.ok(task.result.includes(text));
      }
      assert.deepEqual(await post(bot + '/messages', message), receipt);
    } finally {
      mock.setDefaultTurn({ text:'mock-default-response' });
    }
  };
}

export async function businessProbe(options) {
  const { id, host, auth, workspaceDir, sessionId, get, post, mock } = options;
  const plugin = '/api/v1/p/' + id;
  const session = api + 'agent-runtime/sessions/' + sessionId;
  const records = new Map();
  const invoke = async (name, args = {}, route = session) => {
    const call = randomUUID();
    mock.enqueueTurns([
      { toolCalls:[{ id:call, name, arguments:args }] },
      { text:'Completed ' + call },
    ]);
    const [turn] = await Promise.all([
      post(route + '/messages', { message:'Invoke ' + name + ' ' + call }),
      name === 'run_code' ? approveFixtureTools(host, sessionId, [[call, name]], { auth }) : undefined,
    ]);
    assert.equal(turn.reason, 'completed', name);
    const results = findToolResults(await get(route + '/events'), call);
    assert.equal(results.length, 1, name);
    assert.equal(results[0].is_error, false, name);
    return results[0].content[0].text;
  };
  switch (id) {
    case 'agistack.evals':
      // No evaluation service or provider credentials in the upgrade matrix.
      return async () => {
        const reply = await host.request('GET', plugin + '/catalog', { auth });
        assert.equal(reply.status, options.profile === 'cloud' ? 503 : 403);
        assert.equal(reply.json.error, options.profile === 'cloud' ? 'evals_unavailable' : 'forbidden');
      };
    case 'agistack.cloud-edge': {
      let desktop;
      async function checkDevices(read) {
        const { devices } = await read(plugin + '/devices');
        for (const [key, name] of records) {
          const matches = devices.filter(d => d.device_id === key);
          assert.equal(matches.length, 1, 'device ' + key);
          assert.equal(matches[0].kind, 'web');
          assert.equal(matches[0].device_name, name, 'device name ' + key);
        }
      }
      options.onRestore?.(async read => {
        if (options.profile === 'cloud') return checkDevices(read);
        const status = await read(plugin + '/cloud/status');
        assert.equal(status.device_id, desktop);
        assert.equal(status.tunnel_state, 'disconnected');
      });
      return async stage => {
        const status = await get(plugin + '/cloud/status');
        assert.equal(status.runtime_profile, options.profile);
        assert.equal(status.connected, false);
        if (options.profile === 'desktop') {
          assert.equal(status.tunnel_state, 'disconnected');
          assert.match(status.device_id, /^dev-[0-9a-f]{12}$/);
          desktop ??= status.device_id;
          assert.equal(status.device_id, desktop, 'Desktop device identity changed during ' + stage);
          return;
        }
        assert.equal(status.tunnel_state, 'server_mode');
        // Replicas sharing a user must not overwrite each other's heartbeat.
        const device_id = 'web-' + stage + '-' + randomUUID();
        const device_name = 'Probe ' + stage;
        const presence = await post(plugin + '/devices/presence', { device_id, device_name, kind:'web' });
        assert.equal(presence.device_id, device_id);
        assert.equal(presence.device_name, device_name);
        records.set(device_id, device_name);
        await checkDevices(get);
      };
    }
    case 'agistack.cloud-sandbox':
      return async () => {
        const status = await get(plugin + '/status');
        assert.equal(status.active_provider, 'cubesandbox');
        const durable = options.durableVolume === true;
        assert.equal(status.fallback_provider, durable ? null : 'docker');
        assert.equal(status.fallback_enabled, !durable);
        const { providers } = await get(plugin + '/providers');
        assert.deepEqual(providers.filter(p => p.active).map(p => p.provider_id), [status.active_provider]);
        if (!durable) assert.ok(providers.some(p => p.provider_id === status.fallback_provider));
      };
    case 'agistack.bot':
    case 'agistack.bot-agent-bridge':
    case 'agistack.bot-acp':
      return botProbe(options);
    case 'agistack.deliverables':
      options.onRestore?.(async get => {
        const rows = await get(plugin + '/sessions/' + sessionId + '/deliverables');
        for (const [title,content] of records) assert.ok(rows.some(r => r.title===title && r.content===content));
      });
      return async stage => {
        const title = 'Report ' + stage;
        await invoke('present_deliverable', { kind:'report', title, content:'Text ' + stage });
        const rows = await get(plugin + '/sessions/' + sessionId + '/deliverables');
        records.set(title, 'Text ' + stage);
        assert.equal(rows.length, records.size);
        for (const row of rows) assert.equal(row.content, records.get(row.title));
      };
    case 'agistack.memory-graph':
      options.onRestore?.(async get => {
        const rows = await get(plugin + '/memories');
        for (const [key,item] of records) {
          const row=rows.find(r=>r.id===key);
          assert.equal(row?.title,item.title);
          assert.equal(row.content,item.content);
        }
      });
      return async stage => {
        const memory = { title:'Memory ' + stage, content:'Note ' + stage };
        const saved = await post(plugin + '/memories', memory);
        assert.ok(saved.id && !records.has(saved.id));
        if (options.delivery) assert.equal(saved.title,(stage==='updated'?'[delivery-v2] ':'')+memory.title);
        // The prior signed guest only declares DELETE on this path. Rollback
        // must remove the edit route while retaining previously edited rows.
        const edit = { ...memory, content:'Edited ' + stage };
        const response = await host.request('PUT', plugin + '/memories/' + encodeURIComponent(saved.id), {
          auth, json:edit,
        });
        const editable = options.editableMemory || stage === 'updated';
        assert.equal(response.status, editable ? 200 : 404);
        const expected = editable ? edit : memory;
        if (options.delivery && stage==='updated' && editable) expected.title='[delivery-v2] '+memory.title;
        records.set(saved.id,expected);
        const rows = await get(plugin + '/memories');
        for (const [key, item] of records) {
          const row = rows.find(r => r.id === key);
          assert.equal(row?.title, item.title);
          assert.equal(row.content, item.content);
        }
      };
    case 'agistack.observability':
      return async stage => {
        const before = await get(plugin + '/summary');
        mock.enqueueTurn({ text:stage });
        await post(session + '/messages', { message:'Observe ' + stage });
        const panel = await get(plugin + '/summary?include_audit=true');
        assert.ok(!panel.failed_stage);
        assert.ok(panel.summary.total_turns > before.total_turns);
        assert.ok(Array.isArray(panel.audit));
      };
    case 'agistack.orchestration':
      options.onRestore?.(async get => {
        const rows = await get(plugin + '/schedules?scope=' + encodeURIComponent(sessionId));
        for (const [key,title] of records) assert.equal(rows.find(r=>r.id===key)?.title,title);
      });
      return async stage => {
        const path = plugin + '/schedules';
        const saved = await post(path, {
          scope_id:sessionId, kind:'after', after_seconds:86400, title:stage, prompt:'Run ' + stage,
        });
        assert.ok(saved.id && !records.has(saved.id));
        records.set(saved.id, stage);
        const rows = await get(path + '?scope=' + encodeURIComponent(sessionId));
        for (const [key, title] of records) assert.equal(rows.find(r => r.id === key)?.title, title);
        if (options.delivery) {
          const {session_id:sid}=await host.createSession({title:'Schedule '+stage},auth);
          const job=await waitUntil(async()=>{
            const reply=await host.request('POST',path,{auth,json:{
              scope_id:sid,kind:'after',after_seconds:1,title:stage,prompt:'send '+sid,
            }});
            if (reply.status===409 && reply.json?.error==='runtime error: schedule writer changed') return false;
            assert.equal(reply.status,200);
            return reply.json;
          },{label:'schedule writer',timeoutMs:20000});
          const events=async get=>get(api+'agent-runtime/sessions/'+sid+'/events');
          const check=async get=>{
            const all=await events(get);
            const ends=findEventsByType(all,'turn_end');
            assert.equal(ends.length,1);
            assert.equal(getEventData(ends[0]).reason,'completed');
            const answers=findEventsByType(all,'assistant_message');
            assert.equal(answers.length,1);
            assert.ok(JSON.stringify(answers[0]).includes('mock-default-response'));
            // Installed skills contribute injected context in a user_message
            // event. Only the scheduled input itself has the user origin.
            const messages=findEventsByType(all,'user_message')
              .filter(row=>getEventData(row).source?.kind!=='injected');
            assert.equal(messages.length,1);
            const trigger=stage==='updated'?'Delivery':'Scheduled';
            const data=getEventData(messages[0]);
            assert.equal(data.source.kind,'user');
            assert.equal(data.content[0].text,
              '['+trigger+' Trigger: '+stage+']\n[Occurrence '+job.id+'@'+job.next_fire_at_ms+']\nsend '+sid);
          };
          await waitUntil(async()=>findEventsByType(await events(get),'turn_end').length,
            {label:'completed scheduled message '+sid,timeoutMs:90000});
          await check(get);
          options.onRestore(check);
        }
      };
    case 'agistack.plan-todo': {
      options.onRestore?.(async get => {
        for (const [sid, expected] of records) {
          const saved = await get(plugin + '/sessions/' + sid + '/plan');
          assert.equal(saved.session_id, sid);
          assert.equal(saved.version, expected.version);
          assert.equal(saved.title, expected.title);
          assert.equal(saved.content_markdown, expected.content_markdown);
          assert.equal(saved.status, expected.status);
          assert.equal(saved.receipt?.operation_id, expected.receipt?.operation_id);
          assert.equal(saved.receipt?.approve, expected.receipt?.approve);
        }
      });
      // Plans pin their creating artifact. A new release needs its own
      // session, even while the previous approval is still live.
      return async stage => {
        for (const [sid, { title }] of records) {
          const path = plugin + '/sessions/' + sid + '/plan';
          const plan = await get(path);
          assert.equal(plan.status, 'pending_approval');
          assert.equal(plan.title, title);
          if (stage === 'rollback' && sid !== sessionId) {
            const command = { version:plan.version, approve:true };
            mock.enqueueTurn({ text:'Continued after approval' });
            const approve = () => post(path + '/approve', command);
            const { receipt } = await approve();
            assert.ok(receipt.approve && receipt.operation_id);
            assert.equal((await approve()).receipt.operation_id, receipt.operation_id);
            const saved = await get(path);
            assert.equal(saved.status, 'approved');
            assert.equal(saved.receipt.operation_id, receipt.operation_id);
            assert.equal(saved.receipt.approve, true);
            records.set(sid, saved);
            // Approval commits the outbox before the agent persists its turn.
            // Do not let the next tool call consume this continuation's reply.
            const rows = await waitUntil(async () => {
              const events = await get(api + 'agent-runtime/sessions/' + sid + '/events');
              return findEventsByType(events, 'assistant_message').some(row =>
                JSON.stringify(row).includes('Continued after approval')) && events;
            }, {timeoutMs:90000,intervalMs:300,label:'approved plan resume ' + receipt.operation_id});
            const resumed = findEventsByType(rows, 'user_message')
              .filter(row => JSON.stringify(row).includes('op-' + receipt.operation_id));
            assert.equal(resumed.length, 1);
          }
        }
        const sid = stage === 'original' ? sessionId : sessionId + '-' + stage;
        const title = 'Plan ' + stage;
        if (sid !== sessionId) await host.createSession({ session_id:sid, title }, auth);
        const path = plugin + '/sessions/' + sid;
        await host.json('PUT', path + '/mode', { auth, json:{ mode:'plan' } });
        await invoke('submit_plan', { title, content_markdown:'- [ ] Check ' + stage },
          api + 'agent-runtime/sessions/' + sid);
        const plan = await get(path + '/plan');
        assert.equal(plan.status, 'pending_approval');
        assert.equal(plan.title, title);
        assert.equal(plan.version, 1);
        assert.equal(plan.content_markdown, '- [ ] Check ' + stage);
        records.set(sid, plan);
        return sid;
      };
    }
    case 'agistack.plugin-tools':
      return async stage => {
        if (options.profile === 'cloud') {
          // In Cloud the tool caller is a session identity. Verify the
          // guest's catalog interceptor, without requesting admin access.
          const from = mock.requests.length;
          const reply = 'Catalog check ' + stage;
          mock.enqueueTurn({ text:reply });
          const turn = await post(session + '/messages', { message:reply });
          assert.equal(turn.reason, 'completed');
          assert.equal(turn.final_text, reply);
          const request = mock.requests.slice(from).find(row => row.body?.messages);
          const names = request.body.tools.map(tool => tool.function.name);
          // Older market guests expose admin tools. A guest with explicit
          // management delegation must hide them from Cloud session callers.
          if (options.delegatedManagement) assert.ok(names.includes('read'));
          for (const name of ['plugin_market', 'plugin_manager', 'runtime_inspect', 'session_plugin', 'plugin_recommend']) {
            assert.equal(names.filter(n => n === name).length, options.delegatedManagement ? 0 : 1, name);
          }
          return;
        }
        const result = JSON.parse(await invoke('runtime_inspect', { scope:'runtime' }));
        assert.equal(result.scope, 'runtime');
        assert.equal(result.profile, options.profile);
        assert.ok(result.active_plugins.includes(id));
      };
    case 'agistack.ptc-wasm':
      return async stage => {
        const source = 'return "result-' + stage + '-" + (6 * 7);';
        const text = await invoke('run_code', { source });
        assert.ok(text.includes('result-' + stage + '-42'));
        if (options.delivery) assert.equal(text.includes('[delivery-v2]'),stage==='updated');
      };
    case 'agistack.skills-rules': {
      const dir = join(workspaceDir, '.agents/skills/public-upgrade');
      mkdirSync(dir, { recursive:true });
      return async stage => {
        const description = 'Probe ' + stage;
        writeFileSync(join(dir, 'SKILL.md'), '---\nname: public-upgrade\ndescription: ' + description + '\n---\nTest');
        const counts = await post(plugin + '/reload', {});
        const rows = await get(plugin + '/skills');
        assert.equal(counts.skills_count, rows.length);
        assert.equal(rows.find(item => item.name === 'public-upgrade')?.description, description);
      };
    }
    case 'agistack.subagent-team': {
      function checkBoard(tasks) {
        assert.equal(tasks.length, records.size);
        for (const [id, subject] of records) {
          const task = tasks.find(item => item.id === id);
          assert.equal(task?.subject, subject, 'team task ' + id);
          assert.equal(task.revision, 1);
          assert.equal(task.status, 'pending');
        }
      }
      options.onRestore?.(async get => {
        const snapshot = await get(session);
        assert.equal(snapshot.session_id, sessionId);
        checkBoard(snapshot.team_tasks);
      });
      return async stage => {
        const subject = 'Review ' + stage;
        const task = JSON.parse(await invoke('team_task_create', { id:stage, subject }));
        assert.equal(task.revision, 1);
        assert.ok(task.id && !records.has(task.id));
        records.set(task.id, subject);
        checkBoard(JSON.parse(await invoke('team_task_list')).tasks);
      };
    }
    case 'agistack.workflows': {
      const path = plugin + '/workflows';
      const runs = new Map();
      const request = { session_id:sessionId };
      function checkRun(run, key, expected) {
        assert.equal(run.workflow_id, key);
        assert.equal(run.session_id, sessionId);
        assert.equal(run.status, 'completed');
        assert.deepEqual(run.steps.map(step => step.output), [expected]);
      }
      options.onRestore?.(async (get, post) => {
        const items = await get(path);
        for (const [key, { definition }] of records) {
          assert.deepEqual(items.find(row => row.id === key), definition, key);
        }
        const saved = await get(plugin + '/runs?session_id=' + encodeURIComponent(sessionId));
        for (const [runId, key] of runs) {
          const matches = saved.filter(item => item.run_id === runId);
          assert.equal(matches.length, 1, 'persisted run ' + runId);
          checkRun(matches[0], key, records.get(key).expected);
        }
        // Execute every stored definition in its original session, using the
        // cold reader's routes and the same input as the original request.
        for (const [key, { expected }] of records) {
          const replay = await post(path + '/' + key + '/run', request);
          assert.ok(replay.run_id && !runs.has(replay.run_id));
          checkRun(replay, key, expected);
        }
      });
      return async stage => {
        const workflow = 'upgrade-' + randomUUID().slice(0, 8);
        const value = 42 + records.size;
        const created = await host.request('POST', path, {auth,json:{
          id:workflow, name:'Compute ' + stage, steps:[{ kind:'ptc_script', id:'product', source:'return 6 * 7 + ' + records.size + ';' }],
        }});
        assert.equal(created.status,200,'create workflow ' + stage + ' HTTP ' + created.status + ' ' + created.text.slice(0,140));
        records.set(workflow,{expected:String(value),definition:created.json});
        for (const [key,{expected}] of records) {
          const run = await post(path + '/' + key + '/run', request);
          checkRun(run, key, expected);
          assert.ok(run.run_id && !runs.has(run.run_id));
          runs.set(run.run_id,key);
        }
      };
    }
    case 'agistack.opensky': {
      const path = plugin + '/workflows';
      return async stage => {
        const status = await get(plugin + '/status');
        assert.equal(status.mounted, true);
        const created = await post(path, {
          name: 'Probe ' + stage,
          description: 'Public upgrade probe ' + stage,
          lines: ['wait 10'],
        });
        records.set(created.id, created.name);
        const listed = await get(path);
        for (const [wfId, name] of records) {
          assert.equal(listed.find(item => item.id === wfId)?.name, name);
        }
      };
    }
    default:
      throw new Error('Unsupported public probe ' + id);
  }
}
