// The runtime owns the partition. Product builds, seed selection and change
// reports consume the same table used by the Rust signer and registry.
import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import { AUTOMATIONS, COMPONENTS } from './automation-bundle.mjs';
import { parseSemver } from './semver.mjs';

export const FAMILY_TABLE = 'crates/runtime/src/families.rs';

export function readProductFamilies(root) {
  const source = readFileSync(join(root, FAMILY_TABLE), 'utf8');
  const literal = /^\s*pub const PLUGIN_FAMILIES\s*:[^=]+=\s*&(\[[^;]*\])\s*;/m.exec(source)?.[1];
  if (!literal) throw new Error(`Missing PLUGIN_FAMILIES array in ${FAMILY_TABLE}`);
  // Parse only nested string arrays. A Rust expression must fail closed.
  const groups = JSON.parse(literal.replaceAll('&[', '[').replace(/,\s*]/g, ']'));
  if (!Array.isArray(groups) || !groups.length) throw new Error('Empty PLUGIN_FAMILIES');
  return groups;
}

export function planProducts(modules, families) {
  const versions = new Map();
  for (const { id, version } of modules) {
    if (!/^agistack\.[a-z0-9][a-z0-9._-]*$/.test(id) || id.includes('..') || id.length > 128
        || parseSemver(version).raw !== version) {
      throw new Error(`Invalid official module: ${id}@${version}`);
    }
    if (versions.has(id)) throw new Error(`Duplicate module: ${id}`);
    versions.set(id, version);
  }
  const groups = new Map();
  for (const family of families) {
    if (!Array.isArray(family) || family.length < 2) throw new Error('Invalid plugin family');
    for (const id of family) {
      if (!versions.has(id)) throw new Error(`Missing member ${id} for product ${family[0]}`);
      if (groups.has(id)) throw new Error(`Duplicate product assignment for ${id}`);
      groups.set(id, family);
    }
  }
  const products = [];
  for (const id of [...versions.keys()].sort()) {
    const members = groups.get(id) ?? [id];
    if (id !== members[0]) continue;
    // Automations already contains its signed component archives.
    if (id === AUTOMATIONS && (members.length !== COMPONENTS.length + 1 ||
        COMPONENTS.some((component, index) => component !== members[index + 1]))) {
      throw new Error('Unexpected Automations component assignment');
    }
    const bundle = members.length > 1 && id !== AUTOMATIONS;
    products.push({
      id, modules: members,
      format: bundle ? 'agibundle' : 'agipkg',
      archive: bundle ? `${id}.agibundle` : `${id}-${versions.get(id)}.agipkg`,
    });
  }
  return products;
}

export function selectSeedProducts(products, ids) {
  const remaining = new Set(ids);
  const selected = products.filter(({ modules }) => {
    if (!modules.some(id => remaining.has(id))) return false;
    for (const id of modules) remaining.delete(id);
    return true;
  });
  if (remaining.size) throw new Error(`Unknown seed modules: ${[...remaining].join(', ')}`);
  return selected;
}

// The host verifies the archive signatures and every nested digest. Enforce
// the requested product set too, including no loose component alongside a root.
export function buildProducts({ products, input, output, key, trustedKeys, cli }) {
  cli('bundle', input, '--out-dir', output, '--key', key);
  const actual = new Set(readdirSync(output));
  for (const { archive } of products) {
    if (!actual.delete(archive)) throw new Error(`Missing product archive: ${archive}`);
    cli('verify', join(output, archive), '--trusted-keys', trustedKeys);
  }
  if (actual.size) throw new Error(`Unexpected product archives: ${[...actual].join(', ')}`);
}
