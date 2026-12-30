import { fireEvent,render,screen } from '@testing-library/react';
import { expect,it,vi } from 'vitest';
import { SchemaSettingsRenderer } from './SchemaSettingsRenderer';

const props = {
  pluginId:'demo.sidecar',pluginName:'Code service',secretFields:[],revision:1,onSave:vi.fn(),
  schema:{properties:{language:{type:'string'}}},value:{language:''},
  uiSchema:{status_path:'/status',language:{label:'Code language',allow_custom:true,
    option_labels:{'':'Automatic',typescript:'TypeScript'}}},
};

it('shows the selected program and an actionable missing-program status from the scoped read route',async () => {
  const selection={language:'typescript',executable:'typescript-language-server'};
  const fetch = vi.fn().mockResolvedValueOnce({mode:'mcp_sidecar',servers:[{
    connected:true,program_status:{...selection,state:'selected'},
  }]}).mockResolvedValue({mode:'mcp_sidecar',servers:[{
    connected:false,program_status:{...selection,state:'missing_program'},
  }]});
  const view=render(<SchemaSettingsRenderer {...props} routes={{fetch}}/>);
  expect(await screen.findByText(/Selected for this workspace.*typescript-language-server/)).toBeVisible();
  expect(fetch).toHaveBeenCalledWith('/status',expect.objectContaining({method:'GET'}));
  fireEvent.change(screen.getByRole('combobox',{name:'Code language'}),{target:{value:'typescript'}});
  fireEvent.click(screen.getByRole('button',{name:'Save Settings'}));
  expect(props.onSave).toHaveBeenCalledWith('demo.sidecar',{language:'typescript'},1,undefined);
  view.rerender(<SchemaSettingsRenderer {...props} routes={{fetch}} value={{language:'custom-id'}} revision={2}/>);
  expect(await screen.findByText(/Cannot run typescript-language-server.*Install it/)).toBeVisible();
  expect(screen.getByLabelText('Custom Code language')).toHaveValue('custom-id');
});
it('never makes a manifest-supplied request to another route or a read-only control',()=>{
  const fetch=vi.fn();
  const view=render(<SchemaSettingsRenderer {...props} routes={{fetch}} uiSchema={{status_path:'/../other/status'}}/>);
  view.rerender(<SchemaSettingsRenderer {...props} readOnly routes={{fetch}}/>);
  expect(fetch).not.toHaveBeenCalled();
});

it('reports browser bridge connectivity without a language program or raw diagnostics', async()=>{
  const fetch = vi.fn().mockResolvedValueOnce({mode:'mcp_sidecar',servers:[{
    connected:true,tool_count:7,
  }]}).mockResolvedValue({mode:'mcp_sidecar',servers:[{connected:false,error:'private-path'}]});
  render(<SchemaSettingsRenderer {...props} routes={{fetch}}/>);
  await screen.findByText('Connected · 7 tools');
  fireEvent.click(screen.getByRole('button',{name:/Check again/i}));
  await screen.findByText('Disconnected. Check the connection settings and try again.');
  expect(screen.queryByText(/private-path/)).toBeNull();
});

it('distinguishes ongoing indexing from missing results and only offers custom programs on demand', async()=>{
  const fetch = vi.fn().mockResolvedValue({mode:'mcp_sidecar',servers:[{
    connected:true,error:'indexing',
  }]});
  render(<SchemaSettingsRenderer {...props} routes={{fetch}}
    schema={{properties:{command:{type:'string'}}}}
    uiSchema={{status_path:'/status',command:{label:'Custom program',advanced:true}}}/>);
  await screen.findByText('Indexing the workspace. Check again when indexing finishes.');
  expect(screen.queryByLabelText('Custom program')).toBeNull();
  fireEvent.click(screen.getByRole('button',{name:'Advanced settings'}));
  expect(screen.getByLabelText('Custom program')).toBeVisible();
});

it('automatically exposes the program input when the selected language has no standard program',async()=>{
  const fetch=vi.fn().mockResolvedValue({mode:'mcp_sidecar',servers:[{connected:true,tool_count:1}]});
  render(<SchemaSettingsRenderer {...props} routes={{fetch}}
    schema={{properties:{language:{type:'string'},command:{type:'string'}}}}
    uiSchema={{...props.uiSchema,command:{label:'Custom program',advanced:true}}} value={{language:'other-id'}}/>);
  await screen.findByLabelText('Custom Code language');
  expect(screen.getByLabelText('Custom program')).toBeVisible();
});
