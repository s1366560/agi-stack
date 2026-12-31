import { useState } from 'react';
import { Button } from '@agistack/ui-primitives';
import { Plus, Trash2 } from 'lucide-react';
import type { EvalCaseDto } from '@agistack/evals-contracts/generated/EvalCaseDto';
import type { EvalCreateSuiteDto } from '@agistack/evals-contracts/generated/EvalCreateSuiteDto';
import type { EvalSuiteDto } from '@agistack/evals-contracts/generated/EvalSuiteDto';
import { post, useApi, useAction } from './api';
import { Feedback } from './common';
import { useText } from './locale';

const safeName = /^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,99}$/;
const emptyCase = () => ({
  key: crypto.randomUUID(), id:'', prompt:'', files:'', outputs:'', reply:'none',
  text:'', json:'', reads:'', readOnly:false,
});
type Draft = ReturnType<typeof emptyCase>;

function object(raw:string): Record<string,unknown> {
  const value = JSON.parse(raw);
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw Error();
  return value;
}
function fileMap(raw:string) {
  const entries = raw.trim() ? Object.entries(object(raw)) : [];
  return Object.fromEntries(entries.map(([name,text]) => {
    if (!safeName.test(name) || typeof text !== 'string') throw Error();
    return [name,text];
  }));
}

export function toCases(rows:Draft[]):EvalCaseDto[] {
  const ids = new Set<string>();
  return rows.map(row => {
    const id = row.id.trim();
    const prompt = row.prompt.trim();
    if (!safeName.test(id) || ids.has(id) || !prompt) throw Error();
    ids.add(id);
    const files = fileMap(row.files);
    const expected_files = row.readOnly ? {} : fileMap(row.outputs);
    const required_reads = row.reads.split(',').map(value => value.trim()).filter(Boolean);
    if (!required_reads.every(name => Object.hasOwn(files,name))) throw Error();
    const expected_text = row.reply === 'expectedText' ? row.text : null;
    const expected_json = row.reply === 'expectedJson' ? object(row.json) : null;
    if ((expected_json && !Object.keys(expected_json).length) || (expected_text !== null && !expected_text.trim())) throw Error();
    if (!Object.keys(expected_files).length && !expected_text && !expected_json && !required_reads.length && !row.readOnly) {
      throw Error();
    }
    return {id,prompt,files,expected_files,expected_text,expected_json,required_reads,forbid_writes:row.readOnly};
  });
}

export function SuiteEditor({saved, close}: {saved:(suite:EvalSuiteDto)=>void; close:()=>void}) {
  const {t} = useText();
  const sdk = useApi();
  const [name, setName] = useState('');
  const [rows, setRows] = useState(() => [emptyCase()]);
  const [invalid, setInvalid] = useState(false);
  const action = useAction();
  function submit() {
    let cases;
    try { cases = toCases(rows); } catch { setInvalid(true); return; }
    const request: EvalCreateSuiteDto = {name:name.trim(),cases};
    void action.submit(signal => post<EvalSuiteDto>(sdk,'/suites',request,signal),saved);
  }
  return <form className="ev-stack" onSubmit={e => {e.preventDefault(); submit();}}
    onChange={() => { setInvalid(false); action.clear(); }}>
    <div><h2>{t('newSuite')}</h2><p>{t('createHelp')}</p></div>
    <label>{t('suiteName')}<input required maxLength={80} value={name} disabled={action.busy} onChange={e => setName(e.target.value)}/></label>
    <p>{t('idHint')} {t('fileHint')}</p>
    {rows.map((row, index) => {
      const update = (change:Partial<Draft>) => setRows(prev => prev.map(r => r.key === row.key ? {...r,...change}:r));
      return <fieldset className="ev-stack" disabled={action.busy} key={row.key}>
        <legend>{t('case')} {index + 1}</legend>
        <div className="ev-row">
          <label className="ev-fill">{t('taskId')}
            <input required value={row.id} onChange={e => update({id:e.target.value})}/></label>
          {rows.length > 1 && <Button variant="danger" aria-label={t('removeTask',{n:index + 1})}
            onClick={() => {setRows(rows.filter(item => item.key !== row.key)); setInvalid(false);}}>
            <Trash2 size={14}/></Button>}
        </div>
        <label>{t('prompt')}<textarea required rows={3} value={row.prompt} onChange={e => update({prompt:e.target.value})}/></label>
        <div className="ev-grid">
          <label>{t('files')}<textarea rows={3} placeholder="{}" value={row.files}
            onChange={e => update({files:e.target.value})}/></label>
          {!row.readOnly && <label>{t('expectedFiles')}<textarea rows={3} placeholder="{}" value={row.outputs}
            onChange={e => update({outputs:e.target.value})}/></label>}
        </div>
        <label>{t('reads')}<input value={row.reads} onChange={e => update({reads:e.target.value})}/></label>
        <label className="ev-check"><input type="checkbox" checked={row.readOnly}
          onChange={e => update({readOnly:e.target.checked})}/>{t('forbid')}</label>
        <label>{t('reply')}
          <select value={row.reply} onChange={e => update({reply:e.target.value})}>
            {(['none','expectedText','expectedJson'] as const).map(key => <option key={key} value={key}>{t(key)}</option>)}
          </select>
        </label>
        {row.reply === 'expectedText' && <label>{t('expectedText')}<textarea rows={2} value={row.text}
          required onChange={e => update({text:e.target.value})}/></label>}
        {row.reply === 'expectedJson' && <label>{t('expectedJson')}<textarea rows={3} value={row.json}
          required placeholder={t('jsonHint')} onChange={e => update({json:e.target.value})}/></label>}
      </fieldset>;
    })}
    <Feedback error={invalid ? 'invalidCase':action.error}/>
    <div className="ev-between">
      <Button disabled={rows.length >= 50 || action.busy} onClick={() => setRows([...rows,emptyCase()])}>
        <Plus size={14}/>{t('addTask')}</Button>
      <div className="ev-row">
        <Button disabled={action.busy} onClick={close}>{t('cancel')}</Button>
        <Button disabled={action.busy || !name.trim()} type="submit" variant="primary">
          {t(action.busy ? 'saving':'createDraft')}</Button>
      </div>
    </div>
  </form>;
}
