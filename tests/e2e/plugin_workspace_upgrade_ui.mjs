// Load the three independent providers in a real authenticated document.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import test from 'node:test';
import {REPO_ROOT,waitUntil} from './lib/env.mjs';
import {writeMockAnnotatedMcpServer} from './lib/mcp_stdio.mjs';
import {startHost} from './lib/host_process.mjs';
import {installLocalPluginAndWait} from './lib/scenario_helpers.mjs';
import {signedPackages} from './lib/signed_packages.mjs';
import {release} from './lib/stream_upgrade.mjs';
import {assertGuestBoundary,guest,guestSelector} from './lib/plugin_frames.mjs';

const {chromium}=createRequire(join(REPO_ROOT,'apps/web/package.json'))('playwright-core');
const web=process.env.AGISTACK_WEB_DIST ?? join(REPO_ROOT,'apps/web/dist');

test('Chrome workspace, skills and MCP pages keep their own signed UI and route leases',{timeout:600000},async t=>{
  const kit=signedPackages();
  t.after(()=>kit.cleanup());
  const files=[
    ['dev-workspace','TerminalWorkspacesPanel',"{t('rightbar.tab.terminal')}"],
    ['mcp','McpSettingsPanel',"{tr('mcp.title')}"],
    ['skills-rules','locale.ts','Progressive Skills (SKILL.md)'],
  ];
  const feeds=files.map(([name,file,before])=>({
    id:'agistack.'+name,
    packages:release(kit,name,[['ui/src/'+(file.includes('.') ? file : file+'.tsx'),before,before+' generation-two-'+name],
      ...(name==='dev-workspace' ? [['backend/src/policy.rs','DEFAULT_COLS: u16 = 100','DEFAULT_COLS: u16 = 132']] : [])]),
  }));
  const host=await startHost({...kit.options,extraArgs:['--web-dist',web]});
  t.after(()=>host.stop());
  kit.trust(host.dataDir,host.profile);
  async function publish(i){
    for(const {id,packages} of feeds){
      const task=await installLocalPluginAndWait(host,packages[i],{acceptRisk:false});
      assert.equal(task.status,'done',id+' '+task.error);
      assert.equal(task.needs_restart,false);
    }
  }
  await publish(0);
  const browser=await chromium.launch({headless:true,...(process.env.CHROME_BIN ?
    {executablePath:process.env.CHROME_BIN}:{channel:'chrome'})});
  try{
    // The assertions below use English headings on every release.
    const context=await browser.newContext({viewport:{width:1540,height:1000},locale:'en-US'});
    // Restrict the disposable Desktop credential to the host's loopback origin.
    const origin=new URL(host.url).origin;
    await context.route('**/*',route=>{
      const req=route.request();
      return new URL(req.url()).origin===origin
        ?route.continue({headers:{...req.headers(),...host.authHeaders()}}):route.abort();
    });
    async function open(){
      const page=await context.newPage();
      const tickets=new Map(),calls=new Set();
      page.setDefaultTimeout(15000);
      page.on('response',async response=>{
        const path=new URL(response.url()).pathname;
        if(!response.ok()) return;
        if(path==='/api/v1/ui/leases'){
          const value=await response.json().catch(()=>null);
          if(value) tickets.set(value.plugin_id,value.lease_id);
        }
        if(path.startsWith('/api/v1/p/')){
          const headers=response.request().headers();
          if(headers['x-agistack-plugin-generation']){
            calls.add(headers['x-agistack-ui-lease']);
            if(path==='/api/v1/p/agistack.mcp/capabilities') calls.add('mcp-access:'+headers['x-agistack-ui-lease']);
          }
        }
      });
      await page.goto(host.url);
      await waitUntil(()=>feeds.every(f=>tickets.has(f.id)),{label:'all three workspace leases',timeoutMs:15000});
      return {page,tickets,calls};
    }
    async function verify({page,tickets,calls},v2,cols){
      const mcp='agistack.mcp';
      await page.getByTestId('nav-view-agistack.dev-workspace:terminal').click();
      const workspace = page.frameLocator('iframe[data-workspace-role="terminal"]');
      const dock = workspace.getByTestId('rightbar-terminal-tab');
      await dock.waitFor();
      await assertGuestBoundary(dock);
      for (const role of ['terminal','controller']) {
        assert.equal(await page.locator('iframe[data-workspace-role="'+role+'"]').getAttribute('data-lease'),
          tickets.get('agistack.dev-workspace'));
      }
      const mount = workspace.getByTestId('execd-mount-disclosure');
      const transport = mount.getByLabel('Execd transport mode');
      if (!await transport.isVisible()) await mount.locator('summary').click();
      await transport.waitFor();
      await mount.locator('summary').click();
      assert.ok(calls.has('mcp-access:'+tickets.get(mcp)), 'workspace checks execd through its MCP page lease');
      assert.equal(await workspace.getByText('generation-two-dev-workspace',{exact:false}).count(),Number(v2));
      const created=page.waitForResponse(r=>r.request().method()==='POST' &&
        new URL(r.url()).pathname==='/api/v1/p/agistack.dev-workspace/terminals');
      await workspace.getByTestId('terminal-create').click();
      const terminal=await created;
      assert.equal(terminal.status(),200);
      assert.equal(terminal.request().headers()['x-agistack-ui-lease'],tickets.get('agistack.dev-workspace'));
      assert.equal((await terminal.json()).cols,cols);
      await page.getByTestId('nav-view-agistack.mcp:mcp').click();
      const root=guest(page,mcp);
      const mcpHeading=root.locator('section.card').getByText('MCP Servers'+(v2?' generation-two-mcp':''),{exact:true});
      await mcpHeading.waitFor();
      assert.equal(await root.getByText('generation-two-mcp',{exact:false}).count(),Number(v2));
      await assertGuestBoundary(mcpHeading);
      assert.equal(await page.locator(guestSelector(mcp)).getAttribute('data-lease'),tickets.get(mcp));

      // The skills editor belongs to Settings and keeps its own page lease.
      const skills='agistack.skills-rules';
      const lease=tickets.get(skills);
      assert.equal(await page.locator(guestSelector(skills,'workspace.resources')).isVisible(),false);
      const request=page.waitForResponse(r=>new URL(r.url()).pathname==='/api/v1/p/'+skills+'/skills' && r.ok());
      await page.getByTestId('nav-host:settings').click();
      const dialog=page.getByTestId('settings-modal');
      const cat=dialog.getByTestId('settings-cat-section:agistack.skills-rules');
      await cat.waitFor();
      if(await cat.getAttribute('aria-current')!=='page') await cat.click();
      const editor=guest(dialog,skills);
      const heading=editor.getByText('Progressive Skills',{exact:false});
      await heading.waitFor();
      await assertGuestBoundary(heading);
      assert.equal(await dialog.locator(guestSelector(skills)).getAttribute('data-lease'),lease);
      assert.equal(await editor.getByText('generation-two-skills-rules',{exact:false}).count(),Number(v2));
      assert.equal((await request).request().headers()['x-agistack-ui-lease'],lease);
      assert.equal(tickets.get(skills),lease);
      await waitUntil(()=>feeds.every(f=>calls.has(tickets.get(f.id))),{label:'requests from each leased provider',timeoutMs:5000});
      const [reload]=await Promise.all([
        page.waitForResponse(r=>new URL(r.url()).pathname==='/api/v1/p/'+skills+'/reload'
          && r.request().method()==='POST'),
        editor.getByRole('button',{name:'Rescan Workspace'}).click(),
      ]);
      assert.equal(reload.status(),200);
      assert.equal(reload.request().headers()['x-agistack-ui-lease'],lease);
      await editor.getByRole('status').filter({hasText:/Workspace rescanned: .* project rules/}).waitFor();
      await page.getByTestId('settings-close-btn').click();
    }
    const a=await open();
    await verify(a,false,100);
    const original=new Map(a.tickets);
    await publish(1);
    const b=await open();
    await verify(b,true,132);
    a.calls.clear();
    // A page lease retains the UI. Each new PTY is a new execution.
    await verify(a,false,132);
    for(const {id} of feeds){
      assert.equal(a.tickets.get(id),original.get(id));
      assert.notEqual(b.tickets.get(id),original.get(id));
    }
    await b.page.getByTestId('nav-host:settings').click();
    await b.page.getByTestId('settings-locale-select').selectOption('zh-CN');
    await b.page.getByTestId('settings-cat-section:agistack.skills-rules').click();
    await guest(b.page.getByTestId('settings-modal'),'agistack.skills-rules').getByText('渐进式技能 (SKILL.md)',{exact:true}).waitFor();
    await b.page.getByTestId('settings-close-btn').click();
    // The second MCP release appends its marker outside the translated title.
    await guest(b.page,'agistack.mcp').locator('section.card').getByText('MCP 服务器 generation-two-mcp',{exact:true}).waitFor();
    // A fresh document must keep MCP usable when skills are disabled.
    await b.page.getByTestId('nav-host:settings').click();
    await b.page.getByTestId('settings-locale-select').selectOption('en');
    await b.page.getByTestId('settings-close-btn').click();
    await a.page.close();
    await b.page.close();
    await host.json('POST','/api/v1/plugins/agistack.skills-rules/toggle',{json:{enabled:false,cascade:false}});
    const independent=await context.newPage();
    independent.setDefaultTimeout(15000);
    await independent.goto(host.url);
    await independent.getByTestId('nav-view-agistack.mcp:mcp').click();
    const panel=guest(independent,'agistack.mcp');
    await panel.getByText('MCP Servers generation-two-mcp',{exact:true}).waitFor();
    assert.equal(await independent.getByTestId('mcp-resources-slot').count(),0);
    assert.equal(await panel.getByLabel('MCP server name').count(),0);
    const {command,args}=await writeMockAnnotatedMcpServer(kit.options.workspaceDir);
    await panel.getByRole('button',{name:'Add connection'}).click();
    await panel.getByLabel('MCP server name').fill('independent');
    await panel.getByLabel('MCP command').fill(command);
    await panel.getByLabel('MCP args').fill(args[0]);
    await panel.getByRole('button',{name:'Connect MCP'}).click();
    const server=panel.locator('article').filter({hasText:'independent'});
    await server.getByText('stdio · 2 tools',{exact:true}).waitFor();
    await server.getByRole('button',{name:'Delete configuration'}).click();
    const serversPath='/api/v1/p/agistack.mcp/servers';
    assert.ok((await host.json('GET',serversPath)).some(s=>s.name==='independent'));
    await panel.getByRole('button',{name:'Delete server'}).click();
    await server.waitFor({state:'detached'});
    assert.equal((await host.json('GET',serversPath)).some(s=>s.name==='independent'),false);
  }finally{await browser.close();}
});
