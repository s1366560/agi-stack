import assert from 'node:assert/strict';
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { checkK8sChart } from './check-k8s-chart.mjs';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

function cloneChartFixture(t) {
  const tmp = mkdtempSync(path.join(os.tmpdir(), 'agistack-k8s-chart-'));
  t.after(() => rmSync(tmp, { recursive: true, force: true }));
  cpSync(path.join(REPO_ROOT, 'charts'), path.join(tmp, 'charts'), { recursive: true });
  cpSync(path.join(REPO_ROOT, 'deploy'), path.join(tmp, 'deploy'), { recursive: true });
  cpSync(path.join(REPO_ROOT, 'Cargo.toml'), path.join(tmp, 'Cargo.toml'));
  for (const df of ['Dockerfile', 'Dockerfile.operator', 'Dockerfile.backup', 'Dockerfile.admin']) {
    cpSync(path.join(REPO_ROOT, df), path.join(tmp, df));
  }
  return tmp;
}

function write(root, rel, content) {
  const full = path.join(root, rel);
  mkdirSync(path.dirname(full), { recursive: true });
  writeFileSync(full, content);
}

test('accepts the real repository Helm chart, CRDs, and examples', () => {
  const result = checkK8sChart(REPO_ROOT);
  assert.equal(result.ok, true, result.failures.join('\n'));
  assert.deepEqual(result.failures, []);
});

test('rejects Chart.yaml appVersion mismatch against workspace Cargo.toml', (t) => {
  const root = cloneChartFixture(t);
  const chartPath = path.join(root, 'charts/agistack-operator/Chart.yaml');
  const original = readFileSync(chartPath, 'utf8');
  writeFileSync(chartPath, original.replace(/appVersion:\s*"[^"]+"/, 'appVersion: "9.9.9"'));

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('appVersion')));
});

test('rejects malformed values.schema.json', (t) => {
  const root = cloneChartFixture(t);
  write(root, 'charts/agistack-operator/values.schema.json', '{ not valid json');

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('values.schema.json')));
});

test('rejects missing CRD file in charts/agistack-operator/crds/', (t) => {
  const root = cloneChartFixture(t);
  rmSync(path.join(root, 'charts/agistack-operator/crds/agistackrestores.yaml'));

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('agistackrestores.yaml')));
});

test('rejects Ingress template exposing metrics port 9090', (t) => {
  const root = cloneChartFixture(t);
  write(
    root,
    'charts/agistack-operator/templates/ingress-bad.yaml',
    `apiVersion: networking.k8s.io/v1
kind: Ingress
metadata:
  name: leaked-metrics
spec:
  rules:
    - host: metrics.example.com
      http:
        paths:
          - path: /metrics
            pathType: Prefix
            backend:
              service:
                name: agistack
                port:
                  number: 9090
`,
  );

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('9090')));
});

test('rejects templates passing secrets on CLI arguments', (t) => {
  const root = cloneChartFixture(t);
  const deployPath = path.join(root, 'charts/agistack-operator/templates/deployment.yaml');
  const original = readFileSync(deployPath, 'utf8');
  writeFileSync(deployPath, `${original}\n            - "--database-url=postgres://u:p@host/db"\n`);

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('secret') || f.includes('--database-url')));
});

test('rejects unbalanced Go template delimiters', (t) => {
  const root = cloneChartFixture(t);
  const svcPath = path.join(root, 'charts/agistack-operator/templates/service.yaml');
  const original = readFileSync(svcPath, 'utf8');
  writeFileSync(svcPath, `${original}\n# {{ unclosed\n`);

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('unbalanced')));
});

test('rejects example manifests missing required CRD fields or wrong apiVersion', (t) => {
  const root = cloneChartFixture(t);
  write(
    root,
    'deploy/examples/backup-adhoc.yaml',
    `apiVersion: agistack.io/v1alpha1
kind: AgiStackBackup
metadata:
  name: broken-backup
spec:
  includeS3Artifacts: true
`,
  );

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('clusterRef')));
});

test('rejects non-root security regression in values.yaml', (t) => {
  const root = cloneChartFixture(t);
  const valuesPath = path.join(root, 'charts/agistack-operator/values.yaml');
  const original = readFileSync(valuesPath, 'utf8');
  writeFileSync(valuesPath, original.replace(/runAsNonRoot:\s*true/g, 'runAsNonRoot: false'));

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('runAsNonRoot')));
});

test('executes helm lint and template matrix when helm runner is provided', (t) => {
  const root = cloneChartFixture(t);
  const calls = [];
  const fakeHelm = (args) => {
    calls.push(args);
    if (args[0] === 'version') return { status: 0, stdout: 'v3.17.0', stderr: '' };
    if (args[0] === 'lint') return { status: 0, stdout: '1 chart(s) linted, 0 chart(s) failed', stderr: '' };
    if (args[0] === 'template') {
      const joined = args.join(' ');
      if (joined.includes('watchNamespace=tenant-a')) {
        return {
          status: 0,
          stdout: `---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: test-op-agistack-operator
  namespace: tenant-a
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: test-op-agistack-operator
  namespace: tenant-a
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: test-op-agistack-operator
spec:
  template:
    spec:
      containers:
        - name: operator
          args:
            - "run"
            - "--watch-namespace=tenant-a"
          securityContext:
            runAsNonRoot: true
            allowPrivilegeEscalation: false
          livenessProbe:
            httpGet:
              path: /healthz
          readinessProbe:
            httpGet:
              path: /readyz
`,
          stderr: '',
        };
      }
      if (joined.includes('replicaCount=2')) {
        return {
          status: 0,
          stdout: `---
apiVersion: policy/v1
kind: PodDisruptionBudget
metadata:
  name: test-op-agistack-operator
---
apiVersion: monitoring.coreos.com/v1
kind: ServiceMonitor
metadata:
  name: test-op-agistack-operator
---
apiVersion: monitoring.coreos.com/v1
kind: PrometheusRule
metadata:
  name: test-op-agistack-operator
spec:
  groups:
    - name: agistack.alerts
      rules:
        - alert: AgiStackHostDown
        - alert: AgiStackHostNotReady
        - alert: AgiStackHostHighHttp5xxRate
        - alert: AgiStackHostPgPoolExhausted
        - alert: AgiStackBackupStaleRpo
        - alert: AgiStackBackupFailed
        - alert: AgiStackClusterMaintenanceLockedTooLong
        - alert: AgiStackOperatorLeaseRenewErrors
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: test-op-agistack-operator
spec:
  replicas: 2
`,
          stderr: '',
        };
      }
      return {
        status: 0,
        stdout: `---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: test-op-agistack-operator
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: test-op-agistack-operator
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: test-op-agistack-operator-leader-election
  namespace: agistack-system
rules:
  - apiGroups: ["coordination.k8s.io"]
    resources: ["leases"]
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: test-op-agistack-operator
spec:
  template:
    spec:
      containers:
        - name: operator
          securityContext:
            runAsNonRoot: true
            allowPrivilegeEscalation: false
          livenessProbe:
            httpGet:
              path: /healthz
          readinessProbe:
            httpGet:
              path: /readyz
`,
        stderr: '',
      };
    }
    return { status: 1, stdout: '', stderr: 'unexpected helm command' };
  };

  const result = checkK8sChart(root, { execHelm: fakeHelm });
  assert.equal(result.ok, true, result.failures.join('\n'));
  assert.equal(result.helmExecuted, true);
  assert.ok(calls.some((c) => c[0] === 'lint'));
  assert.equal(calls.filter((c) => c[0] === 'template').length, 3);
});

test('rejects any secrets RBAC rule, batch/jobs delete, or namespaces RBAC rule', (t) => {
  const root = cloneChartFixture(t);
  const helpersPath = path.join(root, 'charts/agistack-operator/templates/_helpers.tpl');
  const original = readFileSync(helpersPath, 'utf8');
  writeFileSync(
    helpersPath,
    original.replace(
      '  resources:\n    - pods\n  verbs:\n    - list',
      '  resources:\n    - pods\n  verbs:\n    - list\n- apiGroups:\n    - ""\n  resources:\n    - secrets\n  verbs:\n    - get\n- apiGroups:\n    - ""\n  resources:\n    - namespaces\n  verbs:\n    - get',
    ).replace(
      '  resources:\n    - jobs\n  verbs:\n    - get\n    - list\n    - watch\n    - create',
      '  resources:\n    - jobs\n  verbs:\n    - get\n    - list\n    - watch\n    - create\n    - delete',
    ),
  );

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('secrets')), result.failures.join('\n'));
  assert.ok(result.failures.some((f) => f.includes('batch/jobs')), result.failures.join('\n'));
  assert.ok(result.failures.some((f) => f.includes('namespaces')), result.failures.join('\n'));
});

test('rejects excess RBAC verbs on deployments, jobs, pods, leases, or core events', (t) => {
  const root = cloneChartFixture(t);
  const helpersPath = path.join(root, 'charts/agistack-operator/templates/_helpers.tpl');
  const rbacPath = path.join(root, 'charts/agistack-operator/templates/rbac.yaml');
  writeFileSync(
    helpersPath,
    readFileSync(helpersPath, 'utf8').replace(
      '  resources:\n    - deployments\n  verbs:\n    - get\n    - list\n    - watch\n    - create\n    - patch',
      '  resources:\n    - deployments\n  verbs:\n    - get\n    - list\n    - watch\n    - create\n    - patch\n    - delete',
    ),
  );
  writeFileSync(
    rbacPath,
    readFileSync(rbacPath, 'utf8').replace(
      '    verbs:\n      - get\n      - update',
      '    verbs:\n      - get\n      - list\n      - watch\n      - update\n      - patch',
    ),
  );

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('apps/deployments')));
  assert.ok(result.failures.some((f) => f.includes('coordination.k8s.io/leases')));
});

test('rejects unscoped leases get/update without resourceNames or create combined with resourceNames', (t) => {
  const root = cloneChartFixture(t);
  const rbacPath = path.join(root, 'charts/agistack-operator/templates/rbac.yaml');
  const original = readFileSync(rbacPath, 'utf8');
  writeFileSync(
    rbacPath,
    original.replace(
      '    resourceNames:\n      - {{ .Values.leaderElection.leaseName | quote }}\n',
      '',
    ),
  );

  const unscopedResult = checkK8sChart(root, { runHelm: false });
  assert.equal(unscopedResult.ok, false);
  assert.ok(
    unscopedResult.failures.some((f) => f.includes('resourceNames')),
    unscopedResult.failures.join('\n'),
  );

  writeFileSync(
    rbacPath,
    original.replace(
      '    verbs:\n      - create',
      '    resourceNames:\n      - {{ .Values.leaderElection.leaseName | quote }}\n    verbs:\n      - create',
    ),
  );
  const createScopedResult = checkK8sChart(root, { runHelm: false });
  assert.equal(createScopedResult.ok, false);
  assert.ok(
    createScopedResult.failures.some((f) => f.includes("'create' verb must be in a separate rule")),
    createScopedResult.failures.join('\n'),
  );
});

test('rejects Chart.yaml kubeVersion below 1.29 or stale agi-demos URLs', (t) => {
  const root = cloneChartFixture(t);
  const chartPath = path.join(root, 'charts/agistack-operator/Chart.yaml');
  const original = readFileSync(chartPath, 'utf8');
  writeFileSync(
    chartPath,
    original
      .replace('kubeVersion: ">=1.29.0-0"', 'kubeVersion: ">=1.26.0-0"')
      .replaceAll('agi-stack', 'agi-demos'),
  );

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('kubeVersion')), result.failures.join('\n'));
  assert.ok(result.failures.some((f) => f.includes('agi-demos')), result.failures.join('\n'));
});

test('rejects AgiStack* examples using an invalid apiVersion', (t) => {
  const root = cloneChartFixture(t);
  const prodPath = path.join(root, 'deploy/examples/cluster-production.yaml');
  writeFileSync(
    prodPath,
    readFileSync(prodPath, 'utf8').replace('apiVersion: agistack.io/v1alpha1', 'apiVersion: agistack.io/v1beta1'),
  );
  const backupPath = path.join(root, 'deploy/examples/backup-adhoc.yaml');
  writeFileSync(
    backupPath,
    readFileSync(backupPath, 'utf8').replace('apiVersion: agistack.io/v1alpha1', 'apiVersion: example.com/v1'),
  );

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('cluster-production.yaml') && f.includes('agistack.io/v1beta1')));
  assert.ok(result.failures.some((f) => f.includes('backup-adhoc.yaml') && f.includes('example.com/v1')));
});

test('surfaces helm lint failures when helm runner returns non-zero', (t) => {
  const root = cloneChartFixture(t);
  const failingHelm = (args) => {
    if (args[0] === 'version') return { status: 0, stdout: 'v3.17.0', stderr: '' };
    if (args[0] === 'lint') return { status: 1, stdout: '', stderr: 'ERROR: broken template' };
    return { status: 1, stdout: '', stderr: 'render error' };
  };

  const result = checkK8sChart(root, { execHelm: failingHelm });
  assert.equal(result.ok, false);
  assert.equal(result.helmExecuted, true);
  assert.ok(result.failures.some((f) => f.includes('helm lint --strict failed')));
});

test('rejects pull-denied minio/mc image in dev-backing-services.yaml', (t) => {
  const root = cloneChartFixture(t);
  const devSvcPath = path.join(root, 'deploy/examples/dev-backing-services.yaml');
  const raw = readFileSync(devSvcPath, 'utf8');
  const idx = raw.lastIndexOf('image: pgsty/minio:latest');
  assert.ok(idx > 0, 'expected second pgsty/minio:latest in minio-init Job');
  writeFileSync(
    devSvcPath,
    `${raw.slice(0, idx)}image: minio/mc:RELEASE.2025-04-16T18-13-26Z${raw.slice(idx + 'image: pgsty/minio:latest'.length)}`,
  );

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('minio/mc')));
});

test('rejects AgiStackCluster examples downgrading bootstrapAdmin.role below superadmin', (t) => {
  const root = cloneChartFixture(t);
  const devPath = path.join(root, 'deploy/examples/cluster-dev.yaml');
  const raw = readFileSync(devPath, 'utf8');
  writeFileSync(devPath, raw.replace(/role:\s*superadmin/, 'role: admin'));

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('bootstrapAdmin.role')));
});

test('rejects Dockerfile.operator or Dockerfile.backup omitting a Cargo workspace member', (t) => {
  const root = cloneChartFixture(t);
  for (const df of ['Dockerfile.operator', 'Dockerfile.backup']) {
    const dfPath = path.join(root, df);
    const stripped = readFileSync(dfPath, 'utf8').replace(/^COPY apps\/plugin-host apps\/plugin-host\r?\n/m, '');
    writeFileSync(dfPath, stripped);
  }
  const cargoPath = path.join(root, 'Cargo.toml');
  const cargo = readFileSync(cargoPath, 'utf8');
  writeFileSync(
    cargoPath,
    cargo.replace('"apps/operator",', '"apps/operator",\n    "apps/synthetic-member",'),
  );

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(
    result.failures.some((f) => f.includes('Dockerfile.operator') && f.includes('apps/plugin-host')),
    result.failures.join('\n'),
  );
  assert.ok(
    result.failures.some((f) => f.includes('Dockerfile.backup') && f.includes('apps/plugin-host')),
    result.failures.join('\n'),
  );
  assert.ok(
    result.failures.some((f) => f.includes('Dockerfile:') && f.includes('apps/synthetic-member')),
    result.failures.join('\n'),
  );
});

test('rejects Dockerfile runtime CMD omitting --data-dir or --workspace under /var/lib/agistack', (t) => {
  const root = cloneChartFixture(t);
  const dfPath = path.join(root, 'Dockerfile');
  const raw = readFileSync(dfPath, 'utf8');
  writeFileSync(
    dfPath,
    raw.replace(
      /^CMD\s+.*$/m,
      'CMD ["--profile", "cloud", "--bind", "0.0.0.0:8000", "--web-dist", "/srv/agistack/web-dist"]',
    ),
  );

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('--data-dir')), result.failures.join('\n'));
  assert.ok(result.failures.some((f) => f.includes('--workspace')), result.failures.join('\n'));
});

test('rejects prometheusrule.yaml missing opt-in guard or any core production alert', (t) => {
  const root = cloneChartFixture(t);
  const prPath = path.join(root, 'charts/agistack-operator/templates/prometheusrule.yaml');
  const raw = readFileSync(prPath, 'utf8');
  writeFileSync(
    prPath,
    raw
      .replace('.Values.monitoring.prometheusRule.enabled', '.Values.alwaysOn')
      .replace('AgiStackBackupStaleRpo', 'AgiStackBackupRenamed'),
  );

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(
    result.failures.some((f) => f.includes('.Values.monitoring.prometheusRule.enabled')),
    result.failures.join('\n'),
  );
  assert.ok(
    result.failures.some((f) => f.includes('AgiStackBackupStaleRpo')),
    result.failures.join('\n'),
  );
});

test('rejects prometheusrule.yaml using clamp_min denominator or missing pg_pool_max / RPO > 0 guard', (t) => {
  const root = cloneChartFixture(t);
  const prPath = path.join(root, 'charts/agistack-operator/templates/prometheusrule.yaml');
  const raw = readFileSync(prPath, 'utf8');
  writeFileSync(
    prPath,
    raw
      .replace('agistack_pg_pool_max_connections', 'clamp_min(agistack_pg_pool_connections, 1)')
      .replace('and (agistack_backup_last_success_timestamp_seconds > 0)', ''),
  );

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(
    result.failures.some((f) => f.includes('agistack_pg_pool_max_connections')),
    result.failures.join('\n'),
  );
  assert.ok(
    result.failures.some((f) => f.includes('agistack_backup_last_success_timestamp_seconds > 0')),
    result.failures.join('\n'),
  );
  assert.ok(
    result.failures.some((f) => f.includes('clamp_min')),
    result.failures.join('\n'),
  );
});

test('rejects AgiStackCluster CRD missing spec.plugins.managementMode Dynamic/DeclarativeOnly enum', (t) => {
  const root = cloneChartFixture(t);
  const crdPath = path.join(root, 'charts/agistack-operator/crds/agistackclusters.yaml');
  const raw = readFileSync(crdPath, 'utf8');
  writeFileSync(
    crdPath,
    raw.replace(/managementMode:/g, 'removedManagementMode:').replace(/DeclarativeOnly/g, 'RemovedMode'),
  );

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(
    result.failures.some((f) => f.includes('managementMode')),
    result.failures.join('\n'),
  );
});

test('rejects forbidden privileged RBAC resources (daemonsets, statefulsets, configmaps, persistentvolumeclaims, nodes)', (t) => {
  for (const [group, resource] of [
    ['apps', 'daemonsets'],
    ['apps', 'statefulsets'],
    ['""', 'configmaps'],
    ['""', 'persistentvolumeclaims'],
    ['""', 'nodes'],
  ]) {
    const root = cloneChartFixture(t);
    const helpersPath = path.join(root, 'charts/agistack-operator/templates/_helpers.tpl');
    const original = readFileSync(helpersPath, 'utf8');
    writeFileSync(
      helpersPath,
      original.replace(
        '  resources:\n    - pods\n  verbs:\n    - list',
        `  resources:\n    - pods\n  verbs:\n    - list\n- apiGroups:\n    - ${group}\n  resources:\n    - ${resource}\n  verbs:\n    - get`,
      ),
    );

    const result = checkK8sChart(root, { runHelm: false });
    assert.equal(result.ok, false, `expected '${resource}' RBAC expansion to be rejected`);
    assert.ok(
      result.failures.some((f) => f.includes('forbidden resource') && f.includes(resource)),
      `expected explicit forbidden resource message for '${resource}', got:\n${result.failures.join('\n')}`,
    );
  }
});

test('rejects AgiStackCubeSandbox CRD missing Decision D-1 CEL rule or example enabling compute in OperatorManaged mode', (t) => {
  const root = cloneChartFixture(t);
  const crdPath = path.join(root, 'charts/agistack-operator/crds/agistackcubesandboxes.yaml');
  writeFileSync(
    crdPath,
    readFileSync(crdPath, 'utf8').replaceAll('computeEnabled', 'removedComputeFlag'),
  );
  const examplePath = path.join(root, 'deploy/examples/cubesandbox-stateless.yaml');
  writeFileSync(
    examplePath,
    readFileSync(examplePath, 'utf8').replace('computeEnabled: false', 'computeEnabled: true'),
  );

  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(
    result.failures.some((f) => f.includes('agistackcubesandboxes.yaml') && f.includes('Decision D-1')),
    result.failures.join('\n'),
  );
  assert.ok(
    result.failures.some((f) => f.includes('cubesandbox-stateless.yaml') && f.includes('Decision D-1')),
    result.failures.join('\n'),
  );
});

test('accepts single- or double-quoted externalApiUrl in External AgiStackCubeSandbox examples', (t) => {
  for (const quote of ['"', "'"]) {
    const root = cloneChartFixture(t);
    const extPath = path.join(root, 'deploy/examples/cubesandbox-external.yaml');
    writeFileSync(
      extPath,
      readFileSync(extPath, 'utf8').replace(
        'externalApiUrl: https://cubesandbox.internal.example.com',
        `externalApiUrl: ${quote}https://cubesandbox.internal.example.com${quote}`,
      ),
    );
    const result = checkK8sChart(root, { runHelm: false });
    assert.equal(result.ok, true, result.failures.join('\n'));
  }
});

test('rejects Dockerfile.admin omitting non-root USER 10001:10001, 9091/healthz, admin-web-dist, or hardcoding --metrics-bind in CMD', (t) => {
  const root = cloneChartFixture(t);
  const dfPath = path.join(root, 'Dockerfile.admin');
  writeFileSync(
    dfPath,
    readFileSync(dfPath, 'utf8')
      .replace(/^USER\s+10001:10001$/m, 'USER root')
      .replace('127.0.0.1:9091/healthz', '127.0.0.1:8080/healthz')
      .replaceAll('/srv/agistack/admin-web-dist', '/tmp/dist')
      .replace('CMD ["--web-dist"', 'CMD ["--metrics-bind", "0.0.0.0:9091", "--web-dist"'),
  );
  const result = checkK8sChart(root, { runHelm: false });
  assert.equal(result.ok, false);
  assert.ok(result.failures.some((f) => f.includes('USER 10001:10001')), result.failures.join('\n'));
  assert.ok(result.failures.some((f) => f.includes('127.0.0.1:9091/healthz')), result.failures.join('\n'));
  assert.ok(result.failures.some((f) => f.includes('/srv/agistack/admin-web-dist')), result.failures.join('\n'));
  assert.ok(result.failures.some((f) => f.includes('--metrics-bind')), result.failures.join('\n'));
});



