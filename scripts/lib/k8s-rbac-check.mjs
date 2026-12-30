export const EXPECTED_MINIMAL_RBAC = new Map([
  ['agistack.io|agistackclusters', ['get', 'list', 'watch']],
  ['agistack.io|agistackrestores', ['get', 'list', 'watch']],
  ['agistack.io|agistackadminportals', ['get', 'list', 'watch']],
  ['agistack.io|agistackcubesandboxes', ['get', 'list', 'watch']],
  ['agistack.io|agistackbackups', ['create', 'delete', 'get', 'list', 'patch', 'watch']],
  ['agistack.io|agistackclusters/status', ['get', 'patch', 'update']],
  ['agistack.io|agistackbackups/status', ['get', 'patch', 'update']],
  ['agistack.io|agistackrestores/status', ['get', 'patch', 'update']],
  ['agistack.io|agistackadminportals/status', ['get', 'patch', 'update']],
  ['agistack.io|agistackcubesandboxes/status', ['get', 'patch', 'update']],
  ['agistack.io|agistackclusters/finalizers', ['update']],
  ['agistack.io|agistackbackups/finalizers', ['update']],
  ['agistack.io|agistackrestores/finalizers', ['update']],
  ['agistack.io|agistackadminportals/finalizers', ['update']],
  ['agistack.io|agistackcubesandboxes/finalizers', ['update']],
  ['apps|deployments', ['create', 'get', 'list', 'patch', 'watch']],
  ['|services', ['create', 'get', 'list', 'patch', 'watch']],
  ['|pods', ['list']],
  ['events.k8s.io|events', ['create', 'patch']],
  ['batch|jobs', ['create', 'get', 'list', 'watch']],
  ['networking.k8s.io|ingresses', ['create', 'delete', 'get', 'list', 'patch', 'watch']],
  ['networking.k8s.io|networkpolicies', ['create', 'delete', 'get', 'list', 'patch', 'watch']],
  ['autoscaling|horizontalpodautoscalers', ['create', 'delete', 'get', 'list', 'patch', 'watch']],
  ['policy|poddisruptionbudgets', ['create', 'delete', 'get', 'list', 'patch', 'watch']],
  ['monitoring.coreos.com|servicemonitors', ['create', 'delete', 'get', 'patch']],
  ['coordination.k8s.io|leases', ['create', 'get', 'update']],
]);

export const FORBIDDEN_RBAC_RESOURCES = new Set([
  'secrets',
  'daemonsets',
  'statefulsets',
  'configmaps',
  'persistentvolumeclaims',
  'nodes',
]);

export function parseRbacRules(content) {
  const rules = [];
  let current = null;
  let section = null;
  for (const rawLine of content.split(/\r?\n/)) {
    const trimmed = rawLine.trim();
    if (!trimmed || trimmed.startsWith('#') || trimmed.startsWith('{{')) continue;
    if (trimmed === '---') {
      current = null;
      section = null;
      continue;
    }
    if (/^-\s*apiGroups:\s*$/.test(trimmed)) {
      current = { apiGroups: [], resources: [], resourceNames: [], verbs: [] };
      rules.push(current);
      section = 'apiGroups';
      continue;
    }
    if (!current) continue;
    if (/^resources:\s*$/.test(trimmed)) {
      section = 'resources';
      continue;
    }
    if (/^resourceNames:\s*$/.test(trimmed)) {
      section = 'resourceNames';
      continue;
    }
    if (/^verbs:\s*$/.test(trimmed)) {
      section = 'verbs';
      continue;
    }
    if (/^[a-zA-Z0-9_-]+:\s*/.test(trimmed)) {
      current = null;
      section = null;
      continue;
    }
    const item = trimmed.match(/^-\s+(?:"([^"]*)"|'([^']*)'|(\{\{[^}]*\}\})|([^\s#]+))/);
    if (item && section) {
      const value = item[1] ?? item[2] ?? item[3] ?? item[4] ?? '';
      current[section].push(value);
    }
  }
  return rules;
}

export function checkRbacRules(rel, content, failures) {
  if (/^\s*-\s*['"]?\*['"]?\s*$/m.test(content)) {
    failures.push(`${rel}: RBAC must not grant wildcard '*' resources or verbs`);
  }
  const rules = parseRbacRules(content);
  const actual = new Map();
  for (const rule of rules) {
    for (const group of rule.apiGroups) {
      for (const resource of rule.resources) {
        const key = `${group}|${resource}`;
        if (!actual.has(key)) actual.set(key, new Set());
        for (const verb of rule.verbs) actual.get(key).add(verb);
      }
    }
  }
  if (actual.has('|events')) {
    failures.push(`${rel}: unused core ""/events RBAC rule must be removed (use events.k8s.io/events)`);
  }
  for (const [key, verbs] of actual.entries()) {
    const resourceName = key.split('|')[1]?.split('/')[0] ?? '';
    if (FORBIDDEN_RBAC_RESOURCES.has(resourceName)) {
      failures.push(
        `${rel}: operator RBAC must NEVER grant any verb on forbidden resource '${resourceName}' (found [${[...verbs].sort().join(', ')}]); Decision D-1 preserves zero-privilege stateless RBAC`,
      );
    }
  }
  for (const [key, expectedVerbs] of EXPECTED_MINIMAL_RBAC.entries()) {
    const foundSet = actual.get(key);
    const label = key.replace('|', '/') || key;
    if (!foundSet) {
      failures.push(`${rel}: missing required minimal RBAC rule for '${label}'`);
      continue;
    }
    const found = [...foundSet].sort();
    if (JSON.stringify(found) !== JSON.stringify(expectedVerbs)) {
      failures.push(
        `${rel}: RBAC for '${label}' must grant strictly [${expectedVerbs.join(', ')}], found [${found.join(', ')}]`,
      );
    }
  }
  for (const key of actual.keys()) {
    const resourceName = key.split('|')[1]?.split('/')[0] ?? '';
    if (!EXPECTED_MINIMAL_RBAC.has(key) && key !== '|events' && !FORBIDDEN_RBAC_RESOURCES.has(resourceName)) {
      failures.push(`${rel}: unexpected extra RBAC resource '${key.replace('|', '/')}'`);
    }
  }

  const leaseRules = rules.filter(
    (rule) => rule.apiGroups.includes('coordination.k8s.io') && rule.resources.includes('leases'),
  );
  for (const rule of leaseRules) {
    const hasNamedVerbs = rule.verbs.some((verb) => verb === 'get' || verb === 'update');
    const hasCreate = rule.verbs.includes('create');
    if (hasNamedVerbs && rule.resourceNames.length === 0) {
      failures.push(
        `${rel}: coordination.k8s.io/leases rule with verbs [${rule.verbs.join(', ')}] must scope access via resourceNames`,
      );
    }
    if (hasCreate && rule.resourceNames.length > 0) {
      failures.push(
        `${rel}: coordination.k8s.io/leases 'create' verb must be in a separate rule without resourceNames`,
      );
    }
  }
}
