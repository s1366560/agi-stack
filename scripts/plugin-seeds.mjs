// Build a signed distribution for isolated first boot. Temporary module archives
// and signing keys live in the kit, never in the resulting seed directory.
import {copyFileSync, mkdirSync, mkdtempSync, rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {basename, join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {seedPluginIds} from './lib/profile-defaults.mjs';
import {signedPackages} from '../tests/e2e/lib/signed_packages.mjs';
import {loadWorkspaceInventory} from './plugin-governance/inventory.mjs';
import {buildProducts, selectSeedProducts} from './plugin-governance/products.mjs';
import {AUTOMATIONS, COMPONENTS} from './plugin-governance/automation-bundle.mjs';

const kit = signedPackages();
const dir = mkdtempSync(join(tmpdir(),'agistack-seeds-'));
try {
  const dataDir = join(dir,'data');
  const seedDir = join(dir,'archives');
  const signed = join(kit.stage, 'signed');
  mkdirSync(signed);
  // Include all defaults plus complete optional groups. Only the profile
  // chooses what will be activated. The full distribution includes sidecars.
  const root = fileURLToPath(new URL('../', import.meta.url));
  const {products, byId} = loadWorkspaceInventory(root);
  const selected = process.argv.includes('--all') ? products : selectSeedProducts(products, seedPluginIds(root));
  const plugins = selected.flatMap(p => p.modules);
  const sources = plugins.filter(id => id !== AUTOMATIONS);
  const files = await kit.packAll(sources.map(id => id.slice('agistack.'.length)));
  for (const archive of files) copyFileSync(archive, join(signed, basename(archive)));
  if (plugins.includes(AUTOMATIONS)) {
    const version = byId.get(AUTOMATIONS).version;
    const [schedules, workflows] = COMPONENTS.map(id => files[sources.indexOf(id)]);
    kit.cli('bundle-automations', '--version', version, '--out-dir', signed,
      '--orchestration', schedules, '--workflows', workflows);
    kit.cli('sign', join(signed, AUTOMATIONS + '-' + version + '.agipkg'),
      '--key', join(kit.stage, 'publisher.key'));
  }
  buildProducts({
    products: selected, input: signed, output: seedDir, cli: kit.cli,
    key: join(kit.stage,'publisher.key'), trustedKeys: join(kit.stage,'trusted.json'),
  });
  for (const profile of ['cloud','desktop','headless','acp']) kit.trust(dataDir,profile);
  console.log('Created isolated profiles and',selected.length,'signed products for',plugins.length,'modules in',dir);
  const quote = value => "'" + value.replaceAll("'", "'\\''") + "'";
  console.log('export AGISTACK_SEED_PLUGINS_DIR=' + quote(seedDir));
  console.log('export AGISTACK_DATA_DIR=' + quote(dataDir));
  console.log('make dev DEV_HOST_ARGS=\'--data-dir "$(AGISTACK_DATA_DIR)"\'');
  console.log('make dev-desktop');
} catch (error) {
  rmSync(dir,{recursive:true,force:true});
  throw error;
} finally {
  kit.cleanup();
}
