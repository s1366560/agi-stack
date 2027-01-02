import {readFileSync} from 'node:fs';
import {join} from 'node:path';
import {parseToml} from '../../../scripts/plugin-governance/toml.mjs';

// The declarative envelope distributes already signed component archives.
export function buildAutomationRelease(kit, files, packages, targetVersion) {
  const {cli,stage}=kit;
  const envelope = 'agistack.automations';
  const version = targetVersion ?? parseToml(readFileSync(join('plugins',envelope,'agistack-plugin.toml'),'utf8')).version;
  cli('bundle-automations','--version',version,'--out-dir',packages,
    '--orchestration',files.get('agistack.orchestration'),'--workflows',files.get('agistack.workflows'));
  const bundleFile = join(packages,envelope+'-'+version+'.agipkg');
  cli('sign',bundleFile,'--key',join(stage,'publisher.key'));
  cli('verify',bundleFile,'--trusted-keys',join(stage,'trusted.json'));
  return bundleFile;
}
