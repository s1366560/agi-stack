import { act, fireEvent, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { render } from '@/integration/render';
import { ChatWorkbench } from '@/integration/views';
import { useSessionStore } from '@agistack/agent-runtime-ui/testing';

afterEach(()=>act(()=>useSessionStore.getState().reset()));

it('keeps composition, selection and focus when concurrent approvals arrive, without submitting a command', () => {
  const store = useSessionStore.getState();
  store.setActiveSession('approval-focus');
  const resolve=vi.fn(),send=vi.fn(),steer=vi.fn();
  render(<ChatWorkbench onSend={send} onSteer={steer} onCancel={vi.fn()} onFork={vi.fn()} onResolveApproval={resolve}/>);
  const input = screen.getByRole('textbox') as HTMLTextAreaElement;
  input.focus();
  fireEvent.compositionStart(input);
  fireEvent.change(input,{target:{value:'编辑中的意见'}});
  input.setSelectionRange(1,3);
  act(()=>store.setApprovals('approval-focus',['a','b'].map(call_id=>({
    session_id:'approval-focus',call_id,created_at_ms:1,tool_name:'bash',raw_arguments:'{}',
    reason:'Review',options:[],kind:'tool_approval',
  }))));
  expect(input).toHaveFocus();
  expect(input.selectionStart).toBe(1);
  expect(input.selectionEnd).toBe(3);
  fireEvent.keyDown(input,{key:'Enter',keyCode:229});
  fireEvent.compositionEnd(input);
  fireEvent.keyDown(input,{key:'Enter'});
  fireEvent.keyDown(document.body,{key:'Escape'});
  expect(input).toHaveValue('编辑中的意见');
  expect([resolve,send,steer].every(f=>!f.mock.calls.length)).toBe(true);
});
