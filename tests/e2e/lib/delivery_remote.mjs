// An isolated publisher and a real DSH client in each host. Only the test
// origin changes after CLI publication. The signed archives never change.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { createReadStream, readFileSync, statSync } from 'node:fs';
import { createServer } from 'node:http';
import { basename, join } from 'node:path';
import { makeSigner } from '../../../scripts/plugin-governance/market-fixtures.mjs';
import {descriptor} from './delivery_patch.mjs';
import { waitUntil } from './env.mjs';

const api = '/api/v1/plugins';
const indexId = 'delivery-http';
const indexPath = '/v3/index.json';
const loopback = '127.0.0.1';

// The offline catalog and auto broker validate the built-in provider URL
// even with activation off. All live model calls go to the loopback fixture.
const deliveryHosts = [loopback,'api.deepseek.com'];
export async function allowDeliveryMarket({ host, auth }) {
  if (!auth) return;
  const path = '/api/v1/security/network-policy';
  const { policy, revision } = await host.json('GET', path, { auth });
  if (policy.allow_loopback && deliveryHosts.every(name=>policy.allowed_hosts.includes(name))) return;
  const updated = await host.json('PUT', path, { auth, json: { revision, policy: {
    ...policy, mode: 'custom', allow_loopback: true, allowed_hosts: deliveryHosts,
  } } });
  assert.deepEqual([...updated.policy.allowed_hosts].sort(),deliveryHosts);
}

async function publish(kit, lifecycle) {
  const files = new Map();
  const downloads = new Map();
  const fetched = new Map();
  const server = createServer((req, res) => {
    const asset = files.get(req.url);
    if (req.method !== 'GET' || !asset) return res.writeHead(404).end();
    fetched.set(req.url, (fetched.get(req.url) ?? 0) + 1);
    if (Buffer.isBuffer(asset)) return res.end(asset);
    res.writeHead(200, { 'Content-Length': statSync(asset).size });
    createReadStream(asset).on('error', err => res.destroy(err)).pipe(res);
  });
  await new Promise((resolve, reject) => server.once('error', reject).listen(0, loopback, resolve));
  lifecycle.after(() => new Promise(resolve => {
    server.close(resolve);
    server.closeAllConnections();
  }));
  const origin = 'http://' + loopback + ':' + server.address().port;
  // The production CLI requires HTTPS publication URLs. Sign the isolated
  // HTTP mirror with an ephemeral index key pinned by the test administrator.
  const signer = makeSigner();
  const source = join(kit.stage, 'v3/index.json');
  kit.cli('index-verify', source, '--trusted-keys', join(kit.stage, 'trusted.json'));
  const catalog = JSON.parse(readFileSync(source));
  for (const { id, versions } of catalog.packages) {
    for (const entry of versions) {
      const { version, sha256, signer_key_id: key } = entry;
      const name = id + '-' + version + '.agipkg';
      const path = '/packages/' + name;
      const file = join(kit.stage, 'published', name);
      assert.equal(basename(file), name);
      assert.equal(createHash('sha256').update(readFileSync(file)).digest('hex'), sha256);
      assert.ok(!files.has(path), name);
      downloads.set(name, { id, version, key, path, sha256, file });
      entry.download_url = origin + path;
    }
  }
  // The mirror starts with only baseline releases. Expose one candidate,
  // then withdraw it after rollback. The consumer cannot read unpublished bytes.
  function select(candidate) {
    const live = structuredClone(catalog);
    files.clear();
    for (const pkg of live.packages) {
      const base = descriptor(pkg.id.slice('agistack.'.length)).version;
      pkg.versions = pkg.versions.filter(row => {
        const item = downloads.get(pkg.id+'-'+row.version+'.agipkg');
        if (row.version!==base && item!==candidate) return false;
        files.set(item.path,item.file);
        return true;
      });
      assert.equal(pkg.versions.length,pkg.id===candidate?.id ? 2 : 1,pkg.id);
      pkg.version = pkg.id===candidate?.id ? candidate.version : base;
    }
    const bytes = Buffer.from(JSON.stringify(live));
    files.set(indexPath, bytes);
    files.set(indexPath + '.sig', signer.signBytes(bytes));
  }
  select();
  return { select, downloads, fetched, count: catalog.packages.length, index: {
    id: indexId, name: 'Delivery HTTP', kind: 'dsh_v1', public_key: signer.pubB64,
    url: origin + indexPath, enabled: true, priority: 1,
  } };
}

export async function connectDeliveryMarket(kit, lifecycle, replicas, synced) {
  const { index, count, fetched, downloads, select } = await publish(kit, lifecycle);
  const { host, auth } = replicas[0];
  for (const replica of replicas) await allowDeliveryMarket(replica);
  const indexes = api + '/market/indexes';
  await host.json('PUT', indexes, { auth, json: [index] });
  // Cloud's index listing reads desired state. Fetching uses each local
  // replica's applied configuration, which can still be one revision behind.
  if (synced) await synced();
  async function refresh(replica) {
    await waitUntil(async () => {
      const rows = await replica.host.json('GET', indexes, { auth: replica.auth });
      return rows.some(entry => entry.id === indexId);
    }, { label: 'signed delivery market registration', timeoutMs: 60000 });
    const rows = await replica.host.json('POST', indexes + '/refresh', {
      auth: replica.auth, json: { index_id: indexId },
    });
    const status = rows.find(row => row.id === indexId);
    assert.ok(status?.ok, status?.error);
    assert.equal(status.signature_verified, true);
    assert.equal(status.item_count, count);
  }
  for (const replica of replicas) await refresh(replica);
  for (const path of [indexPath, indexPath + '.sig']) assert.ok(fetched.get(path) >= replicas.length);

  let published;
  async function publishOne(file, targets) {
    const candidate = file && downloads.get(basename(file));
    if (file) assert.ok(candidate);
    const focus = candidate ?? published;
    assert.ok(focus,'withdraw requires a published candidate');
    const base = descriptor(focus.id.slice('agistack.'.length)).version;
    const expected = [base,...(candidate ? [candidate.version] : [])].sort();
    select(candidate);
    for (const replica of targets) {
      const before = fetched.get(indexPath);
      await refresh(replica);
      assert.ok(fetched.get(indexPath)>before,'refresh did not fetch new index');
      const {items}=await replica.host.json('GET',api+'/market/search?index_id='+indexId+'&page_size=100',
        {auth:replica.auth});
      const row=items.find(item=>item.id===focus.id);
      assert.ok(row,'missing refreshed market entry '+focus.id);
      assert.deepEqual(row.versions.map(v=>v.version).sort(),expected,focus.id);
      for (const v of row.versions) {
        assert.equal(v.sha256,downloads.get(focus.id+'-'+v.version+'.agipkg').sha256);
      }
    }
    published=candidate;
  }

  async function submit(file, update, client = host) {
    if (update) await publishOne(file, auth ? replicas : [{host:client}]);
    const post = (url, json) => client.json('POST', api + url, { auth, json });
    const item = downloads.get(basename(file));
    assert.ok(item, 'unpublished archive ' + basename(file));
    const { id, version, key, path, sha256 } = item;
    assert.equal(createHash('sha256').update(readFileSync(file)).digest('hex'), sha256, basename(file));
    const spec = id + '@' + version;
    const before = fetched.get(path) ?? 0;
    const preview = await post('/inspect', { spec });
    assert.equal(preview.trusted, true);
    assert.equal(preview.signer_key_id, key);
    assert.equal(preview.id, id);
    assert.equal(preview.version, version);
    assert.match(preview.package_sha256, /^[a-f0-9]{64}$/);
    assert.ok(fetched.get(path) > before, 'host did not download ' + spec);
    const expected_sha256 = preview.package_sha256;
    return update
      ? post('/' + id + '/update', { target_version: version, expected_sha256, approved_review: preview.update_review })
      : post('/install', { spec, expected_sha256, accept_risk: false });
  }
  return {
    refresh,
    withdraw: client => publishOne(null,auth ? replicas : [{host:client}]),
    install: (file, client) => submit(file, false, client),
    update: (file, client) => submit(file, true, client),
    assertDownloaded() {
      for (const { path } of downloads.values()) {
        assert.ok(fetched.get(path) >= 2, 'expected both inspection and installation over HTTP for ' + path);
      }
    },
  };
}
