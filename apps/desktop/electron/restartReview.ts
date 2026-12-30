import { randomUUID } from 'node:crypto';

type Inspection = {token:string; items:string[]; blocked:boolean};
type Dialog = (options:Electron.MessageBoxOptions)=>Promise<number>;

function valid(report:unknown):report is Inspection {
  const value=report as Inspection;
  return typeof value?.blocked === 'boolean' && typeof value.token === 'string' && !!value.token &&
    value.token.length <= 100 && Array.isArray(value.items) && value.items.length <= 100 &&
    value.items.every(item=>typeof item==='string' && item.length<=160 && !!item.trim() && !/[\p{Cc}\p{Cf}]/u.test(item));
}

// A user decision covers one inspection only. Never reuse it across a page
// replacement, a changed set of processes, or newly unsaved work.
export async function reviewRestart(read:()=>unknown, ask:Dialog, zh:boolean):Promise<boolean> {
  let accepted:string|undefined;
  for (let i=0; i<4; i++) {
    const report=await read();
    const ready=valid(report);
    const blocked=!ready || report.blocked;
    if (ready && !blocked && (!report.items.length || report.token===accepted)) return true;
    const later=zh?'稍后':'Later';
    const lines=ready ? report.items.slice(0,10) : [];
    if (ready && report.items.length>10) lines.push(zh?'另有 '+(report.items.length-10)+' 项':'And '+(report.items.length-10)+' more');
    const message=blocked
      ? zh?'现在无法安全重启':'Restart is not ready'
      : zh?'要停止以下工作并重启更新吗？':'Stop this work and restart to update?';
    const warning=blocked
      ? zh?'请等待操作完成或重新检查状态，再尝试更新。':'Wait for work to finish or check its status, then try again.'
      : zh?'本地进程将停止，未保存的编辑可能丢失。更新不会替你审批。'
        :'Local processes will stop. Unsaved edits may be lost. Updating will not approve requests.';
    const response=await ask({
      type:'warning',title:zh?'桌面更新':'Desktop Update',message,
      detail:[...lines,warning].join('\n'), defaultId:0,cancelId:0,noLink:true,
      buttons:blocked?[later]:[later,zh?'停止并重启':'Stop and restart'],
    });
    if (blocked || !ready || response!==1) return false;
    accepted=report.token;
  }
  return false;
}

export function bindRestartReview(
  ipc: Pick<Electron.IpcMain,'handle'>, verify:(event:Electron.IpcMainInvokeEvent)=>void,
) {
  let generation=0;
  let pending:{id:string; resolve:(value:unknown)=>void}|undefined;
  ipc.handle('desktop:restart-report',(event,id,value)=>{
    verify(event);
    if (pending && pending.id===id) pending.resolve(value);
  });
  function reset() {
    generation++;
    pending?.resolve(undefined);
  }
  async function inspect(window:Electron.BrowserWindow, ask:Dialog, zh:boolean) {
    const expected=generation;
    const active=()=>generation===expected && !window.isDestroyed() && !window.webContents.isDestroyed();
    const read=()=>new Promise<unknown>(resolve=>{
      if (!active() || pending) return resolve(undefined);
      const id=randomUUID();
      const finish=(result:unknown)=>{
        clearTimeout(timer);
        if (pending?.id===id) pending=undefined;
        resolve(result);
      };
      const timer=setTimeout(()=>finish(undefined),15000);
      pending={id,resolve:finish};
      try { window.webContents.send('desktop:restart-inspect',id); }
      catch { finish(undefined); }
    });
    const confirmed=await reviewRestart(read,opts=>active()?ask(opts):Promise.resolve(0),zh);
    return confirmed && active();
  }
  return {inspect,reset};
}
