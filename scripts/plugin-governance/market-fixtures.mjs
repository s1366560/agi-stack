// Ephemeral signed releases and a local repository for lifecycle tests.
import { execFileSync } from 'node:child_process';
import { generateKeyPairSync, sign as cryptoSign } from 'node:crypto';
import { loadWorkspaceInventory } from './inventory.mjs';
import { computeKeyId } from './release-state.mjs';

export function makeSigner() {
  const { publicKey, privateKey } = generateKeyPairSync('ed25519');
  const spki = publicKey.export({ format: 'der', type: 'spki' });
  const rawPub = spki.subarray(spki.length - 32);
  const keyId = computeKeyId(rawPub);
  const pubB64 = rawPub.toString('base64');
  const signBytes = (payloadBytes) => Buffer.from(JSON.stringify({
    created_at_utc: '2026-12-25T07:00:00Z',
    key_id: keyId,
    public_key_ed25519: pubB64,
    signature: cryptoSign(null, payloadBytes, privateKey).toString('base64'),
  }));
  return { keyId, pubB64, rawPub, signBytes };
}

export function makeLiveV2(fx, keyId, overrides = {}) {
  const inv = loadWorkspaceInventory(fx.root);
  return {
    version: 2,
    schema_version: 2,
    title: 'Synthetic Market',
    generated_at: '2026-12-25T07:00:00Z',
    host_releases: [],
    packages: inv.allPlugins.map((plugin) => {
      const ov = overrides[plugin.id] ?? {};
      const versions = ov.versions ?? (plugin.origin === 'curated' ? [...plugin.exportedVersions].reverse() : [plugin.version]);
      return {
        id: plugin.id,
        version: ov.topVersion ?? versions[0],
        versions: versions.map((ver, idx) => ({
          version: ver,
          sha256: ov.sha256ByVer?.[ver] ?? ov.sha256 ?? (idx === 0 ? 'a'.repeat(64) : 'b'.repeat(64)),
          signer_key_id: keyId,
          published_at: ov.publishedAt ?? '2026-12-25T06:00:00Z',
          download_url: `https://github.com/s1366560/agi-stack/releases/download/${encodeURIComponent(`${plugin.id}@${ver}`)}/${plugin.id}-${ver}.agipkg`,
          prerelease: ver.includes('-'),
          contracts: {
            host_api: plugin.hostApiRange ?? '^0.2.0',
            schema_version: plugin.schemaVersion ?? '2.1',
          },
        })),
      };
    }),
  };
}

export function initGitRepo(root) {
  const git = (...args) => execFileSync('git', args, { cwd: root, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();
  git('init', '-q');
  git('config', 'user.email', 'test@example.com');
  git('config', 'user.name', 'Test');
  git('add', '.');
  git('commit', '-q', '-m', 'chore: initial bootstrap');
  return git;
}
