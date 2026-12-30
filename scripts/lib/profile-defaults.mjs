import { readFileSync } from 'node:fs';
import { join } from 'node:path';

// Read the simple block sequence used by the embedded profile files.
// Fail visibly on a format change instead of silently missing offline seeds.
export function profileDefaults(root, profile) {
  const path = join(root, 'profiles', profile + '.yaml');
  const lines = readFileSync(path, 'utf8').split(/\r?\n/).map(line => line.replace(/\s*#.*$/, '').trimEnd());
  const start = lines.indexOf('default_plugins:');
  if (start < 0) throw new Error('Missing default_plugins sequence in ' + path);
  const ids = [];
  for (const line of lines.slice(start + 1)) {
    if (!line) continue;
    if (!line.startsWith(' ')) break;
    const item = /^ +- +([a-zA-Z0-9][a-zA-Z0-9._-]*)$/.exec(line);
    if (!item) throw new Error('Invalid default_plugins sequence in ' + path);
    ids.push(item[1]);
  }
  if (!ids.length) throw new Error('Empty default_plugins sequence in ' + path);
  return ids;
}

// ACP uses headless.yaml. Keep the optional plan panel available offline.
export function seedPluginIds(root) {
  const defaults = ['cloud', 'desktop', 'headless'].flatMap(profile => profileDefaults(root, profile));
  return [...new Set([...defaults, 'agistack.plan-todo'])];
}
