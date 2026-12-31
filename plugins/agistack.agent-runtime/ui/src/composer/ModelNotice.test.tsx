import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { ModelNotice } from './ModelNotice';

const model=vi.hoisted(()=>({modelState:'unknown',refreshModel:vi.fn()}));
vi.mock('../AgentRuntimeContext',()=>({useAgentRuntime:()=>model}));
vi.mock('@agistack/plugin-ui-sdk',()=>({useI18n:()=>({locale:'en',t:(key:string)=>key})}));
vi.mock('../ports',()=>({useAgentPorts:()=>({canConfigureModel:true})}));
afterEach(cleanup);

it('only prompts when the runtime confirms setup is needed, without marking a settings visit complete',()=>{
  const configure=vi.fn();
  const notice=<ModelNotice draft="draft" configure={configure}/>;
  const ui=render(notice);
  expect(ui.container.textContent).toBe('');
  model.modelState='unavailable';
  ui.rerender(<ModelNotice draft="draft" configure={configure}/>);
  fireEvent.click(screen.getByText('Configure model'));
  expect(configure).toHaveBeenCalledOnce();
  expect(screen.getByRole('status').textContent).toContain('No model confirmed');
  model.modelState='echo';
  ui.rerender(notice);
  expect(screen.getByText('Try echo')).toBeTruthy();
  model.modelState='ready';
  ui.rerender(<ModelNotice draft="draft" configure={configure}/>);
  expect(ui.container.textContent).toBe('');
});
