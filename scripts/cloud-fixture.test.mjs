import assert from 'node:assert/strict';
import test from 'node:test';
import { randomSecret } from '../tests/e2e/lib/env.mjs';
import { fixtureAdminPassword, pgFixture } from '../tests/e2e/lib/plan_pg.mjs';

test('the MinIO fixture clears all inherited S3 session token aliases', () => {
  const aliases = ['AGISTACK_S3_SESSION_TOKEN', 'S3_SESSION_TOKEN', 'AWS_SESSION_TOKEN'];
  const env = {
    TEST_DATABASE_URL: 'postgres://localhost/fixture',
    AGISTACK_MINIO_FIXTURE_ENDPOINT: 'http://127.0.0.1:9000',
    AGISTACK_MINIO_FIXTURE_ACCESS: randomSecret(8),
    AGISTACK_MINIO_FIXTURE_SECRET: randomSecret(),
    ...Object.fromEntries(aliases.map(name => [name, randomSecret()])),
  };
  const overrides = pgFixture(env);
  const effective = { ...env, ...overrides };
  for (const name of aliases) {
    assert.ok(effective[name] === undefined, name + ' must be removed from the child environment');
    assert.ok(env[name], 'the parent environment must be unchanged');
  }
  assert.ok(effective.AGISTACK_S3_ACCESS_KEY === env.AGISTACK_MINIO_FIXTURE_ACCESS);
  assert.ok(effective.AGISTACK_S3_SECRET_KEY === env.AGISTACK_MINIO_FIXTURE_SECRET);
});

test('only PostgreSQL workers in the same test run share the bootstrap password', () => {
  const env = { AGISTACK_E2E_PG_BOOTSTRAP: randomSecret() };
  const pg = { DATABASE_URL: 'postgres://localhost/fixture' };
  const shared = fixtureAdminPassword(pg, env);
  assert.ok(shared === fixtureAdminPassword(pg, env));
  assert.ok(shared !== fixtureAdminPassword(pg, {}));
  assert.ok(shared !== fixtureAdminPassword({}, env));
  assert.ok(fixtureAdminPassword({}, env) !== fixtureAdminPassword({}, env));
});
