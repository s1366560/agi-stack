import { useI18n } from '@/i18n/localeRuntime';
/// <reference types="vite/client" />
import { useEffect, useRef, useState } from 'react';
import type { PDFDocumentProxy, RenderTask } from 'pdfjs-dist';
import pdfUrl from 'pdfjs-dist/build/pdf.min.mjs?url';
import workerUrl from 'pdfjs-dist/build/pdf.worker.min.mjs?url';

export default function Paged({blob,fail}:{blob:Blob;fail:()=>void}) {
  const { t } = useI18n();
  const [doc,setDoc]=useState<PDFDocumentProxy>();
  const [number,go]=useState(1);
  const [zoom,scale]=useState(1);
  const [width,resize]=useState(0);
  const panel=useRef<HTMLDivElement>(null);
  const canvas=useRef<HTMLCanvasElement>(null);
  const [ready,show]=useState(false);
  useEffect(()=>{
    const el=panel.current!;
    const observer=new ResizeObserver(()=>resize(el.clientWidth));
    observer.observe(el);
    return ()=>observer.disconnect();
  },[]);
  useEffect(()=>{
    let live=true;
    let task:ReturnType<typeof import('pdfjs-dist').getDocument>|undefined;
    async function open() {
      const lib:typeof import('pdfjs-dist')=await import(/* @vite-ignore */pdfUrl);
      lib.GlobalWorkerOptions.workerSrc=workerUrl;
      const data=await blob.arrayBuffer();
      if (!live) return;
      task=lib.getDocument({data,isEvalSupported:false,stopAtErrors:true,maxImageSize:24_000_000});
      const pdf=await task.promise;
      if (live) setDoc(pdf);
    }
    void open().catch(()=>{if(live) fail();});
    return ()=>{live=false;void task?.destroy();};
  },[blob,fail]);
  useEffect(()=>{
    if (!doc || !width) return;
    let live=true;
    let task:RenderTask|undefined;
    show(false);
    void doc.getPage(number).then(async page=>{
      if (!live) return;
      const base=page.getViewport({scale:1});
      const ratio=Math.min(window.devicePixelRatio||1,2);
      const viewport=page.getViewport({scale:Math.min(width*zoom*ratio/base.width,4096/Math.max(base.width,base.height))});
      const el=canvas.current!;
      el.width=viewport.width;
      el.height=viewport.height;
      el.style.width=viewport.width/ratio+'px';
      task=page.render({canvas:el,viewport});
      await task.promise;
      if (live) { panel.current!.scrollTop=0; show(true); }
    }).catch(()=>{if(live) fail();});
    return ()=>{live=false;task?.cancel();};
  },[doc,number,zoom,width,fail]);
  return <div className="result-view">
    <div className="result-controls">
      {doc && doc.numPages>1 && <>
        <button className="btn ghost sm" disabled={number===1} onClick={()=>go(number-1)}>{t('deliveryPreview.previous')}</button>
        <span aria-live="polite">{number} / {doc.numPages}</span>
        <button className="btn ghost sm" disabled={number===doc.numPages} onClick={()=>go(number+1)}>{t('deliveryPreview.next')}</button>
      </>}
      <button className="btn ghost sm" aria-label={t('deliveryPreview.zoomOut')} disabled={zoom<=0.5} onClick={()=>scale(zoom-0.25)}>−</button>
      <button className="btn ghost sm" onClick={()=>scale(1)}>{t('deliveryPreview.fitWidth')}</button>
      <button className="btn ghost sm" aria-label={t('deliveryPreview.zoomIn')} disabled={zoom>=3} onClick={()=>scale(zoom+0.25)}>+</button>
    </div>
    <div ref={panel} className="result-scroll" tabIndex={0}>
      {!ready && <span role="status">{t('deliveryPreview.rendering')}</span>}
      <canvas ref={canvas} style={{visibility:ready?'visible':'hidden'}} aria-label={t('deliveryPreview.pageNumber', { number })}/>
    </div>
  </div>;
}
