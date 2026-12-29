import {expect,it,vi} from 'vitest';
import {runMenuUpdate,setMenuUpdate,setMenuView,setMenuWorkspace,updateCommand} from './desktopMenu';
import type {DesktopUpdateState} from '@/types/desktop';

it('shares availability with the menu, rejects stale update actions and revokes the final workspace listener',()=>{
  const publish=vi.fn().mockResolvedValue(true);
  const run=vi.fn();
  const commands=()=>publish.mock.calls.at(-1)?.[0];
  const lifetime=new AbortController();
  window.agistackDesktop={getInfo:vi.fn(),openExternal:vi.fn(),setMenuCommands:publish};
  const state={phase:'idle',capability:'auto'} as DesktopUpdateState;
  try {
    setMenuUpdate({state,run});
    setMenuView({view:true,session:true,settings:false});
    expect(commands()).toContain('update-check');
    setMenuWorkspace(lifetime.signal);
    expect(commands()).toContain('workspace-open');
    lifetime.abort();
    expect(commands()).not.toContain('workspace-open');
    setMenuView({view:false,session:false,settings:true});
    expect(commands()).toContain('update-check');
    expect(commands()).not.toContain('new-session');
    setMenuUpdate({state:{...state,phase:'available'},run});
    expect(commands()).toContain('update-download');
    runMenuUpdate('update-check');
    expect(run).not.toHaveBeenCalled();
    runMenuUpdate('update-download');
    expect(run).toHaveBeenCalledOnce();
    expect(updateCommand({...state,phase:'checking'})).toBeUndefined();
    expect(updateCommand({...state,capability:'disabled'})).toBeUndefined();
    expect(updateCommand({...state,phase:'available',capability:'notify-only'})).toBe('update-release');
    setMenuUpdate({state:{...state,reviewing:true},run});
    expect(commands()).not.toContain('update-download');
    setMenuView();
    expect(commands()).toEqual([]);
  } finally {
    lifetime.abort();
    setMenuUpdate();
    setMenuView();
    delete window.agistackDesktop;
  }
});
