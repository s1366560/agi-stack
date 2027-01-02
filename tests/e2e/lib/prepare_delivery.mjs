// Pack the current checkout and a disposable independent change per plugin.
// Only the unsigned archives live in this job's private input directory.
import assert from 'node:assert/strict';
import {execFile} from 'node:child_process';
import {copyFileSync, mkdirSync, mkdtempSync, readdirSync, rmSync} from 'node:fs';
import {dirname, join} from 'node:path';
import {tmpdir} from 'node:os';
import {promisify} from 'node:util';
import {assertBinaryExists, REPO_ROOT} from './env.mjs';
import {patchSource,descriptor} from './delivery_patch.mjs';
import {packTimeout} from './signed_packages.mjs';

const cli = process.env.AGISTACK_E2E_PUBLISHER_BIN ?? join(dirname(assertBinaryExists('host')), 'agistack-plugin');
const inputs = process.env.AGISTACK_E2E_DELIVERY_INPUTS;
assert.ok(inputs);
mkdirSync(inputs, {mode:0o700});
const queue = readdirSync(join(REPO_ROOT,'plugins'),{withFileTypes:true})
  .filter(d=>d.isDirectory() && d.name.startsWith('agistack.') && d.name!=='agistack.automations')
  .map(d=>d.name.slice('agistack.'.length));

async function pack() {
  while (queue.length) {
    const id = queue.shift();
    const stage = mkdtempSync(join(tmpdir(),'delivery-source-'));
    try {
      copyFileSync(join(REPO_ROOT,'rust-toolchain.toml'),join(stage,'rust-toolchain.toml'));
      for (const variant of ['workflows','rightbar','cua'].includes(id) ? ['base','patch','negative'] : ['base','patch']) {
        const dir = join(inputs,variant,id);
        const source = variant==='base' ? join(REPO_ROOT,'plugins','agistack.'+id) : patchSource(stage,id,variant==='negative');
        if (variant!=='base' && descriptor(id).runtime.kind==='wasm_module') {
          // Convert the monorepo lock to this one guest's temporary workspace
          // before the locked publisher build. Never resolve new versions online.
          await promisify(execFile)('cargo',['metadata','--format-version=1','--offline','--no-default-features',
            '--filter-platform','wasm32-unknown-unknown','--manifest-path',join(source,'backend/Cargo.toml')],
          {maxBuffer:64*1024*1024});
        }
        mkdirSync(dir,{recursive:true});
        console.log('Building',variant,id);
        await promisify(execFile)(cli,['pack',source,'--locked','--out-dir',dir],
          {timeout:packTimeout('pack'),maxBuffer:16*1024*1024});
      }
    } finally {
      rmSync(stage,{recursive:true,force:true});
    }
  }
}
await Promise.all([pack(),pack()]);
