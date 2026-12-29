// The editor owns a short disposable document. The native observer supplies
// geometry for grounding a model-selected word, never the action or reply.
import assert from 'node:assert/strict';
import { randomInt } from 'node:crypto';

const methods = {
  type: ['typeText'],
  backspace: ['pressKey'],
  left: ['pressKey'],
  hold: ['sendKeyEvent', 'sendKeyEvent'],
  insert: ['pressKey', 'typeText'],
  correct: ['pressKey', 'typeText'],
  select: ['click'],
  replace: ['click', 'typeText'],
};
const usesWord = (kind) => methods[kind].includes('click');
const types = (kind) => methods[kind].includes('typeText');
const line = /^[A-Za-z0-9]{1,12}( [A-Za-z0-9]{1,12}){3}$/;

export function appendPrompt(code) {
  return 'The caret is at the end. Type these digits at the current caret: ' + code;
}

export function editorTasks() {
  const cases = [
    ['type', 'Blue Bay Order'],
    ['select', 'Desk Open File', 1],
    ['left', 'North Rail Gate'],
    ['replace', 'Team Lake Plan', 3],
    ['backspace', 'Lime Book Page'],
    ['select', 'River Moon Card', 0],
    ['hold', 'Red Pine Room'],
    ['insert', 'West Hill Seat'],
    ['select', 'Vale Rose Item', 3],
    ['correct', 'East Park Zone'],
  ];
  return cases.map(([kind, label, index], i) => {
    const digits = String(randomInt(1000, 10000)),
      seed = label + ' ' + digits;
    const word = seed.split(' ')[index];
    const code = String(randomInt(10, 100));
    const prompt = {
      type: appendPrompt(code),
      backspace: 'Delete the final character with Backspace.',
      left: 'Move the caret left once with the left arrow.',
      hold: 'Send separate key down and key up events for the left arrow.',
      insert: 'Insert these digits before the final character: ' + code,
      correct: 'Correct the final character by deleting it and typing: ' + code,
      select: 'Double-click to select the ' + ['first', 'second', 'third', 'fourth'][index] + ' word.',
      replace: 'Replace the fourth word by double-clicking it and typing: ' + code,
    }[kind];
    return { round: i + 1, kind, seed, prompt, ...(word && { word }), ...(types(kind) && { code }) };
  });
}

export function editorRequest(tree, phase, prompt) {
  const act = phase === 'act',
    report = phase === 'verify';
  assert(['start', 'act', 'readback', 'verify'].includes(phase));
  if (act || report) assert(tree.length <= 48 && line.test(tree), 'invalid editor observation');
  const lit = JSON.stringify;
  const action = (kind) => {
    const tokens = [lit('{"action":"' + kind + '"')];
    if (Object.hasOwn(methods, kind)) {
      if (usesWord(kind)) tokens.push(lit(',"word":"'), '[A-Za-z0-9]{1,12}', lit('"'));
      if (types(kind)) tokens.push(lit(',"code":"'), '[0-9] [0-9]', lit('"'));
    }
    // Only constrain the four-token document format. Every word and digit
    // still has to be transcribed by the model from the new observation.
    if (kind === 'report')
      tokens.push(lit(',"receipt":"'), Array(4).fill('[A-Za-z0-9]{1,12}').join(' " " '), lit('"'));
    return tokens.concat(lit('}')).join(' ');
  };
  const options = act ? Object.keys(methods) : report ? ['report'] : ['observe'];
  const grammar = 'root ::= ' + [...options, 'stop'].map(action).join(' | ');
  const instruction = act
    ? [
        'Select one editing command. Copy digits from the request and word values from the current document. Each space separates two words. Numbers count as words.',
        'Type these digits at the current caret: 31 => {"action":"type","code":"31"}',
        'Delete the final character with Backspace => {"action":"backspace"}',
        'Move the caret left once => {"action":"left"}',
        'Send separate key down and key up events for the left arrow => {"action":"hold"}',
        'Insert digits 65 before the final character => {"action":"insert","code":"65"}',
        'Correct the final character by deleting it and typing 72 => {"action":"correct","code":"72"}',
        'For the example document Snow Oak City 7325:',
        'Double-click to select the first word => {"action":"select","word":"Snow"}',
        'Double-click to select the second word => {"action":"select","word":"Oak"}',
        'Double-click to select the fourth word => {"action":"select","word":"7325"}',
        'Replace the fourth word by double-clicking it and typing 62 => {"action":"replace","word":"7325","code":"62"}',
        'Current document: ' + tree,
        'Request: ' + prompt,
      ].join('\n')
    : report
      ? 'Report the complete document as {"action":"report","receipt":"..."} preserving all spaces, letters and digits. Document:\n' +
        tree
      : 'Observe the authorized editor window to read the document.';
  return {
    model: 'cua-local',
    stream: false,
    temperature: 0,
    max_tokens: 90,
    grammar,
    messages: [
      {
        role: 'system',
        content:
          'Operate a disposable text editor with structured virtual input. Output JSON only. Stop if unsafe.',
      },
      { role: 'user', content: instruction },
    ],
  };
}

export function editorCall(id, title, decision, tree, words) {
  assert(
    id === 'com.apple.TextEdit'
      ? /^CUA-[a-f0-9]{8}-[a-f0-9]{3}$/.test(title)
      : /^windows\.\d+\.\d+$/.test(id) && /^CuaNote[a-f0-9]{12}$/.test(title),
  );
  const { action, word, code } = decision;
  const fields = ['action'];
  const program = [
    'const app=await cua.getApp(' + JSON.stringify(id) + ');',
    'const matches=(await app.getWindows()).filter(w=>typeof w.title==="string" && w.title.includes(' +
      JSON.stringify(title) +
      '));',
    'if(matches.length!==1) throw Error("EDITOR_WINDOW_AMBIGUOUS");',
    'const win=matches[0]; const caps=await win.getInputCapabilities();',
    'if(!caps.screenshot || caps.coordinateSpace!=="screenshot") throw Error("EDITOR_CAPTURE_UNAVAILABLE");',
  ];
  if (action === 'observe') {
    // Classic Notepad exposes its status panes as Edit controls alongside
    // the Document. Reject absent or ambiguous document roles.
    const role = id === 'com.apple.TextEdit' ? 'AXTextArea' : 'ControlType.Document';
    program.push(
      'const doc=(await win.getSnapshot()).elements.filter(e=>e.role===' +
        JSON.stringify(role) +
        ' && typeof e.value==="string" && e.value);',
      'if(doc.length!==1) throw Error(doc.length===0?"EDITOR_DOCUMENT_MISSING":"EDITOR_DOCUMENT_AMBIGUOUS");',
      'return {caps,tree:doc[0].value};',
    );
  } else {
    assert(Object.hasOwn(methods, action));
    assert(line.test(tree) && tree.length <= 48);
    program.push('await win.getScreenshot();');
    if (usesWord(action)) {
      fields.push('word');
      assert.deepEqual(
        words.map((w) => w.word),
        tree.split(' '),
        'document has changed',
      );
      const matches = words.filter((w) => w.word === word);
      assert.equal(matches.length, 1);
      const { x, y } = matches[0];
      assert([x, y].every((v) => Number.isInteger(v) && v >= 0 && v <= 999));
      program.push(
        'inspect(await win.click([' + x + ',' + y + '],{relative:true,mouseButton:"left",clickCount:2}));',
      );
    }
    if (action === 'hold')
      program.push(
        'try { inspect(await win.sendKeyEvent("ArrowLeft","down")); } finally { inspect(await win.sendKeyEvent("ArrowLeft","up")); }',
      );
    if (action === 'backspace' || action === 'correct')
      program.push('inspect(await win.pressKey("Backspace",[]));');
    if (action === 'left' || action === 'insert')
      program.push('inspect(await win.pressKey("ArrowLeft",[]));');
    if (types(action)) {
      fields.push('code');
      assert.match(code, /^\d{2}$/);
      program.push('inspect(await win.typeText(' + JSON.stringify(code) + '));');
    }
    // A separate observation after asynchronous dispatch cannot repeat input.
    program.push('return {caps,issued:true,tree:"Awaiting editor readback"};');
  }
  assert.deepEqual(Object.keys(decision).sort(), fields.sort());
  return { code: program.join('\n') };
}

export function judgeEditor(task, before, after, { actual, reply, held, dispatch }) {
  for (const key of ['pid', 'round', 'foreground', 'pointerX', 'pointerY'])
    assert(Number.isFinite(before[key]) && before[key] === after[key], 'changed or missing ' + key);
  const { seed, kind, code, word } = task;
  assert.equal(before.round, task.round);
  assert.equal(before.text, seed);
  assert.equal(before.selectionStart, seed.length);
  assert.equal(before.selectionEnd, seed.length);
  assert(before.foreground !== 0 && !before.interference && !after.interference);
  assert.equal(held, 0);
  assert.deepEqual(actual, methods[kind]);
  assert.equal(reply, after.text);
  if (usesWord(kind)) {
    const cursor = dispatch.find((d) => d.virtualCursor);
    assert.ok(cursor?.overlayVisible, 'no visible cursor at selected word');
  }
  const prefix = seed.slice(0, -1);
  const expected =
    {
      type: seed + code,
      backspace: prefix,
      correct: prefix + code,
      insert: prefix + code + seed.at(-1),
      replace: seed.slice(0, seed.lastIndexOf(' ') + 1) + code,
    }[kind] ?? seed;
  assert.equal(after.text, expected);
  if (kind === 'select') {
    const start = seed.indexOf(word);
    assert.equal(after.selectionStart, start);
    // Classic Notepad includes the trailing space when double-clicking.
    const selected = seed.slice(start, after.selectionEnd);
    assert(selected === word || selected === word + ' ', 'different selection');
  } else {
    const pos = expected.length - Number(['hold', 'left', 'insert'].includes(kind));
    assert.deepEqual([after.selectionStart, after.selectionEnd], [pos, pos]);
  }
}
