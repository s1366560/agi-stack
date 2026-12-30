import { describe, expect, it, vi } from 'vitest';
import { act, renderHook } from '@testing-library/react';
import { changesTab, useChangesNavigation } from './navigation';

describe('opening changes', () => {
  it('carries an explicit root and never guesses a root for an ambiguous relative path', () => {
    expect(changesTab('lib.rs','/second').params).toEqual({path:'lib.rs',folderRoot:'/second'});
    expect(changesTab('lib.rs').params).toEqual({path:'lib.rs'});
    expect(changesTab().params).toBeUndefined();
  });

  it('keeps the target only for the active session, page and grant scope when the dock cannot open', () => {
    const navigate = vi.fn();
    const openTab = vi.fn(()=>false);
    const inputs = {page:true, sidebar:true, openTab, navigate, unavailable:vi.fn(), active:'chat', session:'s', grants:'g'};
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
    const {result} = renderHook(()=>useChangesNavigation({page:true,sidebar:true,openTab,navigate,
      unavailable:vi.fn(),active:'chat',session:'s',grants:'g'}));
    act(()=>result.current.handleOpenChanges!('a','/root'));
    expect(openTab).toHaveBeenCalledWith(changesTab('a','/root'));
    expect(navigate).not.toHaveBeenCalled();
  });
});
