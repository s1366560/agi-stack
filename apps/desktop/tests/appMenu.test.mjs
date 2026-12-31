import { createRequire } from 'node:module';
import assert from 'node:assert/strict';
import test from 'node:test';
const {applicationMenu}=createRequire(import.meta.url)('../dist/appMenu.js');

test('native commands follow page availability, language and a replaced workspace picker owner',async()=>{
  let items, finish;
  const messages=[];
  const win={isDestroyed:()=>false,webContents:{send:(...args)=>messages.push(args)}};
  const menu=applicationMenu(template=>{items=template.find(row=>row.submenu).submenu;},
    ()=>win,()=>new Promise(resolve=>{finish=resolve;}));
  const get=id=>items.find(item=>item.id===id);
  menu.reset();
  assert.equal(get('new-session').enabled,false);
  assert.equal(get('update-check'),undefined);
  menu.update(['new-session','workspace-open','update-restart']);
  const clicked=get('new-session').click;
  clicked();
  assert.equal(get('update-restart').enabled,true);
  assert.equal(get('workspace-add').enabled,false);
  get('workspace-open').click();
  menu.update(['open-settings']);
  finish(['/private']);
  await Promise.resolve();
  clicked();
  menu.locale('zh-CN');
  assert.equal(get('open-settings').label,'设置…');
  assert.equal(menu.update(['unsupported']),false);
  assert.deepEqual(messages,[['desktop:menu-command','new-session']]);
});

test('View menu Reload invokes guarded onReload callback instead of bypassing restartReview', () => {
  let fullTemplate;
  let reloaded = 0;
  const win = { isDestroyed: () => false, webContents: { send: () => {}, reload: () => { reloaded += 100; } } };
  const menu = applicationMenu(
    (template) => { fullTemplate = template; },
    () => win,
    async () => [],
    () => { reloaded += 1; },
  );
  menu.reset();
  const view = fullTemplate.find((row) => row.id === 'view-menu');
  assert.ok(view && Array.isArray(view.submenu));
  const reloadItem = view.submenu.find((item) => item.id === 'view-reload');
  assert.ok(reloadItem);
  assert.equal(reloadItem.accelerator, 'CmdOrCtrl+R');
  reloadItem.click();
  assert.equal(reloaded, 1);
});

