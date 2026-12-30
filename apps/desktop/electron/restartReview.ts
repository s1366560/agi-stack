import { randomUUID } from 'node:crypto';

type Inspection = {token:string; items:string[]; blocked:boolean};
type Dialog = (options:Electron.MessageBoxOptions)=>Promise<number>;

function valid(report:unknown):report is Inspection {
  const value=report as Inspection;
  return typeof value?.blocked === 'boolean' && typeof value.token === 'string' && !!value.token &&
    value.token.length <= 100 && Array.isArray(value.items) && value.items.length <= 100 &&
    value.items.every(item=>typeof item==='string' && item.length<=160 && !!item.trim() && !/[\p{Cc}\p{Cf}]/u.test(item));
}

export type ReviewScope = 'desktop-update' | 'host-restart' | 'page-reload';

// A user decision covers one inspection only. Never reuse it across a page
// replacement, a changed set of processes, or newly unsaved work.
export async function reviewRestart(
  read:()=>unknown, ask:Dialog, zh:boolean, scope:ReviewScope='desktop-update',
):Promise<boolean> {
  const isReload = scope === 'page-reload';
  const isHostRestart = scope === 'host-restart';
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
      ? (isReload ? (zh?'现在无法安全重新加载':'Reload is not ready') : (zh?'现在无法安全重启':'Restart is not ready'))
      : isReload
        ? (zh?'要重新加载当前窗口吗？':'Reload window now?')
        : isHostRestart
          ? (zh?'要停止以下工作并重启后端服务吗？':'Stop this work and restart the backend service?')
          : (zh?'要停止以下工作并重启更新吗？':'Stop this work and restart to update?');
    const warning=blocked
      ? (isReload ? (zh?'请等待当前操作完成后再重新加载。':'Wait for work to finish, then try reloading again.')
        : isHostRestart ? (zh?'请等待操作完成或重新检查状态，再尝试重启。':'Wait for work to finish or check its status, then try restarting again.')
        : (zh?'请等待操作完成或重新检查状态，再尝试更新。':'Wait for work to finish or check its status, then try again.'))
      : isReload
        ? (zh?'未保存的编辑可能丢失，后台终端和任务将继续运行。':'Unsaved edits may be lost. Background terminals and jobs keep running.')
        : isHostRestart
          ? (zh?'本地进程将停止，未保存的编辑可能丢失。':'Local processes will stop. Unsaved edits may be lost.')
          : (zh?'本地进程将停止，未保存的编辑可能丢失。更新不会替你审批。':'Local processes will stop. Unsaved edits may be lost. Updating will not approve requests.');
    const title = isReload
      ? (zh?'重新加载窗口':'Reload Window')
      : isHostRestart
        ? (zh?'重启后端服务':'Host Restart')
        : (zh?'桌面更新':'Desktop Update');
    const confirmLabel = isReload ? (zh?'仍然重新加载':'Reload anyway') : (zh?'停止并重启':'Stop and restart');
    const response=await ask({
      type:'warning',title,message,
      detail:[...lines,warning].join('\n'), defaultId:0,cancelId:0,noLink:true,
      buttons:blocked?[later]:[later,confirmLabel],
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
  let activeInspect=false;
  let pending:{id:string; resolve:(value:unknown)=>void}|undefined;
  ipc.handle('desktop:restart-report',(event,id,value)=>{
    verify(event);
    if (pending && pending.id===id) pending.resolve(value);
  });
  function reset() {
    generation++;
    pending?.resolve(undefined);
  }
  async function inspect(
    window:Electron.BrowserWindow, ask:Dialog, zh:boolean, scope:ReviewScope='desktop-update',
  ) {
    if (activeInspect) return false;
    activeInspect=true;
    try {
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
        try { window.webContents.send('desktop:restart-inspect',id,scope); }
        catch { finish(undefined); }
      });
      const confirmed=await reviewRestart(read,opts=>active()?ask(opts):Promise.resolve(0),zh,scope);
      return confirmed && active();
    } finally {
      activeInspect=false;
    }
  }
  return {inspect,reset};
}
