import { describe, expect, it, vi } from 'vitest';
import { act, renderHook } from '@testing-library/react';
import { changesTab, reviewRequests, useChangesNavigation } from './navigation';
import { workspaceSnapshot } from './WorkspaceSnapshot';

const principal = { tenant_id:'default', user_id:'u', auth_method:'local_ipc', email:'', role:'user', permissions:['*'] };
const info = {revision:1,current_root:'/root',folders:[],recent_workspaces:[],workspaces:[]};
function access() {
  const controller = workspaceSnapshot();
  controller.set(info);
  return {profile:'desktop',principal,workspace:controller.source};
}

describe('opening changes', () => {
  it('carries an explicit root and never guesses a root for an ambiguous relative path', () => {
    expect(changesTab('lib.rs','/second').params).toEqual({path:'lib.rs',folderRoot:'/second'});
    expect(changesTab('lib.rs').params).toEqual({path:'lib.rs'});
    expect(changesTab().params).toBeUndefined();
  });

  it('keeps the target only for the active session, page and grant scope when the dock cannot open', () => {
    const navigate = vi.fn();
    const openTab = vi.fn(()=>false);
    const inputs = {...access(),page:true, sidebar:true, openTab, navigate, unavailable:vi.fn(), active:'chat', session:'s', grants:'g'};
    const {result,rerender} = renderHook(useChangesNavigation,{initialProps:inputs});
    act(()=>result.current.handleOpenChanges!('lib.rs','/second'));
    const active = 'agistack.deliverables:changes';
    expect(navigate).toHaveBeenCalledWith(active);
    rerender({...inputs,active});
    expect(result.current.params).toEqual({path:'lib.rs',folderRoot:'/second'});
    rerender({...inputs,active,session:'other'});
    expect(result.current.params).toBeUndefined();
    rerender({...inputs,active});
    expect(result.current.params).toBeUndefined();
    rerender({...inputs,page:false,sidebar:false});
    expect(result.current.handleOpenChanges).toBeUndefined();
  });

  it('leaves chat visible when the dock opens successfully', () => {
    const navigate = vi.fn();
    const openTab = vi.fn(()=>true);
    const {result} = renderHook(()=>useChangesNavigation({...access(),page:true,sidebar:true,openTab,navigate,
      unavailable:vi.fn(),active:'chat',session:'s',grants:'g'}));
    act(()=>result.current.handleOpenChanges!('a','/root'));
    expect(openTab).toHaveBeenCalledWith(changesTab('a','/root'));
    expect(navigate).not.toHaveBeenCalled();
  });
});

it('checks live workspace availability and the same authority required to inspect Git changes', () => {
  const controller = workspaceSnapshot();
  const props = {page:true,sidebar:true,active:'chat',session:'s',grants:'g',profile:'desktop',principal,
    openTab:vi.fn(),navigate:vi.fn(),unavailable:vi.fn(),workspace:controller.source};
  const {result,rerender} = renderHook(useChangesNavigation,{initialProps:props});
  expect(result.current.handleOpenChanges).toBeUndefined();
  act(()=>controller.set(info));
  expect(result.current.handleOpenChanges).toBeTypeOf('function');
  rerender({...props,principal:{...principal,tenant_id:'other'}});
  expect(result.current.handleOpenChanges).toBeUndefined();
  rerender({...props,principal:{...principal,auth_method:'jwt',role:'owner'}});
  expect(result.current.handleOpenChanges).toBeUndefined();
  rerender({...props,profile:'cloud',principal:{...principal,auth_method:'jwt',role:'superadmin'}});
  expect(result.current.handleOpenChanges).toBeTypeOf('function');
  act(()=>controller.set(null));
  expect(result.current.handleOpenChanges).toBeUndefined();
});

it('keeps a review hint out of the layout and binds it only to the intended tab revision', () => {
  const requests = reviewRequests();
  const request = changesTab('same.txt','/private');
  const sent = requests.open('first',request);
  expect(JSON.stringify(sent)).not.toMatch(/private|same\.txt/);
  const tab = {id:'review',revision:2,params:sent.params};
  const read = (value=tab) => requests.resolve(request.entryId,value);
  expect(read()).toEqual(request.params);
  expect(read()).toEqual(request.params);
  expect(read({...tab,id:'reopened'})).toBeUndefined();
  expect(read({...tab,revision:3})).toBeUndefined();
  expect(read({...tab,params:request.params})).toBeUndefined();
  const other = {entryId:'workspace:files',params:{path:'main.rs',folderRoot:'/repo'}};
  expect(requests.open('other',other)).toBe(other);
  expect(requests.resolve(other.entryId,{...tab,params:other.params})).toBe(other.params);
  const next = requests.open('second',changesTab('same.txt','/repo'));
  expect(read({...tab,revision:4,params:next.params})).toEqual({path:'same.txt',folderRoot:'/repo'});
  expect(requests.open('generic',changesTab()).params).toEqual({});
  expect(read({...tab,revision:4,params:next.params})).toBeUndefined();
});
