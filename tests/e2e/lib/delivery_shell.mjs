// A second, clean install starts with the actual default seed set. Electron
// owns the server and its renderer drives the production HTTP update client.
import assert from 'node:assert/strict';
import {copyFileSync,mkdirSync,mkdtempSync} from 'node:fs';
import {basename,join} from 'node:path';
import {profileDefaults} from '../../../scripts/lib/profile-defaults.mjs';
import {api,control,envelope,prefix} from './delivery_catalog.mjs';
import {exercisePanels} from './delivery_client.mjs';
import {descriptor} from './delivery_patch.mjs';
import {connectDeliveryMarket} from './delivery_remote.mjs';
import {launch} from './packaged_desktop.mjs';
import {REPO_ROOT} from './env.mjs';

export async function verifyPackagedUpdates({kit,lifecycle,order,current,next,old,patch,siblingPatch}) {
  const stage = mkdtempSync(join(kit.stage,'packaged-'));
  const workspaceDir = join(stage,'workspace');
  const dataDir = join(stage,'data');
  const seeds = join(stage,'seeds');
  for (const path of [workspaceDir,seeds]) mkdirSync(path);
  kit.trust(dataDir,'desktop');
  const defaults = new Set(profileDefaults(REPO_ROOT,'desktop'));
  for (const id of defaults) {
    const file = current.get(id);
    copyFileSync(file,join(seeds,basename(file)));
  }
  const shell = {stage,options:{workspaceDir,dataDir}};
  const {app,host,page} = await launch(shell,seeds);
  try {
    await app.evaluate(({BrowserWindow})=>BrowserWindow.getAllWindows()[0].setContentSize(1640,1024));
    const remote = await connectDeliveryMarket(kit,lifecycle,[{host}]);
    const get = path => host.json('GET',path);
    const rows = async () => (await get(api)).plugins;
    async function applied(job,id) {
      const task = await host.pollPluginTask(job.id);
      assert.equal(task.status,'done',id+' '+task.error);
      assert.equal(task.needs_restart,false,id);
      host.alive();
    }
    for (const id of order) {
      if (!defaults.has(prefix(id))) await applied(await remote.install(current.get(prefix(id))),id);
      const installed = (await rows()).find(row=>row.id===prefix(id));
      assert.equal(installed?.version,descriptor(id).version,id);
      assert.equal(installed.state,'active',id);
    }
    async function roundTrip(id,file) {
      const path = control(id);
      const view = () => get(path+'/release');
      const original = await view();
      let layoutLease;
      const verify = async version => {
        const installed = (await rows()).find(row=>row.id===prefix(id));
        assert.equal(installed.version,version,id);
        assert.equal(installed.state,'active',id);
        if (id==='rightbar') {
          await page.reload();
          const lease = await exercisePanels(page,version,{switchLayout:true});
          if (layoutLease) assert.notEqual(lease,layoutLease,'version switch retained the prior layout lease');
          layoutLease = lease;
        }
      };
      // Start with a real, pinned layout so both directions exercise the
      // published-layout switch in the same Electron workspace.
      if (id==='rightbar') await verify(descriptor(id).version);
      await applied(await remote.update(file),id);
      const updated = await view();
      assert.equal(updated.previous_artifact,original.artifact,id);
      assert.notEqual(updated.artifact,original.artifact,id);
      await verify(basename(file,'.agipkg').slice(prefix(id).length+1));
      await applied(await host.json('POST',path+'/rollback/'+updated.revision),id);
      const restored = await view();
      assert.equal(restored.artifact,original.artifact,id);
      assert.equal(restored.previous_artifact,updated.artifact,id);
      await verify(descriptor(id).version);
      await remote.withdraw(host);
      console.log('Packaged Electron updated and restored',basename(file));
    }
    for (const id of order) await roundTrip(id,next.get(prefix(id)));
    await applied(await remote.install(old),envelope);
    await roundTrip(envelope,patch);
    await roundTrip(envelope,siblingPatch);
    host.alive();
  } finally {
    await app.close();
  }
}
