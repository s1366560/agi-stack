// Load a fresh production shell on every generation. The host chooses and
// leases the package. No component mocks, cached documents or test bundles.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import {REPO_ROOT} from './env.mjs';
import {chat,guestSelector,layoutFrame,assertGuestBoundary} from './plugin_frames.mjs';

const {chromium} = createRequire(join(REPO_ROOT,'apps/web/package.json'))('playwright-core');

export function clientArgs() {
  if (process.env.AGISTACK_DELIVERY_IMAGE) return [];
  return ['--web-dist',process.env.AGISTACK_WEB_DIST ?? join(REPO_ROOT,'apps/web/dist')];
}

export async function exercisePanels(page,version,{switchLayout=false}={}) {
  await page.getByTestId('nav-view-agistack.agent-runtime:chat').click();
  await chat(page).getByTestId('composer-plus-btn').waitFor();
  const button = chat(page).getByTestId('toggle-rightbar-btn');
  const sidebar = layoutFrame(page).getByTestId('right-sidebar-host');
  await button.waitFor();
  if (!await sidebar.isVisible()) await button.click();
  await sidebar.waitFor();
  const frame = page.locator(guestSelector('agistack.rightbar','workspace.rightbar',version));
  if (switchLayout && !await frame.count()) {
    // Electron deliberately preserves its workspace across reloads. Follow
    // the user's explicit switch flow while the original layout is usable.
    const layout=layoutFrame(page);
    await layout.getByTestId('rightbar-settings-btn').click();
    await layout.getByTestId('rightbar-use-published').click();
    await frame.waitFor();
    await sidebar.waitFor();
  }
  assert.ok(await frame.getAttribute('data-lease'));
  await assertGuestBoundary(sidebar);
  await button.click();
  await sidebar.waitFor({state:'hidden'});
  await button.click();
  await sidebar.waitFor();
}

export async function renderRightbar({host,auth,adminEmail,adminPassword},version) {
  const leases = '/api/v1/ui/leases';
  const previous = new Set(auth ? [] : (await host.json('GET',leases)).map(row=>row.lease_id));
  const browser = await chromium.launch({headless:true,...(process.env.CHROME_BIN ?
    {executablePath:process.env.CHROME_BIN} : {channel:'chrome'})});
  try {
    const page = await browser.newPage({locale:'en-US',viewport:{width:1660,height:1080}});
    page.setDefaultTimeout(30000);
    const origin = new URL(host.url).origin;
    await page.route('**/*',route=>{
      const request = route.request();
      if (new URL(request.url()).origin !== origin) return route.abort();
      return auth ? route.continue() :
        route.continue({headers:{...request.headers(),...host.authHeaders()}});
    });
    // Only the throwing candidate emits this signal, inside its render call.
    const fault = new Promise((_,reject)=>page.on('console',msg=>{
      if (msg.type()==='error' && msg.text()==='AUDIT_RENDER_FAILURE') reject(new Error(msg.text()));
    }));
    async function load() {
      await page.goto(host.url);
      if (auth) {
        await page.getByTestId('host-login-email').fill(adminEmail);
        await page.getByTestId('host-login-password').fill(adminPassword);
        await page.getByTestId('host-login-submit').click();
      }
      await exercisePanels(page,version);
    }
    try {
      await Promise.race([fault,load()]);
    } finally {
      if (auth) {
        // Cloud layout pins belong to this browser login. Logout also
        // releases the lease if the guest failed before it could draw a UI.
        await page.getByTestId('host-sign-out').click();
        const [released]=await Promise.all([
          page.waitForResponse(r=>new URL(r.url()).pathname===leases+'/logout'),
          page.locator('dialog[open]').getByRole('button',{name:/^(Sign out|退出登录)$/}).click(),
        ]);
        assert.equal(released.status(),204);
        await page.getByTestId('host-login-submit').waitFor();
      }
    }
  } finally {
    await browser.close();
    if (!auth) {
      // IPC layouts intentionally survive closing Chromium. End only this
      // window's leases, keeping the matrix's independent inspection lease.
      for (const row of await host.json('GET',leases)) {
        if (!previous.has(row.lease_id)) await host.json('DELETE',leases+'/'+row.lease_id);
      }
      assert.deepEqual(new Set((await host.json('GET',leases)).map(row=>row.lease_id)),previous);
    }
  }
}
