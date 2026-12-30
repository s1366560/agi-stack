import { existsSync, readdirSync, readFileSync } from 'node:fs';
import path from 'node:path';

export const EXAMPLES_REL = 'deploy/examples';

export const REQUIRED_EXAMPLES = [
  'cluster-production.yaml',
  'dev-backing-services.yaml',
  'cluster-dev.yaml',
  'backup-adhoc.yaml',
  'restore.yaml',
  'admin-portal.yaml',
  'cubesandbox-external.yaml',
  'cubesandbox-stateless.yaml',
];

export const AGISTACK_CRD_KINDS = new Set([
  'AgiStackCluster',
  'AgiStackBackup',
  'AgiStackRestore',
  'AgiStackAdminPortal',
  'AgiStackCubeSandbox',
]);

export function checkExamples(
  repoRoot,
  failures,
  { forbiddenSecretArgRe, splitYamlDocuments, stripYamlComments, checkNoIngressMetricsLeak },
) {
  const examplesDir = path.join(repoRoot, EXAMPLES_REL);
  if (!existsSync(examplesDir)) {
    failures.push(`${EXAMPLES_REL}: directory is missing`);
    return;
  }

  for (const required of REQUIRED_EXAMPLES) {
    if (!existsSync(path.join(examplesDir, required))) {
      failures.push(`${EXAMPLES_REL}/${required}: required example manifest is missing`);
    }
  }

  const files = readdirSync(examplesDir).filter((f) => /\.(ya?ml)$/.test(f)).sort();
  for (const file of files) {
    const rel = `${EXAMPLES_REL}/${file}`;
    const raw = readFileSync(path.join(examplesDir, file), 'utf8');
    if (forbiddenSecretArgRe.test(raw)) {
      failures.push(`${rel}: forbidden secret CLI argument detected`);
    }
    const docs = splitYamlDocuments(raw);
    if (docs.length === 0) {
      failures.push(`${rel}: contains no YAML documents`);
      continue;
    }

    docs.forEach((doc, idx) => {
      const label = `${rel}#${idx + 1}`;
      const apiVersion = doc.match(/^apiVersion:\s*([^\s#]+)/m)?.[1];
      const kind = doc.match(/^kind:\s*([^\s#]+)/m)?.[1];
      if (!apiVersion) failures.push(`${label}: missing apiVersion`);
      if (!kind) failures.push(`${label}: missing kind`);
      if (!/^metadata:\s*\n(?:[ \t]+.*\n)*?[ \t]+name:\s*\S+/m.test(doc)) {
        failures.push(`${label}: missing metadata.name`);
      }
      checkNoIngressMetricsLeak(label, doc, failures);

      const isAgiStackKind = kind ? AGISTACK_CRD_KINDS.has(kind) : false;
      const isAgiStackGroup = typeof apiVersion === 'string' && apiVersion.startsWith('agistack.io/');
      if (isAgiStackKind || isAgiStackGroup) {
        if (apiVersion !== 'agistack.io/v1alpha1') {
          failures.push(
            `${label}: invalid apiVersion '${apiVersion ?? '<missing>'}' for kind '${kind ?? '<missing>'}' (expected 'agistack.io/v1alpha1')`,
          );
        } else if (kind === 'AgiStackCluster') {
          for (const field of [
            'image:',
            'auth:',
            'secretKeyRef:',
            'vaultMasterKeyRef:',
            'storage:',
            'postgres:',
            'urlSecretRef:',
            's3:',
            'bucket:',
            'credentialsSecretRef:',
          ]) {
            if (!doc.includes(field)) {
              failures.push(`${label}: AgiStackCluster missing required field '${field.slice(0, -1)}'`);
            }
          }
          const bootstrapBlock = doc.match(/^[ \t]+bootstrapAdmin:\s*\n((?:[ \t]+.*\n?)*)/m)?.[1];
          if (bootstrapBlock) {
            const roleMatch = bootstrapBlock.match(/^[ \t]+role:\s*['"]?([^\s'"#]+)['"]?/m);
            if (roleMatch && roleMatch[1].toLowerCase() !== 'superadmin') {
              failures.push(
                `${label}: bootstrapAdmin.role must be 'superadmin' (or omitted to use host default), got '${roleMatch[1]}'`,
              );
            }
          }
        } else if (kind === 'AgiStackBackup') {
          if (!/\bclusterRef:\s*\S+/.test(doc)) {
            failures.push(`${label}: AgiStackBackup missing required spec.clusterRef`);
          }
        } else if (kind === 'AgiStackRestore') {
          if (!/\bclusterRef:\s*\S+/.test(doc)) {
            failures.push(`${label}: AgiStackRestore missing required spec.clusterRef`);
          }
          if (!/\bbackupRef:\s*\S+/.test(doc) && !/\bexternalSource:\s*/.test(doc)) {
            failures.push(`${label}: AgiStackRestore must specify backupRef or externalSource`);
          }
        } else if (kind === 'AgiStackAdminPortal') {
          for (const field of ['image:', 'auth:', 'secretKeyRef:', 'database:', 'urlSecretRef:']) {
            if (!doc.includes(field)) {
              failures.push(`${label}: AgiStackAdminPortal missing required field '${field.slice(0, -1)}'`);
            }
          }
          if (/^[ \t]+serviceAccountName:\s*['"]?default['"]?\s*$/m.test(doc)) {
            failures.push(`${label}: AgiStackAdminPortal must not bind the default ServiceAccount`);
          }
        } else if (kind === 'AgiStackCubeSandbox') {
          if (!/\bdomain:\s*\S+/.test(doc)) {
            failures.push(`${label}: AgiStackCubeSandbox missing required spec.domain`);
          }
          const mode = doc.match(/^[ \t]+mode:\s*['"]?([^\s'"#]+)['"]?/m)?.[1] ?? 'External';
          const computeEnabled = /^[ \t]+computeEnabled:\s*true\b/m.test(doc);
          if (mode === 'OperatorManaged' && computeEnabled) {
            failures.push(
              `${label}: AgiStackCubeSandbox violates Decision D-1 (mode: OperatorManaged with computeEnabled: true is forbidden)`,
            );
          }
          if (mode === 'External' && !/\bexternalApiUrl:\s*['"]?https?:\/\//.test(doc)) {
            failures.push(`${label}: AgiStackCubeSandbox External mode requires spec.externalApiUrl`);
          }
          if (mode === 'OperatorManaged') {
            for (const field of ['controlPlaneImages:', 'api:', 'master:', 'proxy:']) {
              if (!doc.includes(field)) {
                failures.push(
                  `${label}: AgiStackCubeSandbox OperatorManaged mode missing '${field.slice(0, -1)}'`,
                );
              }
            }
          }
        } else {
          failures.push(`${label}: unexpected agistack.io/v1alpha1 kind '${kind}'`);
        }
      }
    });
  }

  const devSvcRel = `${EXAMPLES_REL}/dev-backing-services.yaml`;
  if (existsSync(path.join(repoRoot, devSvcRel))) {
    const devRaw = readFileSync(path.join(repoRoot, devSvcRel), 'utf8');
    if (!/NOT FOR PRODUCTION/i.test(devRaw)) {
      failures.push(`${devSvcRel}: must clearly mark resources as development-only / NOT FOR PRODUCTION`);
    }
    for (const secretName of ['agistack-dev-auth', 'agistack-dev-postgres', 'agistack-dev-s3']) {
      if (!devRaw.includes(`name: ${secretName}`)) {
        failures.push(`${devSvcRel}: missing expected dev Secret '${secretName}'`);
      }
    }
    const devActive = stripYamlComments(devRaw);
    if (/\bimage:\s*['"]?(?:docker\.io\/)?minio\/mc(?::|@|['"]|\s|$)/m.test(devActive)) {
      failures.push(
        `${devSvcRel}: must not reference pull-denied 'minio/mc' image; reuse the MinIO server image bundled mc binary`,
      );
    }
    const minioImages = [...devActive.matchAll(/^[ \t]*image:\s*['"]?([^\s'"]+)['"]?/gm)]
      .map((m) => m[1])
      .filter((img) => img.includes('minio'));
    if (minioImages.length < 2 || new Set(minioImages).size !== 1) {
      failures.push(
        `${devSvcRel}: expected MinIO Deployment and bucket-init Job to share the same MinIO image (found: ${minioImages.join(', ') || 'none'})`,
      );
    }
  }
}
