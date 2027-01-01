// Pack a temporary target variant via the same checks and signer as a release.
import {cpSync, mkdirSync, readFileSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {REPO_ROOT} from './env.mjs';

export function packageProgram(kit, id, version, script, edit = text => text) {
  const os = {darwin:'macos', win32:'windows'}[process.platform] ?? process.platform;
  const arch = {arm64:'aarch64', x64:'x86_64'}[process.arch] ?? process.arch;
  const source = join(kit.stage, id + '-' + version);
  cpSync(join(REPO_ROOT, 'plugins', 'agistack.' + id), source, {recursive:true});
  const manifest = join(source,'agistack-plugin.toml');
  const updated = readFileSync(manifest,'utf8').replace(/^version = ".*"$/m, 'version = "' + version + '"');
  writeFileSync(manifest, edit(updated));
  if (script !== null) {
    const target = join(source, 'programs', os + '-' + arch);
    mkdirSync(target,{recursive:true});
    const suffix = os === 'windows' ? '.exe' : '';
    writeFileSync(join(target,'agistack-' + id + '-mcp' + suffix), script, {mode:0o700});
  }
  return kit.pack(id,source);
}

// Freeze the pre-profile launch contract for fixtures that intentionally sign
// an arbitrary recording peer or exercise old argument bindings. New desktop
// packages are never given the v2 launcher fields.
export function legacyProgramManifest(text) {
  const profile = /^desktop_profile = "(browser|lsp)"$/m.exec(text)?.[1];
  if (!profile) throw Error('Expected a desktop program profile');
  const bindings = profile === 'browser' ? `
[[runtime.mcp_servers.args_from_settings]]
flag = "--bridge-url"
setting = "bridge_url"
default = "ws://127.0.0.1:9229/api/v1/browser-bridge/ws"

[runtime.mcp_servers.env_from_settings.AGISTACK_BROWSER_BRIDGE_URL]
setting = "bridge_url"
default = "ws://127.0.0.1:9229/api/v1/browser-bridge/ws"
` : `
[[runtime.mcp_servers.args_from_settings]]
flag = "--command"
setting = "command"

[[runtime.mcp_servers.args_from_settings]]
flag = "--language"
setting = "language"
`;
  return text
    .replace(/^schema_version = "3.0"$/m, 'schema_version = "2.1"')
    .replace(/^required_capabilities = .*?^\[runtime\]/ms, '[runtime]')
    .replace(/^desktop_profile = .*$/m, 'sidecar_setting = "sidecar_bin"')
    .replace('[runtime.limits]', bindings + '\n[runtime.limits]');
}
