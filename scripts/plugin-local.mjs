// The host reads signed archives only. Project compilation and development
// signing always happen here, in a separate process started by the developer.
import { execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  constants, copyFileSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync,
  renameSync, rmSync, writeFileSync,
} from 'node:fs';
import { homedir } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { AUTOMATIONS, COMPONENTS } from './plugin-governance/automation-bundle.mjs';
import { parseToml } from './plugin-governance/toml.mjs';
import { profileDefaults } from './lib/profile-defaults.mjs';
import { FAMILY_TABLE, readProductFamilies } from './plugin-governance/products.mjs';

const script = fileURLToPath(import.meta.url);
const profiles = ['cloud', 'desktop'];
const stat = path => lstatSync(path, { throwIfNoEntry: false });

function checkPath(path, kind, mask) {
  const info = stat(path);
  const correctType = kind === 'directory' ? info?.isDirectory() : info?.isFile();
  if (!correctType || (process.getuid && (info.uid !== process.getuid() || (info.mode & mask)))) {
    throw new Error('Expected a private, user-owned ' + kind + ' at ' + path);
  }
}

function stateDirectory(root, home, cli) {
  const id = createHash('sha256').update(realpathSync(root)).digest('hex').slice(0, 16);
  const base = join(home, '.agistack', 'dev');
  for (const dir of [dirname(base), base]) {
    mkdirSync(dir, { recursive: true, mode: 0o700 });
    checkPath(dir, 'directory', 0o022);
  }
  const state = join(base, id);
  if (!stat(state)) {
    // Create trust only together with a brand new private environment. A missing
    // trust file in an existing profile can mean the developer revoked the key.
    const stage = mkdtempSync(join(base, '.init-'));
    try {
      mkdirSync(join(stage, 'keys'), { mode: 0o700 });
      mkdirSync(join(stage, 'archives'), { mode: 0o700 });
      cli('keygen', '--out', join(stage, 'keys', 'publisher.key'));
      const pub = readFileSync(join(stage, 'keys', 'publisher.pub'), 'utf8').trim();
      if (!pub) throw new Error('Missing development publisher public key');
      for (const profile of profiles) {
        const dir = join(stage, 'data', profile, 'profiles', profile);
        mkdirSync(dir, { recursive: true, mode: 0o700 });
        writeFileSync(join(dir, 'trusted_publishers.json'), JSON.stringify([pub]),
          { flag: 'wx', mode: 0o600 });
      }
      renameSync(stage, state);
    } catch (error) {
      rmSync(stage, { force: true, recursive: true });
      // Another launcher may have installed a complete environment first.
      if (!['EEXIST', 'ENOTEMPTY'].includes(error.code) || !stat(state)?.isDirectory()) throw error;
    }
  }
  for (const dir of [state, join(state, 'archives'), join(state, 'keys'), join(state, 'data')]) {
    checkPath(dir, 'directory', 0o077);
  }
  checkPath(join(state, 'keys', 'publisher.key'), 'file', 0o077);
  return state;
}

function projectPaths(root, selector) {
  if (!selector?.trim()) throw new Error('Usage: make plugin-local PLUGIN=<plugin-id|directory|all>');
  const workspace = join(root, 'plugins');
  const isProject = dir => stat(dir)?.isDirectory() && stat(join(dir, 'agistack-plugin.toml'))?.isFile();
  if (selector === 'all') {
    const projects = readdirSync(workspace).sort().map(id => join(workspace, id)).filter(isProject);
    if (!projects.length) throw new Error('No plugin projects under ' + workspace);
    return projects;
  }
  const byId = join(workspace, selector);
  if (basename(selector) === selector && isProject(byId)) return [byId];
  const path = resolve(root, selector);
  if (!isProject(path)) throw new Error('Expected a plugin project with agistack-plugin.toml at ' + path);
  return [path];
}

function missingDefaults(root, profile, archives, data) {
  const marker = join(data, 'profiles', profile, '.bootstrap-state.json');
  if (stat(marker)?.isFile()) {
    try {
      if (JSON.parse(readFileSync(marker, 'utf8')).completed === true) return [];
    } catch {
      // The host reports damaged bootstrap state and handles recovery.
      return [];
    }
  }
  const files = readdirSync(archives, { withFileTypes: true }).filter(item => item.isFile());
  const provided = new Set();
  if (stat(join(root, FAMILY_TABLE))?.isFile()) {
    for (const family of readProductFamilies(root)) {
      if (files.some(file => file.name === family[0] + '.agibundle')) {
        for (const member of family) provided.add(member);
      }
    }
  }
  // Match the exact or stable versioned names consumed by find_seed_archive.
  const stable = /^(?:0|[1-9]\d*)(?:\.(?:0|[1-9]\d*)){2}(?:\+[a-zA-Z0-9-]+(?:\.[a-zA-Z0-9-]+)*)?\.agipkg$/;
  return profileDefaults(root, profile).filter(id =>
    !provided.has(id) && !files.some(({ name }) => name === id + '.agipkg' ||
      (name.startsWith(id + '-') && stable.test(name.slice(id.length + 1))))
  ).map(id => join(root, 'plugins', id));
}

export function prepareLocalMarket(mode, args, {
  root = resolve(dirname(script), '..'), home = homedir(), env = process.env, run = execFileSync,
} = {}) {
  if (mode !== 'publish' && !profiles.includes(mode)) throw new Error('Expected publish, cloud or desktop');
  const conflict = args.find(arg => ['--profile', '--data-dir', '--seed-plugins-dir', '--local-market-dir'].includes(arg));
  if (conflict) throw new Error('LOCAL_MARKET=1 manages ' + conflict + ' in an isolated profile');
  const projects = mode === 'publish' ? projectPaths(root, env.PLUGIN) : [];
  const exe = process.platform === 'win32' ? 'agistack-host.exe' : 'agistack-host';
  const host = resolve(root, env.AGISTACK_HOST_BIN || join(env.CARGO_TARGET_DIR || 'target', 'debug', exe));
  const cli = (...params) => run(host, ['plugin', ...params], { cwd: root, env, stdio: 'inherit' });
  const state = stateDirectory(root, home, cli);
  const archives = join(state, 'archives');
  const publish = project => cli('publish', project, '--key', join(state, 'keys', 'publisher.key'),
    '--target', 'dir://' + archives, '--overwrite');
  if (mode === 'publish') {
    const workspace = join(root, 'plugins');
    const envelope = join(workspace, AUTOMATIONS);
    const bundle = projects.includes(envelope);
    const components = COMPONENTS.map(id => join(workspace, id));
    projects.filter(dir => !bundle || (dir !== envelope && !components.includes(dir))).forEach(publish);
    if (bundle) {
      const stage = mkdtempSync(join(state, '.automation-'));
      try {
        // A signature includes its timestamp. Keep the exact signed bytes on
        // retries, even when only the envelope is exposed in the local market.
        const inputsDir = join(state, 'automation-inputs');
        mkdirSync(inputsDir, { recursive: true, mode: 0o700 });
        checkPath(inputsDir, 'directory', 0o077);
        const key = join(state, 'keys', 'publisher.key');
        const artifact = (id, dir) => {
          const source = join(workspace, id, 'agistack-plugin.toml');
          const manifest = parseToml(readFileSync(source, 'utf8'));
          if (manifest.id !== id || !/^[0-9A-Za-z+.-]+$/.test(manifest.version)) {
            throw new Error('Invalid automation release identity in ' + source);
          }
          return { version: manifest.version, path: join(dir, id + '-' + manifest.version + '.agipkg') };
        };
        const sameRelease = (file, previous) => {
          if (!stat(previous)) return false;
          checkPath(previous, 'file', 0o022);
          cli('verify', file, '--same-payload-as', previous);
          return true;
        };
        const inputs = COMPONENTS.map((id, i) => {
          cli('publish', components[i], '--key', key, '--target', 'dir://' + stage, '--overwrite');
          const file = artifact(id, stage).path;
          const published = join(archives, basename(file));
          if (sameRelease(file, published)) return published;
          const cached = join(inputsDir, basename(file));
          if (sameRelease(file, cached)) return cached;
          return file;
        });
        const output = artifact(AUTOMATIONS, stage);
        cli('bundle-automations', '--version', output.version, '--out-dir', stage,
          '--orchestration', inputs[0], '--workflows', inputs[1]);
        cli('sign', output.path, '--key', key);
        const existing = sameRelease(output.path, join(archives, basename(output.path)));
        for (const [i, file] of inputs.entries()) {
          if (projects.includes(components[i])) {
            if (dirname(file) !== archives) publish(file);
          } else if (dirname(file) === stage) {
            copyFileSync(file, join(inputsDir, basename(file)), constants.COPYFILE_EXCL);
          }
        }
        if (!existing) publish(output.path);
      } finally {
        rmSync(stage, { recursive: true, force: true });
      }
    }
    return { archives };
  }

  const data = join(state, 'data', mode);
  checkPath(data, 'directory', 0o077);
  const skip = args.includes('--disable-external-plugins') ||
    (mode === 'cloud' && (args.includes('--skip-default-plugins') || args.includes('--plugin-package')));
  if (!skip) missingDefaults(root, mode, archives, data).forEach(publish);
  const launchEnv = {
    ...env,
    AGISTACK_HOST_BIN: host,
    AGISTACK_DATA_DIR: data,
    AGISTACK_LOCAL_MARKET_DIR: archives,
    AGISTACK_SEED_PLUGINS_DIR: archives,
  };
  if (mode === 'cloud') {
    return {
      archives, command: host,
      args: ['--profile', 'cloud', '--bind', '127.0.0.1:8000', '--data-dir', data, ...args],
      env: { ...launchEnv, AGISTACK_STORAGE_BACKEND: 'sqlite' },
    };
  }
  return {
    archives, command: 'pnpm', args: ['--filter', '@agistack/desktop', 'start', ...args], env: launchEnv,
  };
}

export function launch(result) {
  if (result.archives) console.log('Local plugin market:', result.archives);
  if (!result.command) return;
  const child = spawn(result.command, result.args, { env: result.env, stdio: 'inherit' });
  for (const signal of ['SIGTERM', 'SIGINT']) {
    process.once(signal, () => child.kill(signal));
  }
  child.on('error', error => {
    console.error(error.message);
    process.exitCode = 1;
  });
  child.on('exit', (status, signal) => {
    process.exitCode = status ?? (signal === 'SIGINT' ? 130 : 1);
  });
}

if (process.argv[1] === script) {
  try {
    launch(prepareLocalMarket(process.argv[2], process.argv.slice(3)));
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
