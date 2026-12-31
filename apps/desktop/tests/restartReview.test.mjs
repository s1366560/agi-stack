import { createRequire } from 'node:module';
import assert from 'node:assert/strict';
import test from 'node:test';
const {reviewRestart}=createRequire(import.meta.url)('../dist/restartReview.js');
const ok=()=>({token:'state-a',items:[],blocked:false});
const risk=()=>({...ok(),items:['Terminal 1']});

test('restart is quiet when safe, defaults to Later on impact and rechecks after an explicit restart',async ()=>{
  let asks=0;
  const later=async opts=>{
    asks++;
    assert.equal(opts.defaultId,0);
    assert.equal(opts.cancelId,0);
    assert.equal(opts.buttons[0],'Later');
    assert.match(opts.detail,/Terminal 1/);
    return 0;
  };
  assert.equal(await reviewRestart(ok,later,false),true);
  assert.equal(asks,0);
  assert.equal(await reviewRestart(risk,later,false),false);
  assert.equal(asks,1);
  let reads=0;
  assert.equal(await reviewRestart(()=>{reads++;return risk();},async()=>1,false),true);
  assert.equal(reads,2);
});

test('changed work, unavailable reports and approvals in flight do not inherit a restart decision',async()=>{
  let next=false;
  const changed=()=>next ? {...risk(),token:'new',items:['Terminal 2']} : risk();
  assert.equal(await reviewRestart(changed,async()=>{if(next)return 0;next=true;return 1;},false),false);
  for(const item of [null,{}, {...risk(),blocked:true}, {...ok(),items:'x'}]) {
    assert.equal(await reviewRestart(()=>item, async opts=>{assert.equal(opts.buttons.length,1);return 1;},true),false);
  }
});

test('a replacement renderer cannot confirm a stale request or skip trusted-sender checks',async()=>{
  const {bindRestartReview}=createRequire(import.meta.url)('../dist/restartReview.js');
  let handle,challenge;
  const lifecycle=bindRestartReview({handle:(_,callback)=>{handle=callback;}},event=>{if(!event.trusted)throw Error();});
  const win={isDestroyed:()=>false,webContents:{isDestroyed:()=>false,send:(_,id)=>{challenge=id;}}};
  const first=lifecycle.inspect(win,async()=>1,false);
  const old=challenge;
  assert.throws(()=>handle({},old,ok()));
  lifecycle.reset();
  assert.equal(await first,false);
  const second=lifecycle.inspect(win,async()=>0,false);
  assert.notEqual(old,challenge);
  handle({trusted:true},old,ok());
  handle({trusted:true},challenge,risk());
  assert.equal(await second,false);
});

test('page-reload scope sends scope to renderer and displays reload copy', async () => {
  const { bindRestartReview } = createRequire(import.meta.url)('../dist/restartReview.js');
  let handle;
  let sent;
  const lifecycle = bindRestartReview(
    { handle: (_, cb) => { handle = cb; } },
    (event) => { if (!event.trusted) throw Error(); },
  );
  const win = {
    isDestroyed: () => false,
    webContents: { isDestroyed: () => false, send: (...args) => { sent = args; } },
  };
  let asked;
  const pending = lifecycle.inspect(win, async (opts) => { asked = opts; return 0; }, false, 'page-reload');
  assert.equal(sent[0], 'desktop:restart-inspect');
  assert.equal(sent[2], 'page-reload');
  handle({ trusted: true }, sent[1], { token: 't-reload', items: ['Unsaved · Settings'], blocked: false });
  assert.equal(await pending, false);
  assert.match(asked.title, /Reload/i);
  assert.match(asked.buttons[1], /Reload/i);
});

test('host-restart scope uses backend restart copy and rejects overlapping inspect calls without prompting', async () => {
  const { bindRestartReview } = createRequire(import.meta.url)('../dist/restartReview.js');
  let handle;
  let sendCount = 0;
  let lastSent;
  const lifecycle = bindRestartReview(
    { handle: (_, cb) => { handle = cb; } },
    (event) => { if (!event.trusted) throw Error(); },
  );
  const win = {
    isDestroyed: () => false,
    webContents: { isDestroyed: () => false, send: (...args) => { sendCount++; lastSent = args; } },
  };
  let asks = 0;
  let asked;
  const first = lifecycle.inspect(win, async (opts) => { asks++; asked = opts; return 0; }, false, 'host-restart');
  // Overlapping inspect must immediately return false without sending IPC or showing a spurious dialog.
  const overlapping = await lifecycle.inspect(win, async () => { asks++; return 0; }, false, 'host-restart');
  assert.equal(overlapping, false);
  assert.equal(sendCount, 1);
  assert.equal(asks, 0);
  handle({ trusted: true }, lastSent[1], { token: 't-host', items: ['Terminal 1'], blocked: false });
  assert.equal(await first, false);
  assert.equal(asks, 1);
  assert.equal(asked.title, 'Host Restart');
  assert.match(asked.message, /backend service/i);
});

