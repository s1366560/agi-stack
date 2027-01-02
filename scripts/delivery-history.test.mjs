import assert from 'node:assert/strict';
import test from 'node:test';
import {verifyHistoricalSelection} from '../tests/e2e/lib/delivery_history.mjs';

const workflows = 'agistack.workflows';
const orchestration = 'agistack.orchestration';
const parent = 'agistack.automations';
const agent = 'agistack.agent-runtime';
const local = 'local:archive';
const pkg = (version,archive,source=local)=>['install',1,version,archive,null,null,source,'dir',null];

function fixture() {
  const before = {
    [agent]:pkg('0.7.0','a'),
    [parent]:pkg('0.1.2','parent'),
    [workflows]:pkg('0.8.0','workflow'),
  };
  const after = structuredClone(before);
  after[parent][6] = 'detached:legacy:'+local;
  const active = (id,version)=>({id,version,source:local,enabled:true,state:'active',can_uninstall:true});
  const rows = [active(workflows,'0.8.0')];
  return {before,after,active,rows};
}

test('a single standalone installation cannot resurrect the absent sibling',()=>{
  const {before,after,active,rows} = fixture();
  verifyHistoricalSelection(before,after,rows);
  const orphan = active(orchestration,'0.6.1');
  assert.throws(()=>verifyHistoricalSelection(before,after,[...rows,orphan]));
  after[orchestration] = pkg('0.6.1','embedded','component:'+parent);
  assert.throws(()=>verifyHistoricalSelection(before,after,rows));
});

test('a migrated mixed installation keeps the exact newer archive and live version',()=>{
  const {before,after,active,rows} = fixture();
  before[orchestration] = pkg('0.6.2','new');
  after[orchestration] = structuredClone(before[orchestration]);
  rows.push(active(orchestration,'0.6.2'));
  verifyHistoricalSelection(before,after,rows);
  assert.throws(()=>verifyHistoricalSelection(before,after,[rows[0],active(orchestration,'0.6.1')]));
  after[orchestration][3] = 'embedded';
  assert.throws(()=>verifyHistoricalSelection(before,after,rows));
});
