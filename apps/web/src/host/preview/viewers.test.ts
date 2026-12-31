import { describe, expect, it } from 'vitest';
import { zipSync } from 'fflate';
const strToU8 = (text:string) => Uint8Array.from(new TextEncoder().encode(text));
import { csvRows, readWorkbook } from './sheets';
import { permittedTarget } from './webAccess';
import { resolveCard, viewer } from './receipt';

describe('delivery preview', () => {
  const item = {id:'one', session_id:'s', kind:'file_ref', path:'old.html', title:'Report', content:'Notes',created_at_ms:1};
  it('matches the exact scoped version and never executes current paths or arbitrary text', () => {
    expect(resolveCard([item], 's','one')).toEqual(item);
    expect(resolveCard(item,'t','one')).toBeUndefined();
    expect(resolveCard([item],'s','two')).toBeUndefined();
    expect(viewer(item)).toBe('text');
    expect(viewer({...item,kind:'html'})).toBe('html');
    expect(viewer(item,'report.PPTX')).toBe('office');
    expect(viewer(item,'table.xlsx')).toBe('xlsx');
    expect(viewer(item,'photo.svg')).toBe('download');
  });
  it('retains quoted commas, newlines, escaped quotes and BOM in CSV', () => {
    expect(csvRows('\uFEFFname,note\r\nA,"1,2"\r\nB,"said ""hello""\nagain"\r\n')).toEqual([['name','note'],['A','1,2'],['B','said "hello"\nagain']]);
  });
  it('counts an unterminated last line toward the limit and retains empty quoted fields',()=>{
    expect(csvRows('""')).toEqual([['']]);
    expect(()=>csvRows('1\n'.repeat(50000)+'last')).toThrow();
  });
  function book(cell:string) {
    return zipSync({
      'xl/workbook.xml':strToU8('<workbook xmlns:r="urn:r"><sheets><sheet name="Totals" r:id="b"/><sheet name="Data" r:id="a"/></sheets></workbook>'),
      'xl/_rels/workbook.xml.rels':strToU8('<Relationships><Relationship Id="a" Target="/xl/worksheets/sheet1.xml"/><Relationship Id="b" Target="worksheets/sheet3.xml"/></Relationships>'),
      'xl/sharedStrings.xml':strToU8('<sst><si><r><t>A</t></r><r><t>B</t></r></si></sst>'),
      'xl/worksheets/sheet1.xml':strToU8('<worksheet><sheetData/></worksheet>'),
      'xl/worksheets/sheet3.xml':strToU8('<worksheet><sheetData><row r="4">'+cell+'</row></sheetData></worksheet>'),
    });
  }
  it('uses relationship order, shared strings, sparse positions and cached values only', () => {
    const sheets=readWorkbook(book('<c r="B4" t="s"><v>0</v></c><c r="C4"><f>1+2</f><v>3</v></c>'));
    expect(sheets.map(s=>s.name)).toEqual(['Totals','Data']);
    expect(sheets[0].rows[3]).toEqual(['','AB','3']);
    expect(()=>readWorkbook(book('<c r="XFD4"/>'))).toThrow();
  });
  it('only accepts canonical public HTTPS destinations and excludes the application', () => {
    expect(permittedTarget('https://API.example.org/a?x=1')?.origin).toBe('https://api.example.org');
    for (const url of ['http://x.test','https://127.1','https://[::1]','https://a.local','https://app.internal','https://user@foo.test',
        'https://foo.test:8000', 'https://localhost','file:///tmp/a','https://0x7f000001','/api','https://my.app/api']) {
      expect(permittedTarget(url,'my.app')).toBeUndefined();
    }
  });
});
