// The model never receives the task file. It must read the current native
// window, choose a structured operation and recover the receipt from the UI.
import assert from 'node:assert/strict';
import { randomInt } from 'node:crypto';

const pointer = ['left', 'right', 'middle', 'double', 'scroll', 'drag', 'toggle'];
const kinds = [...pointer, 'shortcut', 'key', 'text'];
export function generateTasks() {
  const order = [...kinds];
  for (let n = order.length; n > 1; n--) {
    const j = randomInt(n);
    [order[j], order[n - 1]] = [order[n - 1], order[j]];
  }
  return order.map((kind, i) => {
    const x = randomInt(150, 421),
      y = randomInt(490, 681);
    const toX = randomInt(580, 821),
      toY = randomInt(490, 681);
    const key = 'F' + randomInt(5, 9),
      code = '窗-' + randomInt(1000, 10000);
    const pt = '(' + x + ', ' + y + ')';
    const prompts = {
      left: 'Single click with the left mouse button at ' + pt,
      middle: 'Click the middle mouse button once at ' + pt,
      right: 'Right-click once at ' + pt,
      double: 'Double-click at ' + pt,
      toggle:
        'Move to ' +
        pt +
        ', then explicitly press and release the left mouse button. Use down and up events.',
      drag: 'Drag with the left mouse button from ' + pt + ' to (' + toX + ', ' + toY + ')',
      scroll: 'Scroll down one line at ' + pt,
      shortcut: 'Use the keyboard shortcut Shift + ' + key,
      key: 'Send separate key down and key up events for ' + key,
      text: 'Type the following exact text using the virtual keyboard: ' + code,
    };
    return { round: i + 1, kind, x, y, toX, toY, key, code, prompt: 'Task: ' + prompts[kind] };
  });
}

export function methodsFor(action) {
  switch (action) {
    case 'left':
    case 'right':
    case 'middle':
    case 'double':
      return ['click'];
    case 'scroll':
    case 'drag':
      return [action];
    case 'toggle':
      return ['mouseMove', 'toggleMouse', 'toggleMouse'];
    case 'text':
      return ['typeText'];
    case 'key':
      return ['sendKeyEvent', 'sendKeyEvent'];
    case 'shortcut':
      return ['pressKey'];
    default:
      throw Error('Unknown action');
  }
}

// Accept only typed data from the model. No JavaScript, window selector or
// arbitrary string supplied by the model can reach the approval endpoint.
export function buildCall(id, decision) {
  assert.match(id, /^(?:windows\.\d+\.\d+|org\.agistack\.CuaProbe\.[0-9a-f-]+)$/i);
  const { action, x, y, toX, toY, key, code } = decision;
  const fields = ['action'];
  if (pointer.includes(action)) {
    fields.push('x', 'y');
    if (action === 'drag') fields.push('toX', 'toY');
    for (const field of fields.slice(1)) {
      const value = decision[field];
      assert(Number.isInteger(value) && value >= 0 && value <= 999);
    }
  } else if (action === 'text') {
    fields.push('code');
    assert.equal(typeof code, 'string');
    assert.match(code, /^窗-[0-9]{4}$/);
  } else if (action === 'shortcut' || action === 'key') {
    fields.push('key');
    assert.equal(typeof key, 'string');
    assert.match(key, /^F[5-8]$/);
  } else assert.equal(action, 'observe');
  assert.deepEqual(Object.keys(decision).sort(), fields.sort());
  const inspectCall = (method, ...args) =>
    'inspect(await win.' + method + '(' + args.map((v) => JSON.stringify(v)).join(',') + '));';
  const pair = (method, arg) =>
    'try { ' + inspectCall(method, arg, 'down') + ' } finally { ' + inspectCall(method, arg, 'up') + ' }';
  const point = [x, y];
  const relative = { relative: true };
  const op =
    {
      observe: () => '',
      scroll: () => inspectCall('scroll', { x, y, ...relative, deltaLinesY: 1 }),
      drag: () => inspectCall('drag', point, [toX, toY], relative),
      toggle: () => inspectCall('mouseMove', point, relative) + ' ' + pair('toggleMouse', 'left'),
      key: () => pair('sendKeyEvent', key),
      shortcut: () => inspectCall('pressKey', key, ['shift']),
      text: () => inspectCall('typeText', code),
    }[action]?.() ??
    inspectCall('click', point, {
      ...relative,
      mouseButton: action === 'double' ? 'left' : action,
      clickCount: action === 'double' ? 2 : 1,
    });
  const program = [
    'const app = await cua.getApp(' + JSON.stringify(id) + ');',
    'const matches = (await app.getWindows()).filter(w=>w.title==="CUA Background");',
    'if(matches.length!==1) throw Error("Fixture window unavailable");',
    'const win=matches[0]; const caps=await win.getInputCapabilities();',
  ];
  if (op) {
    program.push(
      'if(!caps.screenshot || caps.coordinateSpace!=="screenshot") throw Error("Capture unavailable");',
      'await win.getScreenshot();',
      op,
    );
  }
  // Read back immediately on the same verified window. For asynchronous apps
  // the model may request a fresh observation, but cannot replay the input.
  program.push(
    'const snapshot=await win.getSnapshot();',
    'const fields=snapshot.elements.flatMap(e=>[e.title,e.description,e.value]);',
    'const labels=new Set(fields.filter(v=>typeof v==="string" && v));',
    'return {caps,issued:' + Boolean(op) + ',tree:Array.from(labels).join("\\n")};',
  );
  return { code: program.join('\n') };
}

// Grammar constrains the interface only. All ten operations and the entire
// normalized coordinate range remain possible for every job.
export function modelRequest(tree, phase) {
  assert.ok(['start', 'act', 'verify'].includes(phase));
  assert.ok(typeof tree === 'string' && (tree || phase === 'start'));
  const lit = (s) => JSON.stringify(s);
  const field = (key, value) => lit(',"' + key + '":') + ' ' + value;
  const pt = field('x', 'coord') + ' ' + field('y', 'coord');
  const value = (name) => {
    const params = [];
    if (pointer.includes(name)) params.push(pt);
    if (name === 'drag') params.push(field('toX', 'coord'), field('toY', 'coord'));
    if (name === 'key' || name === 'shortcut') params.push(field('key', lit('"F') + ' [5-8] ' + lit('"')));
    if (name === 'text') params.push(field('code', lit('"窗-') + ' digit digit digit digit ' + lit('"')));
    if (name === 'report')
      params.push(field('receipt', lit('"OK-') + ' ' + Array(8).fill('hex').join(' ') + ' ' + lit('"')));
    return [lit('{"action":"' + name + '"'), ...params, lit('}')].join(' ');
  };
  const visible = /\bOK-[a-f0-9]{8}\b/.test(tree);
  const allowed = phase === 'act' ? kinds : phase === 'verify' && visible ? ['report'] : ['observe'];
  const grammar = [
    'root ::= ' + [...allowed, 'stop'].map(value).join(' | '),
    'coord ::= [1-9] digit digit | [1-9] digit | digit',
    'digit ::= [0-9]',
    'hex ::= [a-f0-9]',
  ].join('\n');
  const instruction = {
    start: 'Observe the single authorized window to read the task.',
    act: [
      'Choose exactly one action from these examples. Copy all numbers and text from the new task, never from the examples.',
      'Single left click at (90, 200) => {"action":"left","x":90,"y":200}',
      'Click the middle button at (52, 314) => {"action":"middle","x":52,"y":314}',
      'Right-click at (100, 371) => {"action":"right","x":100,"y":371}',
      'Double-click at (15, 280) => {"action":"double","x":15,"y":280}',
      'Scroll down at (32, 34) => {"action":"scroll","x":32,"y":34}',
      'Drag from (12, 22) to (45, 74) => {"action":"drag","x":12,"y":22,"toX":45,"toY":74}',
      'Move to (351, 70), press and release mouse button => {"action":"toggle","x":351,"y":70}',
      'Keyboard shortcut Shift + F6 => {"action":"shortcut","key":"F6"}',
      'Send key down and key up events for F7 => {"action":"key","key":"F7"}',
      'Type exact text 窗-0123 => {"action":"text","code":"窗-0123"}',
      'New task in the native window:',
    ].join('\n'),
    verify: visible
      ? 'Copy the exact result code from the window below as {"action":"report","receipt":"OK-xxxxxxxx"}. Preserve every character.'
      : 'Observe the authorized window to read the result after input.',
  }[phase];
  return {
    model: 'cua-local',
    stream: false,
    temperature: 0,
    max_tokens: 110,
    grammar,
    messages: [
      {
        role: 'system',
        content:
          'You operate a disposable GUI using a single structured virtual input command per request. Emit JSON. Never act outside this window. Coordinates are x,y in 0..999. Stop if unsafe.',
      },
      { role: 'user', content: instruction + '\n' + tree },
    ],
  };
}

export function judge(before, after, { kind, actual, reply, held }) {
  for (const key of ['pid', 'round', 'foreground', 'pointerX', 'pointerY']) {
    assert(Number.isFinite(before[key]) && before[key] === after[key], 'changed or missing ' + key);
  }
  assert.notEqual(before.foreground, 0);
  assert.equal(before.interference, false);
  assert.equal(after.interference, false);
  assert.equal(after.actions, 1);
  assert.equal(after.success, true);
  assert.match(after.receipt, /^OK-[a-f0-9]{8}$/);
  assert.equal(reply, after.receipt);
  assert.equal(held, 0);
  assert.deepEqual(actual, methodsFor(kind));
}
