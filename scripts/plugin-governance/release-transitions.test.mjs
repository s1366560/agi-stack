import assert from 'node:assert/strict';
import test from 'node:test';
import { checkCatalogReleases, checkReleaseDependencies } from './release-dependencies.mjs';

const x = 'capability:x', y = 'capability:y', z = 'capability:z';
const prior = '1.0.0', patch = '1.0.1';
const pkg = (provides, ...dependencies) => ({ provides, dependencies: dependencies.map(dep =>
  typeof dep === 'string' ? { target: dep } : dep) });

function verify(before, changes, blocker) {
  const packages = [...new Set([...Object.keys(before), ...Object.keys(changes)])].map(id => {
    const versions = before[id] ? [{ version: prior, ...before[id] }] : [];
    if (changes[id]) versions.unshift({ version: patch, ...changes[id] });
    return { id, versions, version: versions[0].version };
  });
  const state = { packages: Object.fromEntries(packages.filter(pkg => before[pkg.id]).map(({ id, versions }) => [id, {
    latest_stable_version: prior, exported_versions: [prior], dependency_metadata: { [prior]: versions.at(-1) },
  }])) };
  const added = packages.filter(p => changes[p.id]);
  const byId = new Map(packages.map(({ id, versions: [manifest] }) => [id, {
    id, manifest, dependencies: manifest.dependencies,
  }]));
  const items = packages.map(({ id }) => ({ plugin_id: id, action: changes[id] ? 'publish' : 'reuse' }));
  const versions = new Map(packages.map(p => [p.id, p.version]));
  const issues = checkReleaseDependencies({ byId }, versions, null, state, items);
  const publish = () => checkCatalogReleases({ packages }, added, state);
  if (blocker) {
    assert.match(issues.map(i => i.message).join(' '), blocker);
    assert.throws(publish, blocker);
  } else {
    assert.deepEqual(issues, []);
    publish();
  }
}

test('the entire closure must share a host, including archived and per-version platform constraints', () => {
  const before = {
    a: { ...pkg([x]), contracts: { platforms: ['cloud'] } },
    b: pkg([y], x),
    c: { ...pkg([]), compatibility: { platforms: ['desktop'] } },
  };
  const after = { c: { ...pkg([], y), platforms: ['desktop'] } };
  verify(before, after, /capability:y/);
  before.a.contracts.platforms = [' Web '];
  verify(before, after);
  before.a.contracts.platforms = ['linux'];
  before.c.compatibility.platforms = ['windows'];
  after.c.platforms = ['windows'];
  verify(before, after, /capability:y/);
  before.d = { ...pkg([x]), platforms: ['windows'] };
  verify(before, after);
});

test('only previously co-installable bindings constrain optional cycles and takeovers', () => {
  const before = { a: pkg([y]), b: pkg([x], y), c: pkg([x]), d: pkg([y]) };
  const next = { a: pkg([y], { target: x, optional: true }) };
  verify(before, next, /circular/);
  verify(before, { a: pkg([y, x]) }, /conflicting/);
  // Old A and B were already exclusive, even though a path connects them.
  before.a.provides.push(z);
  before.b.provides.push(z);
  next.a.provides.push(z);
  verify(before, next);
  // An independent C without that old conflict can still be active.
  verify(before, { a: pkg([y, z, x]) }, /conflicting/);
  before.c.provides.push(z);
  verify(before, { a: pkg([y, z, x]) });
});

test('exclusive handoffs and transient optional cycles require a valid serial path', () => {
  const before = { a: pkg([x]), b: pkg([y]) };
  verify(before, { a: pkg([y]), b: pkg([x]) }, /conflicting/);
  verify(before, { a: pkg([x, y]), b: pkg([]) });
  before.a.dependencies.push({ target: y, optional: true });
  verify(before, { a: pkg([y]), b: pkg([x]) }, /conflicting/);
  verify(before, { a: pkg([x]), b: pkg([y], { target: x, optional: true }) });
});

test('an alternative never masks a bound provider but unreachable consumers impose no constraints', () => {
  const before = { a: pkg([x]), b: pkg([x]), c: pkg([], x, 'a') };
  verify(before, { a: pkg([]) }, /capability:x/);
  before.c.dependencies[1].target = 'b';
  verify(before, { a: pkg([]) });
  before.a.platforms = ['desktop'];
  before.c.platforms = ['cloud'];
  before.c.dependencies.pop();
  verify(before, { a: { ...pkg([]), platforms: ['desktop'] } });
});

test('mutually exclusive optional providers never create a reachable cycle', () => {
  const before = { a: pkg([y, z]), b: pkg([x, z], y), d: pkg([y]) };
  verify(before, { a: pkg([y, z], { target: x, optional: true }) });
});

test('a changed provider must remain supported wherever an installed caller could use it', () => {
  const before = { a: pkg([x]), b: { ...pkg([], x), platforms: ['desktop'] }, c: pkg([x]) };
  verify(before, { a: { ...pkg([x]), platforms: ['cloud'] } }, /no longer supports/);
});

test('unknown platform constraints cannot certify an installable package', () => {
  verify({ a: pkg([]) }, { a: { ...pkg([]), platforms: ['unknown'] } }, /supported host platform/);
});

test('a prerequisite may be prepared but cannot silently move an installed binding', () => {
  const before = { a: pkg([x]), c: pkg([], x) };
  const added = { b: pkg([x]) };
  verify(before, { ...added, a: pkg([]) }, /capability:x/);
  verify(before, { ...added, c: pkg([], x) });
  verify(before, { b: pkg([y]), c: pkg([], x, y) });
});
