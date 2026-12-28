import { useId } from 'react';
import type { McpMessageKey } from './locale';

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

export function ArgumentEditor({ value, change, disabled, label, tr }: {
  value: ArgumentInput;
  change: (next: ArgumentInput) => void;
  disabled: boolean;
  label: string;
  tr: (key: McpMessageKey, params?: Record<string, string | number>) => string;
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
          aria-label={tr('mcp.argumentArray')} aria-invalid={!args}
          aria-describedby={!args ? error : undefined}
          value={json} onChange={e => change({ rows, json: e.target.value })}/>
        <div>
          <button type="button" className="btn sm" disabled={disabled || !args}
            onClick={() => args && change({ rows: args })}>{tr('mcp.editRows')}</button>
          <button type="button" className="btn sm" disabled={disabled}
            onClick={() => change({ rows })}>{tr('mcp.cancelJson')}</button>
        </div>
      </> : <>
        <small>{tr('mcp.argumentRowsHelp')}</small>
        {(rows.length ? rows : ['']).map((arg, i) => (
          <div key={i} style={{display:'flex',gap:4,alignItems:'center'}}>
            <textarea className="text-input mono" rows={1} disabled={disabled}
              aria-label={i === 0 ? label : tr('mcp.argumentAt', { number: i + 1 })}
              autoComplete="off" spellCheck={false}
              style={{minWidth:0,flex:1}} value={arg}
              placeholder={rows.length ? tr('mcp.emptyArgument') : tr('mcp.optional')}
              onChange={e => {
                const next = [...rows];
                next[i] = e.target.value;
                change({rows: next});
              }}/>
            {rows.length > 0 && <button type="button" className="btn sm" disabled={disabled}
              aria-label={tr('mcp.removeArgumentAt', { number: i + 1 })}
              onClick={() => change({rows:rows.filter((_,j)=>i!==j)})}>{tr('mcp.removeArgument')}</button>}
          </div>
        ))}
        <div>
          <button type="button" className="btn sm" disabled={disabled}
            onClick={() => change({ rows:[...rows,''] })}>{tr('mcp.addArgument')}</button>
          <button type="button" className="btn sm" disabled={disabled}
            onClick={() => change({ rows,json:JSON.stringify(rows,null,2) })}>{tr('mcp.editJson')}</button>
        </div>
      </>}
      {!args ? <small role="alert" id={error}>{tr('mcp.invalidArguments')}</small>
        : <small aria-label={tr('mcp.previewArguments')}>
          {tr(args.length === 1 ? 'mcp.singleArgument' : 'mcp.argumentCount', { count: args.length })}
          {empty.length>0 && tr('mcp.emptyPositions', { positions: empty.join(tr('mcp.indexSeparator')) })}
        </small>}
    </div>
  );
}
