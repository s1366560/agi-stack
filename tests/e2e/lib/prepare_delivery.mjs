// Pack the current checkout and a disposable independent change per plugin.
// Only the unsigned archives live in this job's private input directory.
import assert from 'node:assert/strict';
import {execFile} from 'node:child_process';
import {copyFileSync, mkdirSync, mkdtempSync, readdirSync, rmSync} from 'node:fs';
import {dirname, join} from 'node:path';
import {tmpdir} from 'node:os';
import {promisify} from 'node:util';
import {assertBinaryExists, REPO_ROOT} from './env.mjs';
import {patchSource} from './delivery_patch.mjs';
import {packTimeout} from './signed_packages.mjs';

const cli = join(dirname(assertBinaryExists('host')), 'agistack-plugin');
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
      for (const variant of ['base','patch']) {
        const dir = join(inputs,variant,id);
        const source = variant==='base' ? join(REPO_ROOT,'plugins','agistack.'+id) : patchSource(stage,id);
        mkdirSync(dir,{recursive:true});
        console.log('Building',variant,id);
        await promisify(execFile)(cli,['pack',source,'--out-dir',dir],
          {timeout:packTimeout('pack'),maxBuffer:16*1024*1024});
      }
    } finally {
      rmSync(stage,{recursive:true,force:true});
    }
  }
}
await Promise.all([pack(),pack()]);
