import { useId } from 'react';

// Argument values live only in the editor until the user connects.
export type ArgumentInput = { rows: string[]; json?: string };

export function parseArguments({rows, json}: ArgumentInput): string[] | null {
  try {
    const values:unknown = json === undefined ? rows : JSON.parse(json);
    return Array.isArray(values) && values.every(item =>
      typeof item === 'string' && !item.includes('\0') && !/[\uD800-\uDFFF]/u.test(item))
      ? values : null;
  } catch {
    return null;
  }
}

export function ArgumentEditor({ value, change, disabled, label, zh }: {
  value: ArgumentInput;
  change: (next: ArgumentInput) => void;
  disabled: boolean;
  label: string;
  zh: boolean;
}) {
  const { rows, json } = value;
  const args = parseArguments(value);
  const error = useId();
  const empty = args?.flatMap((arg, i) => arg === '' ? [i + 1] : []) ?? [];
  return (
    <div className="panel-stack" style={{ minWidth: 0, gap: 6 }}>
      {json !== undefined ? <>
        <textarea className="text-input mono" rows={4} disabled={disabled}
          autoComplete="off" spellCheck={false}
          aria-label={zh ? '参数数组' : 'Argument array'} aria-invalid={!args}
          aria-describedby={!args ? error : undefined}
          value={json} onChange={e => change({ rows, json: e.target.value })}/>
        <div>
          <button type="button" className="btn sm" disabled={disabled || !args}
            onClick={() => args && change({ rows: args })}>{zh ? '按行编辑' : 'Edit as rows'}</button>
          <button type="button" className="btn sm" disabled={disabled}
            onClick={() => change({ rows })}>{zh ? '撤销 JSON 修改' : 'Cancel JSON edits'}</button>
        </div>
      </> : <>
        <small>{zh ? '每行一个参数。空格和引号原样传递，删除整行可移除参数。'
          : 'One argument per row. Spaces and quotes are literal. Remove the row to omit it.'}</small>
        {(rows.length ? rows : ['']).map((arg, i) => (
          <div key={i} style={{display:'flex',gap:4,alignItems:'center'}}>
            <textarea className="text-input mono" rows={1} disabled={disabled}
              aria-label={i === 0 ? label : (zh ? '参数 ' : 'Argument ') + (i + 1)}
              autoComplete="off" spellCheck={false}
              style={{minWidth:0,flex:1}} value={arg}
              placeholder={rows.length ? zh ? '空参数' : 'Empty argument' : zh ? '可选' : 'Optional'}
              onChange={e => {
                const next = [...rows];
                next[i] = e.target.value;
                change({rows: next});
              }}/>
            {rows.length > 0 && <button type="button" className="btn sm" disabled={disabled}
              aria-label={(zh ? '删除参数 ' : 'Remove argument ') + (i+1)}
              onClick={() => change({rows:rows.filter((_,j)=>i!==j)})}>{zh?'删除':'Remove'}</button>}
          </div>
        ))}
        <div>
          <button type="button" className="btn sm" disabled={disabled}
            onClick={() => change({ rows:[...rows,''] })}>{zh ? '添加参数' : 'Add argument'}</button>
          <button type="button" className="btn sm" disabled={disabled}
            onClick={() => change({ rows,json:JSON.stringify(rows,null,2) })}>{zh ? '编辑 JSON 数组' : 'Edit as JSON'}</button>
        </div>
      </>}
      {!args ? <small role="alert" id={error}>{zh
        ? '请使用字符串数组，参数不能包含空字符。例如 ["--root","/tmp/My Project",""]。'
        : 'Use a string array without NUL characters, e.g. ["--root","/tmp/My Project",""].'}</small>
        : <small aria-label={zh ? '参数预览' : 'Argument preview'}>
          {zh ? args.length+' 个参数' : args.length+(args.length===1?' argument':' arguments')}
          {empty.length>0 && (zh ? '，第 '+empty.join('、')+' 项为空' : ' · #'+empty.join(', #')+' empty')}
        </small>}
    </div>
  );
}
