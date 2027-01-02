// Exercise the actual release-PR preview and pre-upload checks on the
// artifacts which the fixed Host consumes. All sources are workspace-local.
import assert from 'node:assert/strict';
import { copyFileSync, linkSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { basename, join } from 'node:path';
import { verifyDualIndexPublication } from '../../../scripts/check-market-publication.mjs';
import { verifyPreviewGraph, generateStagedCatalog } from '../../../scripts/plugin-governance/candidate-index.mjs';
import { checkCatalogReleases } from '../../../scripts/plugin-governance/release-dependencies.mjs';

const envelope = 'agistack.automations';
const read = path => JSON.parse(readFileSync(path));
const write = (path, data) => writeFileSync(path, JSON.stringify(data));

function release(id, file) {
  const name = basename(file);
  assert.ok(name.startsWith(id + '-') && name.endsWith('.agipkg'));
  return { plugin_id: id, version: name.slice(id.length + 1, -'.agipkg'.length), pkg_file: name };
}

export function publicationFixture({ kit, publisher, current }) {
  const root = mkdtempSync(join(kit.stage, 'publication-'));
  const path = name => join(root, name);
  for (const name of ['prior', 'market', 'plugins']) mkdirSync(path(name));
  copyFileSync(join(kit.stage, 'trusted.json'), path('market/trusted-publishers.json'));
  writeFileSync(path('market/sources.yaml'), 'trusted_keys: trusted-publishers.json\nsources:\n  - kind: directory\n' +
    '    path: ' + JSON.stringify(path('prior')) + '\n    base_url: https://prior.invalid/packages\n');
  // The disposable market only holds two local builds of each package. It
  // cannot supply the historical caps or public receipts of the live market.
  write(path('market/host-compatibility.json'), { schema_version: 1, host_releases: [],
    legacy_v1_excluded: current.has(envelope) ? [envelope] : [] });
  write(path('plugins/market-policy.json'), { schema_version: 1, releases: [] });
  const packages = {};
  for (const [id, file] of current) {
    const { version, pkg_file } = release(id, file);
    linkSync(file, path('prior/' + pkg_file));
    mkdirSync(path('plugins/' + id));
    writeFileSync(path('plugins/' + id + '/agistack-plugin.toml'), 'id = "' + id + '"\nversion = "' + version + '"\n');
    packages[id] = { kind: 'official', latest_stable_version: version, exported_versions: [version] };
  }
  const state = path('market/release-state.json');
  const ledger = { schema_version: 1, packages };
  write(state, ledger);
  const staged = pending => generateStagedCatalog({
    root, cli: publisher, pending, scratch: mkdtempSync(path('catalog-')),
  });
  const existing = staged([]);
  verifyDualIndexPublication(existing);
  const prior = read(existing.v3Index);
  const dispatch = path('dispatch.json');
  function preview(changes, dist = join(kit.stage, 'published')) {
    const publish_targets = [...changes].map(([id, file]) => release(id, file));
    write(dispatch, { status: 'READY', publish_targets });
    verifyPreviewGraph({ dispatch, index: existing.v3Index, state, cli: publisher, dist });
  }
  function verify(changes) {
    const items = [...changes].map(([id, file]) => ({
      plugin_id: id, action: 'publish', origin: 'official', to_version: release(id, file).version,
    }));
    write(path('market/release-plan.json'), { schema_version: 1, items });
    const merged = staged([...changes.values()].map(file => ({ file, pkg_file: basename(file) })));
    verifyDualIndexPublication(merged);
    const catalog = read(merged.v3Index);
    // Reuse verified per-version records for isolated releases. The
    // unselected packages must come from the previous signed archives.
    return subset => {
      const added = [...subset].map(([id, file]) => ({ id, version: release(id, file).version }));
      const packages = prior.packages.map(pkg => subset.has(pkg.id)
        ? catalog.packages.find(p => p.id === pkg.id) : pkg);
      checkCatalogReleases({ packages }, added, ledger);
    };
  }
  return { preview, verify };
}

export function verifyDeliveryPublication({ kit, publisher, current, next, old, patch, siblingPatch }) {
  const market = publicationFixture({ kit, publisher, current: new Map(current).set(envelope, old) });
  const batch = new Map(next).set(envelope, patch);
  market.preview(batch);
  const check = market.verify(batch);
  for (const entry of next) {
    const single = new Map([entry]);
    market.preview(single);
    check(single);
  }
  const pair = (name, file) => new Map([[name, next.get(name)], [envelope, file]]);
  const workflows = pair('agistack.workflows', patch);
  market.preview(workflows);
  check(workflows);
  const orchestration = pair('agistack.orchestration', siblingPatch);
  market.preview(orchestration);
  market.verify(orchestration);
  console.log('Verified independent and staged delivery of', batch.size, 'signed packages and both envelope transitions');
}
