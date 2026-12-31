import { unzipSync, strFromU8 } from 'fflate';

export type Sheet = { name:string; rows:string[][] };
const MAX_ROWS = 50_000, MAX_COLS = 512, MAX_CELLS = 300_000;
const MAX_BYTES = 24 * 1024 * 1024;
function check(valid:boolean) {
  if (!valid) throw new Error('Invalid or oversized workbook');
}

export function csvRows(text:string) {
  check(text.length <= MAX_BYTES);
  const rows:string[][]=[];
  let row:string[]=[], field='', quoted=false, count=0;
  function append() {
    check(row.length < MAX_COLS && ++count <= MAX_CELLS);
    row.push(field);
    field='';
  }
  let start = text.startsWith('\ufeff') ? 1 : 0;
  for (let i = start; i<text.length; i++) {
    const c=text[i];
    if (c === '"' && (quoted || !field)) {
      if (quoted && text[i+1] === '"') { field+='"'; i++; }
      else quoted=!quoted;
    } else if (!quoted && c===',') append();
    else if (!quoted && (c==='\r' || c==='\n')) {
      if (c==='\r' && text[i+1]==='\n') i++;
      append();
      rows.push(row);
      row=[];
      start=i+1;
      check(rows.length <= MAX_ROWS);
    } else field+=c;
  }
  check(!quoted);
  if (start<text.length) {
    check(rows.length<MAX_ROWS);
    append();
    rows.push(row);
  }
  return rows;
}

function elements(node:Document|Element, name:string) {
  return Array.from(node.getElementsByTagNameNS('*',name));
}
function richText(node:Element) {
  return elements(node,'t').map(t=>t.textContent).join('');
}

export function readWorkbook(input:Uint8Array):Sheet[] {
  let bytes=0, entries=0, count=0;
  check(input.length<=MAX_BYTES);
  const files=unzipSync(input,{filter:file=>{
    check(++entries<=4096);
    if (!/^xl\/(?:workbook\.xml|_rels\/workbook\.xml\.rels|sharedStrings\.xml|worksheets\/sheet\d+\.xml)$/.test(file.name)) return false;
    bytes+=file.originalSize;
    check(bytes<=MAX_BYTES && Number.isSafeInteger(bytes));
    return true;
  }});
  function parse(key:string) {
    check(!!files[key]);
    const xml=strFromU8(files[key]);
    check(!/<!DOCTYPE|<!ENTITY/i.test(xml));
    const doc=new DOMParser().parseFromString(xml,'application/xml');
    check(!elements(doc,'parsererror').length);
    return doc;
  }
  const strings=files['xl/sharedStrings.xml'] ? elements(parse('xl/sharedStrings.xml'),'si').map(richText) : [];
  const targets=new Map<string,string>();
  for (const rel of elements(parse('xl/_rels/workbook.xml.rels'),'Relationship')) {
    if (rel.getAttribute('TargetMode') === 'External') continue;
    const path=rel.getAttribute('Target')??'';
    targets.set(rel.getAttribute('Id')??'',path.startsWith('/') ? path.slice(1) : 'xl/'+path);
  }
  const sheets=elements(parse('xl/workbook.xml'),'sheet').filter(s=>!['hidden','veryHidden'].includes(s.getAttribute('state')??''));
  check(sheets.length>0 && sheets.length<=64);
  const seen=new Set<string>();
  return sheets.map(sheet=>{
    const path=targets.get(sheet.getAttribute('r:id')??'')??'';
    check(/^xl\/worksheets\/sheet\d+\.xml$/.test(path) && !seen.has(path));
    seen.add(path);
    const rows:string[][]=[];
    for (const row of elements(parse(path),'row')) {
      const index=Number(row.getAttribute('r') ?? rows.length+1);
      check(Number.isInteger(index) && index>rows.length && index<=MAX_ROWS);
      const values:string[]=[];
      rows[index-1]=values;
      for (const cell of elements(row,'c')) {
        const letters=cell.getAttribute('r')?.match(/^[A-Z]+/)?.[0];
        const col=letters ? [...letters].reduce((n,c)=>n*26+c.charCodeAt(0)-64,0) : values.length+1;
        check(col>values.length && col<=MAX_COLS && (count+=col-values.length)<=MAX_CELLS);
        while (values.length<col-1) values.push('');
        const value=elements(cell,'v')[0]?.textContent??'';
        const type=cell.getAttribute('t');
        values.push(type==='s' ? strings[Number(value)]??'' : type==='inlineStr' ? richText(cell)
          : type==='b' ? (value==='1' ? 'TRUE' : 'FALSE') : value);
      }
    }
    return {name:sheet.getAttribute('name')??'',rows};
  });
}
