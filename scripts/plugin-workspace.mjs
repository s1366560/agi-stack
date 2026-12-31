// Check the declared Cargo graph, including renamed, optional and target-specific edges.
// Paths identify workspace owners independently of their public package names.
import { cargoMetadata } from './lib/cargo-metadata.mjs';
import { existsSync, readdirSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { loadWorkspaceInventory } from './plugin-governance/inventory.mjs';
import { FAMILY_TABLE } from './plugin-governance/products.mjs';

export { cargoMetadata };

export function checkPluginWorkspace(metadata) {
  const root = metadata.workspace_root;
  const relative = (dir) => path.relative(root, dir).split(path.sep).join('/');
  const packages = new Map(metadata.packages.map((pkg) =>
    [relative(path.dirname(pkg.manifest_path)), pkg]));
  const errors = new Set();
  const plugins = path.join(root, 'plugins');
  if (existsSync(plugins)) {
    for (const id of readdirSync(plugins)) {
      for (const kind of ['backend', 'contracts']) {
        const dir = `plugins/${id}/${kind}`;
        if (existsSync(path.join(root, dir, 'Cargo.toml')) && !packages.has(dir)) {
          errors.add(`${dir} must be a Cargo workspace member`);
        }
      }
    }
  }

  if (existsSync(path.join(root, FAMILY_TABLE))) {
    const { products, byId } = loadWorkspaceInventory(root);
    for (const product of products.filter(p => p.format === 'agibundle')) {
      for (const id of product.modules) {
        if (byId.get(id).kind !== 'wasm_module') continue;
        const dir = `plugins/${id}/backend`;
        if (!packages.get(dir)?.targets.some(target => target.crate_types.includes('cdylib'))) {
          errors.add(`${dir} must retain its own cdylib guest in ${product.archive}`);
        }
      }
    }
  }

  // Keep the module as the private code boundary, including within a bundle.
  for (const origin of packages.keys()) {
    if (!origin.startsWith('plugins/')) continue;
    const [, owner, kind] = origin.split('/');
    const seen = new Set([origin]);
    function visit(dir, chain) {
      for (const dep of packages.get(dir).dependencies) {
        // Cargo does not inherit dev-dependencies of dependencies.
        if (!dep.path || (dep.kind === 'dev' && dir !== origin)) continue;
        const target = relative(dep.path);
        const [area, plugin, part] = target.split('/');
        const privatePlugin = area === 'plugins' && part !== 'contracts'
          && (plugin !== owner || kind === 'contracts');
        const next = [...chain, target];
        if (privatePlugin || area === 'apps' || target === 'crates/plugins') {
          errors.add(`${next.join(' -> ')}: use public contracts or the scoped SDK`);
        } else if (!seen.has(target) && packages.has(target)) {
          seen.add(target);
          visit(target, next);
        }
      }
    }
    visit(origin, [origin]);
  }
  if (errors.size) throw new Error([...errors].join('\n'));
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  checkPluginWorkspace(cargoMetadata(process.cwd()));
}
