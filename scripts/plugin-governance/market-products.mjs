// Publish the distribution alongside the compatible v1/v2 projections.
// A products page is only a list of links. The v3 signature, per-module
// digests and trusted .agibundle signature remain the sources of authority.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { lstatSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { checkVersions, publishedOfficialPlugins } from '../check-market-publication.mjs';
import { buildProducts, planProducts, readProductFamilies } from './products.mjs';
import { unavailableCatalogConsumers } from './release-dependencies.mjs';
import { fullyRetired, hiddenRelease, indexMarketPolicy } from './market-policy.mjs';
import { expectedStateArchiveSha } from './publish-dispatch.mjs';
import { loadReleaseState, loadTrustedKeyBuffers, verifyDetachedEd25519Signature } from './release-state.mjs';

export function marketProducts({ index, releases, families, repository, trusted, releaseState }) {
  if (index.version !== 3 || index.schema_version !== 3) throw new Error('Expected a v3 index');
  const policy = indexMarketPolicy(index.release_policy, releaseState);
  const hidden = new Set(releases.filter(({ id, version }) => hiddenRelease(policy, id, version)).map(p => p.id));
  const unavailable = unavailableCatalogConsumers(index);
  for (const id of families.flat()) {
    const pkg = releaseState?.packages[id];
    if (pkg && fullyRetired(policy, id, pkg) && !releases.some(p => p.id === id)) hidden.add(id);
  }
  // Never distribute a partial bundle or an envelope containing a hidden member.
  // Unaffected modules remain independently available in the signed index.
  const excluded = new Set(unavailable.keys());
  for (const family of families) {
    if (family.some(id => hidden.has(id) || unavailable.has(id))) {
      for (const id of family) excluded.add(id);
    }
  }
  const visible = releases.filter(({ id }) => !hidden.has(id));
  if (!/^[\w.-]+\/[\w.-]+$/.test(repository)) throw new Error('Expected a GitHub repository');
  checkVersions(index, visible);
  const byId = new Map(index.packages.map(p => [p.id, p]));
  // A release plan may add a prerelease. Keep the stable version selected
  // by the signed index, as in the host, instead of promoting the preview.
  const selected = visible.map(({ id, version }) => {
    const active = byId.get(id).version;
    if (hiddenRelease(policy, id, active)) throw new Error(`Hidden active release for ${id}`);
    if (active !== version && active !== releaseState?.packages[id]?.latest_stable_version) {
      throw new Error(`Unexpected active version for ${id}: ${active}`);
    }
    return { id, version: active };
  });
  checkVersions(index, selected);
  const products = planProducts(
    selected.filter(({ id }) => !excluded.has(id)),
    families.filter(([id]) => !excluded.has(id)),
  );
  const assets = new Map();
  for (const { id, version } of selected) {
    const pkg = byId.get(id);
    const asset = pkg.versions.find(v => v.version === version);
    const filename = `${id}-${version}.agipkg`;
    const tag = `${id}@${version}`;
    const expected = `https://github.com/${repository}/releases/download/${tag}/${filename}`;
    const digest = expectedStateArchiveSha(releaseState, id, version);
    if (digest && digest !== asset.sha256) throw new Error(`Changed published bytes for ${tag}`);
    if (new URL(asset.download_url).origin !== 'https://github.com'
        || decodeURIComponent(asset.download_url) !== expected || !trusted.has(asset.signer_key_id)) {
      throw new Error(`Unexpected official publisher or source for ${tag}`);
    }
    assets.set(id, { ...asset, name: pkg.locales?.en?.title || pkg.name || id, filename, tag });
  }
  const bundles = products.filter(p => p.format === 'agibundle');
  const members = bundles.flatMap(p => p.modules.map(id => assets.get(id)));
  return { products, assets, bundles, members };
}

function escape(value) {
  return String(value).replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;').replaceAll("'", '&#39;');
}

export function productPage({ products, assets }) {
  const links = products.map(({ id, format, archive }) => {
    const asset = assets.get(id);
    const href = format === 'agibundle' ? archive : asset.download_url;
    return `<li><a href="${escape(href)}" download>${escape(asset.name)}</a> <small>.${format}</small></li>`;
  });
  return `<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>AGI Stack plugin downloads</title>
<style>
body{font:1rem/1.6 system-ui,sans-serif;color:#17322d;margin:3rem auto;padding:0 1rem;max-width:42rem}
ul{list-style:none;padding:0}li{display:flex;align-items:center;border-bottom:1px solid #d6e5e3}
a{display:block;flex:1;padding:.65rem 0;color:#075a66;text-underline-offset:.18em;overflow-wrap:anywhere}
small{color:#546769}
</style>
<main><h1>AGI Stack plugin downloads</h1>
<p>Download one signed file per plugin. A bundle includes its optional features. Use the in-app market to check compatibility and manage permissions.</p>
<ul>
${links.join('\n')}
</ul></main></html>
`;
}

// Fetch only approved bundle inputs, in a separate step without a signing key.
export function stageMembers({ members }, input, download) {
  mkdirSync(input, { mode: 0o700 });
  for (const member of members) download(member, input);
}

export function publishProducts(plan, { input, output, trustedKeys, key, cli }) {
  const files = new Set(readdirSync(input));
  for (const { tag, filename, sha256 } of plan.members) {
    const path = join(input, filename);
    if (!files.delete(filename) || !lstatSync(path).isFile()
        || createHash('sha256').update(readFileSync(path)).digest('hex') !== sha256) {
      throw new Error(`Missing or mismatched signed v3 asset for ${tag}`);
    }
    cli('verify', path, '--trusted-keys', trustedKeys);
  }
  if (files.size) throw new Error('Unexpected product signing inputs');
  buildProducts({ products: plan.bundles, input, output, key, trustedKeys, cli });
  writeFileSync(join(output, 'index.html'), productPage(plan), { flag: 'wx' });
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [, , action, input, key] = process.argv;
  const repository = process.env.GITHUB_REPOSITORY;
  const trustedKeys = 'market/trusted-publishers.json';
  const trusted = loadTrustedKeyBuffers(trustedKeys);
  const index = readFileSync('site/v3/index.json');
  verifyDetachedEd25519Signature(index, readFileSync('site/v3/index.json.sig'), trusted);
  // Never fall back to unpublished workspace versions on a release runner.
  const state = 'market/release-state.json';
  const releaseState = loadReleaseState(state);
  const doc = JSON.parse(index);
  const releases = publishedOfficialPlugins('plugins', state, 'market/release-plan.json',
    'market/host-compatibility.json', doc.release_policy);
  const plan = marketProducts({
    index: doc, releases, releaseState, families: readProductFamilies(process.cwd()), repository, trusted,
  });
  if (action === 'stage') {
    stageMembers(plan, input, ({ tag, filename }, dir) => {
      execFileSync('gh', ['release', 'download', tag, '--repo', repository, '--pattern', filename, '--dir', dir],
        { stdio: 'inherit', timeout: 120_000 });
    });
  } else if (action === 'publish' && key) {
    const cli = (...args) => execFileSync('./target/debug/agistack-plugin', ['plugin', ...args], { stdio: 'inherit' });
    publishProducts(plan, { input, output: 'site/products', key, trustedKeys, cli });
    console.log(`Prepared ${plan.products.length} products from ${releases.length} signed releases`);
  } else {
    throw new Error('Expected stage <input> or publish <input> <key>');
  }
}
