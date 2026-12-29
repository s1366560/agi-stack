import { useRef } from 'react';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { translateLocal } from '../locale';

export function MissingAttachment({id,index,canAttach,attach,remove}:{
  id:string; index:number; canAttach:boolean;
  attach:(files:FileList|null,replace?:string)=>Promise<void>; remove:(id:string)=>void;
}) {
  const {locale,t} = useI18n();
  const picker = useRef<HTMLInputElement>(null);
  const label = translateLocal('composer.reattach',locale,t);
  return <div role="alert" className="hitl-reason">
    {translateLocal('composer.attachmentUnavailable',locale,t)} ({index+1})
    <input type="file" hidden ref={picker} aria-label={label} disabled={!canAttach} onChange={event=>{
      const input = event.currentTarget;
      void attach(input.files,id).finally(()=>{input.value='';});
    }}/>
    <button type="button" disabled={!canAttach} onClick={()=>picker.current?.click()}>{label}</button>
    <button type="button" onClick={()=>remove(id)}>{translateLocal('composer.remove',locale,t)}</button>
  </div>;
}
