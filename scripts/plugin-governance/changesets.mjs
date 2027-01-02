// Conflict-free .changesets/*.json loader and strict schema v1 validator.
import { createHash } from 'node:crypto';
import { existsSync, readdirSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { AUTOMATIONS, COMPONENTS } from './automation-bundle.mjs';
import { BUMP_LEVELS, PRERELEASE_TAGS } from './semver.mjs';

const VALID_ID_RE = /^[a-z0-9][a-z0-9._-]{0,127}$/;
const TARGET_LEVELS = new Set(['patch', 'minor', 'major']);

function releaseGroup(value, file) {
  if (value == null) return null;
  if (typeof value !== 'string' || !VALID_ID_RE.test(value)) {
    throw new Error(`${file}: invalid release_group '${String(value)}'`);
  }
  return value;
}

// Keep the original author fields and order, including future optional fields.
// Called both by planning and by the transaction before replacing a mixed file.
export function remainingChangeset(doc, deferredIds) {
  const changes = doc.changes.filter((c) => deferredIds.has(c.plugin_id));
  return `${JSON.stringify({ ...doc, changes }, null, 2)}\n`;
}

function validateEntry(entry, file, knownPluginIds) {
  if (!entry || typeof entry !== 'object' || Array.isArray(entry)) {
    throw new Error(`${file}: each change entry must be a JSON object`);
  }
  const pluginId = entry.plugin_id;
  if (typeof pluginId !== 'string' || !VALID_ID_RE.test(pluginId)) {
    throw new Error(`${file}: invalid plugin_id '${String(pluginId)}'`);
  }
  const initial = entry.initial === true;
  if (!initial && knownPluginIds && !knownPluginIds.has(pluginId)) {
    throw new Error(`${file}: unknown plugin_id '${pluginId}' (set initial: true for a brand-new plugin)`);
  }
  const bump = entry.bump;
  if (!BUMP_LEVELS.includes(bump)) {
    throw new Error(`${file}: invalid bump '${String(bump)}' for ${pluginId}`);
  }
  const prereleaseTag = entry.prerelease_tag ?? null;
  if (bump === 'prerelease') {
    if (!PRERELEASE_TAGS.includes(prereleaseTag)) {
      throw new Error(`${file}: prerelease bump for ${pluginId} requires prerelease_tag in [${PRERELEASE_TAGS.join(', ')}]`);
    }
  } else if (prereleaseTag !== null) {
    throw new Error(`${file}: prerelease_tag is only allowed when bump is 'prerelease' (${pluginId})`);
  }
  const targetLevel = entry.target_level ?? 'patch';
  if (!TARGET_LEVELS.has(targetLevel)) {
    throw new Error(`${file}: invalid target_level '${String(targetLevel)}' for ${pluginId}`);
  }
  return {
    plugin_id: pluginId,
    bump,
    prerelease_tag: prereleaseTag,
    target_level: targetLevel,
    initial,
    revert_of: typeof entry.revert_of === 'string' && entry.revert_of.trim() ? entry.revert_of.trim() : null,
    reason: typeof entry.reason === 'string' ? entry.reason.trim() : '',
  };
}

export function loadChangesets(repoRoot, { changesetsDir = '.changesets', knownPluginIds = null } = {}) {
  const dir = path.join(path.resolve(repoRoot), changesetsDir);
  if (!existsSync(dir)) {
    return { files: [], byPlugin: new Map(), errors: [] };
  }
  const entries = readdirSync(dir, { withFileTypes: true })
    .filter((d) => d.isFile() && d.name.endsWith('.json'))
    .map((d) => d.name)
    .sort();

  const files = [];
  const byPlugin = new Map();
  const seenIds = new Set();

  for (const name of entries) {
    const rel = `${changesetsDir}/${name}`;
    const raw = readFileSync(path.join(dir, name), 'utf8');
    const doc = JSON.parse(raw);
    if (!doc || typeof doc !== 'object' || Array.isArray(doc)) {
      throw new Error(`${rel}: changeset root must be a JSON object`);
    }
    if (doc.schema_version !== 1) {
      throw new Error(`${rel}: unsupported schema_version '${String(doc.schema_version)}' (expected 1)`);
    }
    if (typeof doc.id !== 'string' || !VALID_ID_RE.test(doc.id)) {
      throw new Error(`${rel}: invalid changeset id '${String(doc.id)}'`);
    }
    if (seenIds.has(doc.id)) {
      throw new Error(`${rel}: duplicate changeset id '${doc.id}'`);
    }
    seenIds.add(doc.id);
    if (typeof doc.summary !== 'string' || !doc.summary.trim()) {
      throw new Error(`${rel}: changeset summary must be non-empty`);
    }
    if (!Array.isArray(doc.changes) || doc.changes.length === 0) {
      throw new Error(`${rel}: changeset must declare at least one change entry`);
    }

    const group = releaseGroup(doc.release_group, rel);
    const changes = doc.changes.map((c) => {
      const change = validateEntry(c, rel, knownPluginIds);
      const individual = releaseGroup(c.release_group, rel);
      if (group && individual && group !== individual) {
        throw new Error(`${rel}: release_group '${individual}' conflicts with file group '${group}'`);
      }
      return { ...change, release_group: individual ?? group };
    });
    const sha256 = createHash('sha256').update(raw).digest('hex');
    const record = {
      file: rel,
      id: doc.id,
      summary: doc.summary.trim(),
      sha256,
      changes,
      document: doc,
    };
    files.push(record);

    for (const change of changes) {
      if (!byPlugin.has(change.plugin_id)) byPlugin.set(change.plugin_id, []);
      byPlugin.get(change.plugin_id).push({
        changeset_id: record.id,
        file: rel,
        summary: record.summary,
        ...change,
      });
    }
  }

  return { files, byPlugin, errors: [] };
}

export function isDeferred(item) {
  return item?.action === 'deferred_waiting_for_client' || item?.action === 'deferred_not_selected';
}

// One plugin is the smallest unit of version assignment. If any of its
// entries declares atomic publication, the whole group must be selected.
export function selectReleaseScope(inventory, changesets, pluginId, group) {
  if (pluginId === undefined && group === undefined) return null;
  if (pluginId !== undefined && group !== undefined) {
    throw new Error('--plugin and --release-group are mutually exclusive');
  }
  const entries = changesets.files.flatMap(file => file.changes)
    .filter(change => change.bump !== 'none' && change.release_group);
  if (pluginId !== undefined) {
    if (!inventory.byId.has(pluginId)) throw new Error(`Unknown --plugin '${pluginId}'`);
    const member = entries.find(change => change.plugin_id === pluginId);
    if (member) throw new Error(`${pluginId} must be released with --release-group ${member.release_group}`);
    const plugin_ids = [pluginId];
    if (inventory.byId.has(AUTOMATIONS) && COMPONENTS.includes(pluginId)) {
      const envelope = entries.find(change => change.plugin_id === AUTOMATIONS);
      if (envelope) throw new Error(`${AUTOMATIONS} must be released with --release-group ${envelope.release_group}`);
      // Preserve the requested ID first for transaction revalidation.
      plugin_ids.push(AUTOMATIONS);
    }
    return { plugin_ids };
  }
  const members = new Set(entries.filter(change => change.release_group === group).map(change => change.plugin_id));
  if (!members.size) throw new Error(`Unknown or empty --release-group '${group}'`);
  // A changed component regenerates the envelope with the other signed
  // archive. Its sibling is never implicitly included in the release.
  if (inventory.byId.has(AUTOMATIONS) && COMPONENTS.some(id => members.has(id))) members.add(AUTOMATIONS);
  const overlap = entries.find(change => members.has(change.plugin_id) && change.release_group !== group);
  if (overlap) throw new Error(`Cannot split overlapping release groups ${group} and ${overlap.release_group}`);
  return { release_group: group, plugin_ids: [...members].sort() };
}

export function selectOnlyScope(inventory, changesets, only) {
  if (!Array.isArray(only) || !only.length || only.some(id => !id)) {
    throw new Error('--only requires a non-empty list of plugin IDs');
  }
  const selected = new Set(only);
  for (const id of selected) {
    if (!inventory.byId.has(id)) throw new Error(`Unknown plugin in --only: ${id}`);
  }
  if (inventory.byId.has(AUTOMATIONS) && COMPONENTS.some(id => selected.has(id))) selected.add(AUTOMATIONS);
  const grouped = changesets.files.flatMap(f => f.changes).filter(c => c.release_group && c.bump !== 'none');
  const groups = new Set(grouped.filter(c => selected.has(c.plugin_id)).map(c => c.release_group));
  const missing = grouped.find(c => groups.has(c.release_group) && !selected.has(c.plugin_id));
  if (missing) throw new Error(`Cannot partially select release group ${missing.release_group} with --only`);
  return { only: [...new Set(only)], plugin_ids: [...selected] };
}
