// Build signed minimal packages for the Desktop and replicated dependency tests.
import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

export function publish(kit, id, version, {
  dependencies = [], provides = [], platforms = ['*'], multi_instance = false,
} = {}) {
  const dir = join(kit.stage, id + version);
  const market = join(kit.stage, 'published');
  const key = join(kit.stage, 'publisher.key');
  const trusted = join(kit.stage, 'trusted.json');
  const out = join(kit.stage, 'dist');
  const name = id + '-' + version + '.agipkg';
  mkdirSync(market, { recursive: true });
  mkdirSync(join(dir, 'locale'), { recursive: true });
  mkdirSync(join(dir, 'docs'));
  writeFileSync(join(dir, 'docs/DETAIL.md'), '# Dependency cycle fixture\n');
  for (const lang of ['en', 'zh-CN']) {
    writeFileSync(join(dir, 'locale', lang + '.json'), JSON.stringify({
      meta: { title: id, description: 'Dependency cycle fixture', detail: 'docs/DETAIL.md' }, ui: {},
    }));
  }
  writeFileSync(join(dir, 'agistack-plugin.json'), JSON.stringify({
    schema_version: '2.1', id, name: id, version, multi_instance, compatibility: { host_api: '^0.2.0', platforms },
    runtime: { kind: 'declarative', parallel: true },
    ui: { slots: [{ slot: 'settings.section', id: 'welcome', title: 'Welcome',
      description: 'This plugin is active.', renderer: 'declarative' }] },
    permissions: { required: ['ui:slot:settings.section'] },
    dependencies, provides,
  }));
  kit.cli('pack', dir, '--prebuilt', '--out-dir', out);
  kit.cli('sign', join(out, name), '--key', key);
  kit.cli('publish', join(out, name), '--target', 'dir://' + market, '--key', key);
  kit.cli('verify', join(market, name), '--trusted-keys', trusted);
  return join(market, name);
}
