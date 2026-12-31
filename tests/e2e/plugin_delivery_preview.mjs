// The signed chat and delivery documents are separate opaque origins. Neither
// can supply a file path or a URL to the host's authenticated transport.
import assert from 'node:assert/strict';
import { writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import test from 'node:test';
import { REPO_ROOT, randomSecret, DEFAULT_TIMEOUT_MS } from './lib/env.mjs';
import { startCloudWithSuperadmin } from './lib/scenario_helpers.mjs';
import { signedPackages } from './lib/signed_packages.mjs';
import { allowLoopbackNetworkPolicy } from './lib/phase_mocks.mjs';
import { startMockLlm } from './lib/mock_llm.mjs';
import { chat, sessionList } from './lib/plugin_frames.mjs';

const { chromium } = createRequire(join(REPO_ROOT,'apps/web/package.json'))('playwright-core');
const { zipSync, strToU8 } = createRequire(join(REPO_ROOT,'apps/web/package.json'))('fflate');
const dist=process.env.AGISTACK_WEB_DIST ?? join(REPO_ROOT,'apps/web/dist');

// CI does not require LibreOffice. Exercise the same paginated PDF viewer
// with a local two-page document when the isolated converter is configured.
function twoPages() {
  if (process.env.AGISTACK_LIBREOFFICE_DIR) {
    const types='http://schemas.openxmlformats.org/package/2006/content-types';
    const rels='http://schemas.openxmlformats.org/package/2006/relationships';
    const office='http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument';
    const word='http://schemas.openxmlformats.org/wordprocessingml/2006/main';
    return ['brief.docx',zipSync({
      '[Content_Types].xml':strToU8(`<Types xmlns="${types}"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>`),
      '_rels/.rels':strToU8(`<Relationships xmlns="${rels}"><Relationship Id="rId1" Type="${office}" Target="word/document.xml"/></Relationships>`),
      'word/document.xml':strToU8(`<w:document xmlns:w="${word}"><w:body><w:p><w:r><w:t>First</w:t><w:br w:type="page"/><w:t>Second</w:t></w:r></w:p></w:body></w:document>`),
    })];
  }
  const objects=[
    '<< /Type /Catalog /Pages 2 0 R >>',
    '<< /Type /Pages /Count 2 /Kids [3 0 R 4 0 R] >>',
    '<< /Type /Page /Parent 2 0 R /MediaBox [0 0 500 700] /Resources << >> >>',
    '<< /Type /Page /Parent 2 0 R /MediaBox [0 0 700 500] /Resources << >> >>',
  ];
  let pdf='%PDF-1.4\n';
  const offsets=objects.map((value,i)=>{
    const offset=pdf.length;
    pdf+=(i+1)+' 0 obj\n'+value+'\nendobj\n';
    return String(offset).padStart(10,'0')+' 00000 n \n';
  });
  const start=pdf.length;
  pdf+='xref\n0 5\n0000000000 65535 f \n'+offsets.join('');
  return ['brief.pdf',Buffer.from(pdf+'trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n'+start+'\n%%EOF\n')];
}

test('view saved pages, switch sheets and authorize a site without disturbing the draft', {timeout:480_000},async t=>{
  const kit=signedPackages();
  const model=await startMockLlm();
  t.after(async()=>{await model.close();kit.cleanup();});
  const {host,adminAuth:auth,adminEmail,adminPassword}=await startCloudWithSuperadmin(t,{
    adminPassword:randomSecret()+'!Aa',hostOpts:{env:kit.options.env,extraArgs:['--web-dist',dist]},
  });
  await kit.install(host,['llm-router','agent-runtime','tools-workspace','deliverables'],auth);
  await allowLoopbackNetworkPolicy(host,auth);
  await host.configureMockLlm(model,{auth});
  await host.json('PUT','/api/v1/p/agistack.agent-runtime/permissions',{auth,json:{preset:'workspace_write'}});
  const {session_id:sid}=await host.createSession({title:'Results'},auth);
  const [documentName,documentBytes]=twoPages();
  writeFileSync(join(host.workspaceDir,documentName),documentBytes);
  model.enqueueTurns([{toolCalls:[{id:'brief-1',name:'present_deliverable',arguments:{
    title:'Two pages',kind:'file_ref',content:'Read both pages',path:documentName,
  }}]},{text:'Ready'}]);
  await host.json('POST','/api/v1/p/agistack.agent-runtime/sessions/'+sid+'/messages',{auth,json:{message:'Prepare brief'}});
  const sheet=value=>strToU8('<worksheet><sheetData><row r="1"><c r="A1"><v>'+value+'</v></c></row></sheetData></worksheet>');
  const file=join(host.workspaceDir,'report.xlsx');
  writeFileSync(file,zipSync({
    'xl/workbook.xml':strToU8('<workbook xmlns:r="urn:r"><sheets><sheet name="January" r:id="a"/><sheet name="February" r:id="b"/></sheets></workbook>'),
    'xl/_rels/workbook.xml.rels':strToU8('<Relationships><Relationship Id="a" Target="worksheets/sheet1.xml"/><Relationship Id="b" Target="worksheets/sheet2.xml"/></Relationships>'),
    'xl/worksheets/sheet1.xml':sheet(1234),'xl/worksheets/sheet2.xml':sheet(5678),
  }));
  model.enqueueTurns([{toolCalls:[{id:'sheet-1',name:'present_deliverable',arguments:{
    title:'Revenue',kind:'file_ref',content:'January and February',path:'report.xlsx',
  }}]},{text:'Prepared'}]);
  await host.json('POST','/api/v1/p/agistack.agent-runtime/sessions/'+sid+'/messages',{auth,json:{message:'Prepare revenue'}});
  writeFileSync(file,'A newer file must not replace this preview.');
  const html=`<button id="refresh">Refresh</button><output></output>
    <script>
    const load=()=>fetch('https://data.example/chart').then(r=>r.text()).then(v=>document.querySelector('output').textContent=v)
      .catch(()=>document.querySelector('output').textContent='Denied');
    document.querySelector('button').onclick=load;
    load();
    </script>`;
  model.enqueueTurns([{toolCalls:[{id:'page-1',name:'present_deliverable',arguments:{title:'Quarterly chart',kind:'html',content:html}}]},{text:'Complete'}]);
  await host.json('POST','/api/v1/p/agistack.agent-runtime/sessions/'+sid+'/messages',{auth,json:{message:'Prepare chart'}});
  const {items}=await host.json('GET','/api/v1/p/agistack.deliverables/sessions/'+sid+'/deliverables',{auth,query:{newest:true,limit:2}});
  assert.equal(items[0]?.title,'Quarterly chart');
  assert.equal(items[1]?.attachment?.filename,'report.xlsx');
  const browser=await chromium.launch({headless:true,...(process.env.CHROME_BIN?{executablePath:process.env.CHROME_BIN}:{channel:'chrome'})});
  t.after(()=>browser.close());
  const page=await browser.newPage({locale:'en-US',viewport:{width:1440,height:900}});
  page.setDefaultTimeout(DEFAULT_TIMEOUT_MS);
  const errors=[];
  page.on('pageerror',error=>errors.push(error.name));
  let requests=0;
  await page.route('https://data.example/**',async route=>{
    requests++;
    const headers=await route.request().allHeaders();
    assert.ok(!headers.cookie && !headers.authorization && !headers.referer);
    await route.fulfill({status:200,headers:{'Access-Control-Allow-Origin':'*'},body:'Chart data'});
  });
  const viewer=await page.request.get(new URL('/delivery-frame.html',host.url).href);
  const policy=viewer.headers()['content-security-policy'];
  assert.match(policy,/sandbox allow-scripts;/);
  assert.match(policy,/frame-src blob:/);
  assert.doesNotMatch(policy,/allow-same-origin/);
  await page.goto(host.url);
  await page.getByTestId('host-login-email').fill(adminEmail);
  await page.getByTestId('host-login-password').fill(adminPassword);
  await page.getByTestId('host-login-submit').click();
  await page.getByTestId('nav-view-agistack.agent-runtime:chat').click();
  await sessionList(page).getByTestId('session-item-'+sid).locator('.session-item-hit').click();
  const input=chat(page).locator('.composer-textarea');
  await input.fill('Keep this draft');
  await chat(page).getByRole('button',{name:/Two pages.*View/i}).click();
  const panel=page.locator('.result-panel');
  await panel.locator('canvas[aria-label="Page 1"]').waitFor({timeout:80000});
  await panel.getByRole('button',{name:'Next',exact:true}).click();
  await panel.locator('canvas[aria-label="Page 2"]').waitFor();
  await panel.getByRole('button',{name:'Close preview'}).click();
  const workbook=chat(page).getByRole('button',{name:/Revenue.*View/i});
  await workbook.click();
  await page.getByRole('cell',{name:'1234'}).waitFor();
  await page.getByRole('combobox',{name:'Worksheet'}).selectOption({label:'February'});
  await page.getByRole('cell',{name:'5678'}).waitFor();
  await page.getByRole('button',{name:'Close preview'}).click();
  const card=chat(page).getByRole('button',{name:/Quarterly chart.*View/i});
  await card.click();
  const ask=page.getByRole('button',{name:'Allow for this page'});
  await ask.waitFor();
  assert.equal(requests,0);
  assert.ok(page.url().endsWith('/results/'+items[0].id));
  await ask.click();
  const child=page.frameLocator('iframe[title="Interactive page"]').frameLocator('iframe');
  await child.getByText('Chart data').waitFor();
  assert.equal(requests,1);
  await page.getByRole('button',{name:'Revoke access'}).click();
  await child.getByText('Refresh').click();
  await child.getByText('Denied').waitFor();
  assert.equal(requests,1);
  await page.getByRole('button',{name:'Close preview'}).press('Escape');
  await page.locator('.result-panel').waitFor({state:'detached'});
  assert.equal(await input.inputValue(),'Keep this draft');
  await page.setViewportSize({width:390,height:844});
  await card.click();
  await ask.waitFor();
  await page.getByRole('button',{name:'Deny',exact:true}).click();
  await child.getByText('Denied').waitFor();
  assert.equal(requests,1);
  await page.getByRole('button',{name:'Ask again next time'}).click();
  assert.equal(await ask.count(),0);
  await child.getByText('Refresh').click();
  await ask.waitFor();
  assert.equal(requests,1);
  const link=page.url();
  await panel.getByRole('button',{name:'Close preview'}).click();
  await panel.waitFor({state:'detached'});
  await page.goto(link);
  await ask.waitFor({timeout:45000});
  assert.equal(page.url(),link);
  assert.equal(requests,1);
  assert.deepEqual(errors,[]);
});
