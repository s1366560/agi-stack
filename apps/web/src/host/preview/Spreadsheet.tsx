import { useI18n } from '@/i18n/localeRuntime';
import { useEffect, useRef, useState } from 'react';
import { csvRows, readWorkbook, type Sheet } from './sheets';

function column(index:number):string {
  return (index>=26 ? column(Math.floor(index/26)-1) : '') + String.fromCharCode(65 + index%26);
}

export default function Spreadsheet({data,fail}:{data:Blob|string;fail:()=>void}) {
  const { t } = useI18n();
  const [book,setBook]=useState<Sheet[]>([]);
  const [index,select]=useState(0);
  const [start,go]=useState(0);
  const area=useRef<HTMLDivElement>(null);
  useEffect(()=>{
    let live=true;
    async function load() {
      const result=typeof data==='string' ? [{name:'CSV',rows:csvRows(data)}] : readWorkbook(new Uint8Array(await data.arrayBuffer()));
      if (live) setBook(result);
    }
    void load().catch(()=>{if (live) fail();});
    return ()=>{live=false;};
  },[data,fail]);
  useEffect(()=>{if (area.current) area.current.scrollTop=area.current.scrollLeft=0;},[index,start]);
  if (!book.length) return <p role="status">{t('deliveryPreview.reading')}</p>;
  const {rows}=book[index];
  const count=rows.reduce((max,row)=>Math.max(max,row.length),0);
  const size=Math.max(25,Math.min(200,Math.floor(12000/(count||1))));
  const end=Math.min(rows.length,start+size);
  return <div className="result-view">
    <div className="result-controls">
      {book.length>1 && <select aria-label={t('deliveryPreview.sheet')} value={index}
        onChange={e=>{select(Number(e.target.value));go(0);}}>
        {book.map((s,i)=><option key={i} value={i}>{s.name}</option>)}
      </select>}
      {rows.length>size && <>
        <button className="btn ghost sm" disabled={!start} onClick={()=>go(start-size)}>{t('deliveryPreview.previous')}</button>
        <span>{start+1}–{end} / {rows.length}</span>
        <button className="btn ghost sm" disabled={end===rows.length} onClick={()=>go(end)}>{t('deliveryPreview.next')}</button>
      </>}
      {typeof data!=='string' && <small>{t('deliveryPreview.savedValues')}</small>}
    </div>
    {!rows.length ? <p>{t('deliveryPreview.empty')}</p> : <div ref={area} className="result-scroll" tabIndex={0}>
      <table aria-label={book[index].name}>
        <thead><tr><th/>{Array.from({length:count},(_,i)=><th key={i} scope="col">{column(i)}</th>)}</tr></thead>
        <tbody>{Array.from({length:end-start},(_,i)=><tr key={start+i}>
          <th scope="row">{start+i+1}</th>
          {Array.from({length:count},(_,c)=><td key={c}>{rows[start+i]?.[c]}</td>)}
        </tr>)}</tbody>
      </table>
    </div>}
  </div>;
}
