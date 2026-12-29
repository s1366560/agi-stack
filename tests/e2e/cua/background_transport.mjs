// Local chat-completions adapter. Each command and final receipt must come
// from fresh inference over the actual Desktop tool response. The native
// target's task and verification files are never passed to this module.
import assert from 'node:assert/strict';
import { randomBytes, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { createServer } from 'node:http';
import { buildCall, modelRequest } from './background_actions.mjs';
import { editorCall, editorRequest } from './real_editor.mjs';

const model = 'cua-local';
export function observation(message) {
  assert.equal(message.role, 'tool');
  const text =
    typeof message.content === 'string'
      ? message.content
      : message.content.find((part) => part.type === 'text')?.text;
  if (!text?.trimStart().startsWith('{')) {
    const code =
      text?.match(/cua_request_failed\(([a-z_]{2,48})\)/)?.[1] ??
      text
        ?.match(/\b(?:[A-Z]+_){1,5}[A-Z]{2,24}\b/g)
        ?.slice(0, 3)
        .join(' / ');
    throw Error('Desktop tool did not return a structured result: ' + (code ?? 'unknown'));
  }
  const result = JSON.parse(text);
  assert.equal(result.held_inputs?.length, 0);
  assert.equal(result.output_truncated, false);
  const state = result.output?.result;
  const caps = state?.caps;
  assert.ok(caps?.screenshot && caps.coordinateSpace === 'screenshot', 'window capture unavailable');
  assert.equal(typeof state.tree, 'string');
  assert.ok(state.tree.length > 0 && state.tree.length < 6200, 'missing or excessive UI tree');
  return state;
}

export async function infer(url, tree, phase, request = modelRequest(tree, phase)) {
  const start = Date.now();
  const result = await fetch(url, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(request),
    signal: AbortSignal.timeout(180000),
    redirect: 'error',
  });
  assert.ok(result.ok, 'local inference HTTP ' + result.status);
  const body = await result.json();
  assert.ok(body.usage?.completion_tokens > 0, 'missing generated tokens');
  const decision = JSON.parse(body.choices[0].message.content);
  return { decision, tokens: body.usage.completion_tokens, durationMs: Date.now() - start };
}

export async function startTransport(t, endpoint, id, editorTitle) {
  const token = randomBytes(32).toString('hex');
  let active = false,
    round,
    problem;
  const server = createServer(async (req, res) => {
    if (
      req.method !== 'POST' ||
      req.url !== '/v1/chat/completions' ||
      active ||
      req.headers.authorization !== 'Bearer ' + token ||
      !round ||
      problem
    ) {
      res.writeHead(403).end();
      return;
    }
    active = true;
    let heartbeat;
    try {
      let raw = '';
      req.setEncoding('utf8');
      for await (const part of req) {
        raw += part;
        if (raw.length > 2_000_000) throw Error('excessive request size');
      }
      const { model: name, stream, messages, tools } = JSON.parse(raw);
      assert.ok(name === model && stream && tools?.some((tool) => tool.function?.name === 'cua_run_code'));
      const first = messages.findLastIndex(
        (m) => m.role === 'user' && JSON.stringify(m.content).includes(round.marker),
      );
      assert.ok(first >= 0, 'round marker missing from current conversation');
      assert.ok(!round.finished && round.steps.length < 6, 'too many inference requests');
      const frame = {
        id: 'chatcmpl-' + randomUUID(),
        model,
        object: 'chat.completion.chunk',
        created: Math.floor(Date.now() / 1000),
      };
      res.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache' });
      const send = (delta, finish_reason = null) =>
        res.write(
          'data: ' + JSON.stringify({ ...frame, choices: [{ index: 0, delta, finish_reason }] }) + '\n\n',
        );
      send({ role: 'assistant' });
      heartbeat = setInterval(() => res.write(': active\n\n'), 3000);
      let phase = round.wrote ? 'verify' : round.steps.length ? 'act' : 'start';
      if (editorTitle)
        assert.ok(
          JSON.stringify(messages[first].content).includes(round.prompt),
          'editor request missing from chat',
        );
      let tree = '';
      if (phase !== 'start') {
        const msg = messages.slice(first + 1).findLast((m) => m.role === 'tool');
        assert.equal(msg?.tool_call_id, round.callId, 'the current CUA result is required');
        const state = observation(msg);
        tree = state.tree;
        if (editorTitle && state.issued) {
          assert(phase === 'verify' && round.steps.at(-1).phase === 'act');
          phase = 'readback';
        }
        if (phase === 'act') {
          if (!editorTitle) assert.ok(state.tree?.includes('Task:'), 'task not visible in accessible window');
          round.caps = state.caps;
        }
      }
      const request = editorTitle ? editorRequest(tree, phase, round.prompt) : modelRequest(tree, phase);
      const step = { phase, ...(await infer(endpoint, tree, phase, request)) };
      const { decision, tokens } = step;
      round.steps.push(step);
      t.diagnostic(
        'Model ' +
          phase +
          ' ' +
          JSON.stringify(decision) +
          ' output tokens ' +
          tokens +
          ' in ' +
          step.durationMs +
          ' ms',
      );
      if (decision.action === 'stop') throw Error('The model stopped');
      if (decision.action === 'report') {
        assert.equal(phase, 'verify');
        if (editorTitle) assert.equal(decision.receipt, tree, 'model did not transcribe the editor');
        else assert.match(decision.receipt, /^OK-[a-f0-9]{8}$/);
        round.finished = true;
        send({ content: decision.receipt });
        send({}, 'stop');
      } else {
        assert.equal(decision.action === 'observe', phase !== 'act', 'unexpected command for phase');
        if (phase === 'act') {
          assert(!round.wrote);
          round.wrote = true;
        }
        const args = editorTitle
          ? editorCall(id, editorTitle, decision, tree, round.words)
          : buildCall(id, decision);
        const callId = 'call_' + randomUUID().replaceAll('-', '').slice(0, 24);
        round.calls.set(callId, args);
        round.callId = callId;
        send({
          tool_calls: [
            {
              index: 0,
              id: callId,
              type: 'function',
              function: { name: 'cua_run_code', arguments: JSON.stringify(args) },
            },
          ],
        });
        send({}, 'tool_calls');
      }
      res.end('data: [DONE]\n\n');
    } catch (error) {
      problem = error;
      if (!res.headersSent) res.writeHead(400);
      res.end();
    } finally {
      clearInterval(heartbeat);
      active = false;
    }
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => {
    server.close();
    server.closeAllConnections();
  });
  return {
    config: {
      provider_id: 'openai_compatible',
      model,
      api_key: token,
      activate: true,
      base_url: 'http://127.0.0.1:' + server.address().port + '/v1',
    },
    start(prompt, words) {
      assert.ok(!round || round.finished);
      round = {
        marker: 'CUA-' + randomUUID().slice(0, 12),
        prompt,
        words,
        steps: [],
        calls: new Map(),
        finished: false,
        wrote: false,
      };
      return round;
    },
    check() {
      if (problem) throw problem;
    },
  };
}
