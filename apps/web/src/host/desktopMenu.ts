import type { DesktopUpdateState, DesktopUpdaterBridge } from '@/types/desktop';

export function updateCommand(state:DesktopUpdateState,updater=window.agistackDesktop?.updater) {
  if (state.capability==='disabled' || state.phase==='unsupported' || state.reviewing ||
      state.phase==='checking' || state.phase==='downloading') return;
  // Older shells have no trusted inspection handshake. Keep the release link
  // available without asking those shells to stop the Host.
  if (state.phase==='downloaded' && !updater?.onRestartCheck) return state.releaseUrl?'update-release':undefined;
  if (state.phase==='downloaded') return state.capability==='auto' && !!state.downloadedVersion ? 'update-restart' : undefined;
  if (state.phase==='available') return state.capability==='auto' ? 'update-download' : 'update-release';
  return 'update-check';
}

let shell:{view:boolean; session:boolean; settings:boolean}|undefined;
let update:{state:DesktopUpdateState; run:(command:string)=>void}|undefined;
const workspace=new Set<AbortSignal>();
let previous='';
function synchronize() {
  const client=window.agistackDesktop;
  if (!client?.setMenuCommands) return;
  const list:string[]=[];
  if (shell) {
    list.push('open-settings');
    if (shell.session) list.push('new-session');
    if (shell.view) {
      list.push('command-palette');
      if (workspace.size) list.push('workspace-open','workspace-add');
    }
    const command=update && updateCommand(update.state);
    if (command) list.push(command);
  }
  const next=JSON.stringify(list);
  if (previous===next) return;
  previous=next;
  void client.setMenuCommands(list).catch(()=>{previous='';});
}

export function setMenuView(view?:typeof shell) {shell=view;synchronize();}
export function setMenuWorkspace(signal:AbortSignal) {
  if (signal.aborted) return;
  workspace.add(signal);
  signal.addEventListener('abort',()=>{workspace.delete(signal);synchronize();},{once:true});
  synchronize();
}
export function setMenuUpdate(action?:typeof update) {update=action;synchronize();}
export function runMenuUpdate(command:string) {
  if (shell && update && updateCommand(update.state)===command) update.run(command);
}

// A downloaded release can be replaced by a different track while a notice
// is open. The main process verifies the version again before stopping.
export function requestRestart(updater:DesktopUpdaterBridge,state:DesktopUpdateState) {
  if (updateCommand(state,updater)!=='update-restart') return Promise.resolve(false);
  return updater.installAndRestart(state.downloadedVersion!);
}
