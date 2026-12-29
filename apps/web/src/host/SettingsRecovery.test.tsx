import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { SchemaSettingsRenderer } from '@/host/SchemaSettingsRenderer';
import { hostApiClient } from '@/services/hostApiClient';
import { HttpError } from '@/services/httpBase';

const initial = {
  pluginId: 'demo.settings',
  pluginName: 'Example',
  schema: { properties: { label: { type: 'string' }, api_key: { type: 'string' }, limit: { type: 'number' } } },
  uiSchema: {}, secretFields: ['api_key'],
  value: { label: 'previous', limit: 1, api_key: '[REDACTED]' },
  revision: 1,
};

describe('versioned settings recovery', () => {
  afterEach(() => { vi.restoreAllMocks(); });

  it('never carries a stored or typed secret to a different scope, including after a merge', async () => {
    const onSave = vi.fn().mockRejectedValue(new HttpError(409, ''));
    const schema = { properties: { ...initial.schema.properties,
      api_key: { type: 'string', title: 'Access key', 'x-secret-scope': ['label'] } } };
    vi.spyOn(hostApiClient, 'getPluginConfigVersioned').mockResolvedValue({
      plugin_id: initial.pluginId, config: { ...initial.value, label: 'remote' }, revision: 2, patchRevision: 8,
    });
    render(<SchemaSettingsRenderer {...initial} schema={schema} patchRevision={6} onSave={onSave} />);
    const save = screen.getByRole('button', { name: 'Save Settings' });
    const label = screen.getByLabelText('label');
    const key = screen.getByLabelText('Access key');
    fireEvent.change(label, { target: { value: 'new' } });
    expect(save).toBeDisabled();
    expect(screen.getByRole('alert')).toHaveTextContent('Access key');
    fireEvent.change(label, { target: { value: 'previous' } });
    fireEvent.change(key, { target: { value: 'typed' } });
    expect(save).toBeEnabled();
    fireEvent.change(label, { target: { value: 'other' } });
    expect(save).toBeDisabled();
    fireEvent.change(label, { target: { value: 'previous' } });
    fireEvent.click(save);
    fireEvent.click(await screen.findByText('Merge my edits with latest'));
    await screen.findByDisplayValue('remote');
    expect(save).toBeDisabled();
    fireEvent.change(key, { target: { value: '' } });
    expect(save).toBeEnabled();
    expect(onSave).toHaveBeenCalledOnce();
  });

  it('checks privileged values against the reloaded base after a conflict', async () => {
    const onSave = vi.fn().mockRejectedValue(new HttpError(409, ''));
    vi.spyOn(hostApiClient, 'getPluginConfigVersioned').mockResolvedValue({
      plugin_id: initial.pluginId, config: { ...initial.value, label: 'restricted' }, revision: 2, patchRevision: 7,
    });
    render(<SchemaSettingsRenderer {...initial} uiSchema={{ label: { confirm_value: 'previous' } }}
      patchRevision={6} onSave={onSave} />);
    const save = screen.getByRole('button', { name: 'Save Settings' });
    fireEvent.change(screen.getByLabelText('label'), { target: { value: 'edit' } });
    fireEvent.click(save);
    fireEvent.click(await screen.findByText('Discard edits and reload'));
    fireEvent.change(await screen.findByDisplayValue('restricted'), { target: { value: 'previous' } });
    fireEvent.click(save);
    expect(screen.getByRole('dialog', { name: 'Confirm sensitive setting change' })).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(onSave).toHaveBeenCalledOnce();
  });

  it('allows closing after reverting the last field and resumes following newer snapshots', () => {
    const onSave = vi.fn();
    let canClose: () => boolean | string = () => false;
    const registerCloseGuard = (guard: typeof canClose) => {
      canClose = guard;
      return () => {};
    };
    const props = { ...initial, onSave, registerCloseGuard };
    const view = render(<SchemaSettingsRenderer {...props} />);
    const save = screen.getByRole('button', { name: 'Save Settings' });
    const label = screen.getByLabelText('label');
    fireEvent.change(label, { target: { value: 'temporary' } });
    expect(canClose()).not.toBe(true);
    fireEvent.change(label, { target: { value: initial.value.label } });
    expect(canClose()).toBe(true);
    expect(save).toBeDisabled();
    view.rerender(<SchemaSettingsRenderer {...props} revision={2} value={{ ...initial.value, label: 'newer' }} />);
    expect(label).toHaveValue('newer');
    fireEvent.change(screen.getByLabelText('api_key'), { target: { value: 'typed' } });
    fireEvent.change(label, { target: { value: 'temporary' } });
    fireEvent.change(label, { target: { value: 'newer' } });
    expect(canClose()).not.toBe(true);
    expect(save).toBeEnabled();
    expect(screen.getByLabelText('api_key')).toHaveValue('typed');
    expect(onSave).not.toHaveBeenCalled();
  });

  it('distinguishes malformed replies from invalid local JSON and verifies both revisions', async () => {
    const onSave = vi.fn().mockRejectedValue(new SyntaxError('truncated response'));
    render(<SchemaSettingsRenderer {...initial} schema={null} patchRevision={6} onSave={onSave} />);
    const save = screen.getByRole('button', { name: 'Save Settings' });
    const raw = screen.getByRole('textbox');
    fireEvent.change(raw, { target: { value: '{' } });
    fireEvent.click(save);
    expect(await screen.findByRole('alert')).toHaveTextContent('Enter a valid JSON');
    expect(onSave).not.toHaveBeenCalled();
    fireEvent.change(raw, { target: { value: '{"label":"edited"}' } });
    fireEvent.click(save);
    expect(await screen.findByRole('alert')).toHaveTextContent('Save status is unconfirmed');
    expect(save).toBeDisabled();
    vi.spyOn(hostApiClient, 'getPluginConfigVersioned').mockResolvedValue({
      plugin_id: initial.pluginId, config: initial.value, revision: 2,
    });
    fireEvent.click(screen.getByText('Discard edits and reload'));
    await waitFor(() => expect(raw).toBeEnabled());
    expect(save).toBeDisabled();
    expect(raw).toHaveValue('{"label":"edited"}');
  });

  it('preserves edits through refresh and requires reconciliation before a conflicting save', async () => {
    const onSave = vi.fn().mockRejectedValueOnce(new HttpError(409, '{"error":"private"}'))
      .mockResolvedValue({ config: { ...initial.value, label: 'mine', limit: 2 }, applied: true, revision: 3 });
    const next = { ...initial, revision: 2, value: { ...initial.value, limit: 2 } };
    const view = render(<SchemaSettingsRenderer {...initial} onSave={onSave} />);
    fireEvent.change(screen.getByLabelText('label'), { target: { value: 'mine' } });
    view.rerender(<SchemaSettingsRenderer {...next} onSave={onSave} />);
    expect(screen.getByLabelText('label')).toHaveValue('mine');
    fireEvent.click(screen.getByRole('button', { name: 'Save Settings' }));
    expect(onSave).toHaveBeenCalledWith(initial.pluginId, { ...initial.value, label: 'mine' }, 1, undefined);
    expect(await screen.findByRole('alert')).not.toHaveTextContent('private');
    expect(screen.getByRole('button', { name: 'Save Settings' })).toBeDisabled();
    vi.spyOn(hostApiClient, 'getPluginConfigVersioned').mockResolvedValue({
      plugin_id: initial.pluginId, config: next.value, revision: 2,
    });
    fireEvent.click(screen.getByRole('button', { name: 'Merge my edits with latest' }));
    await waitFor(() => expect(screen.getByLabelText('limit')).toHaveValue(2));
    expect(onSave).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole('button', { name: 'Save Settings' }));
    await waitFor(() => expect(onSave).toHaveBeenLastCalledWith(initial.pluginId, { ...next.value, label: 'mine' }, 2, undefined));
    expect(await screen.findByRole('status')).toHaveTextContent('Saved');
  });

  it('does not claim immediate activation or retain a submitted secret on success', async () => {
    const onSave = vi.fn().mockResolvedValue({ config: initial.value, applied: false, revision: 2 });
    render(<SchemaSettingsRenderer {...initial} onSave={onSave} />);
    fireEvent.change(screen.getByLabelText('api_key'), { target: { value: 'local-only-example' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save Settings' }));
    expect(await screen.findByRole('status')).toHaveTextContent(/activated/);
    expect(screen.getByLabelText('api_key')).toHaveValue('[REDACTED]');
    expect(localStorage.getItem('demo.settings')).toBeNull();
  });
});

it('shows the original and requested file access before widening it, never on restriction', async () => {
  const schema = {properties:{ mode: {type:'string',enum:['limited','full']}}};
  const uiSchema = {mode: { label:'File access', confirm_value:'full', confirm_help:'Processes can write outside the workspace.',
    option_labels:{limited:'Workspace only', full:'Full access'} }};
  const onSave = vi.fn(async (_id:string, config: Record<string,unknown>) => ({
    plugin_id:initial.pluginId, config, revision:2, patchRevision:9,
  }));
  render(<SchemaSettingsRenderer {...initial} schema={schema} uiSchema={uiSchema} value={{mode:'limited'}} onSave={onSave} />);
  const input = screen.getByRole('combobox',{name:'File access'});
  const save = screen.getByRole('button',{name:'Save Settings'});
  fireEvent.change(input,{target:{value:'full'}});
  fireEvent.click(save);
  expect(screen.getByRole('dialog')).toHaveTextContent(/Workspace only.*Full access.*outside the workspace/);
  expect(screen.getByText('Cancel')).toHaveFocus();
  fireEvent.keyDown(screen.getByRole('dialog'),{key:'Escape'});
  expect(onSave).not.toHaveBeenCalled();
  fireEvent.click(save);
  fireEvent.click(screen.getByText('Confirm'));
  await waitFor(()=>expect(save).toBeDisabled());
  expect(onSave).toHaveBeenCalledOnce();
  expect(input).toHaveDisplayValue('Full access');
  fireEvent.change(input,{target:{value:'limited'}});
  fireEvent.click(save);
  await waitFor(()=>expect(onSave).toHaveBeenCalledTimes(2));
  expect(screen.queryByRole('dialog')).toBeNull();
});

it('restores only permitted ordinary fields and never applies a draft after a server change', async()=>{
  const {recoveryStore} = await import('./useRecoveryStore');
  const store=recoveryStore('authorized',initial.pluginId,'form:settings');
  const drafts={open:()=>store};
  const onSave=vi.fn();
  const view=render(<SchemaSettingsRenderer {...initial} drafts={drafts} onSave={onSave}/>);
  fireEvent.change(screen.getByLabelText('label'),{target:{value:'resume'}});
  fireEvent.change(screen.getByLabelText('api_key'),{target:{value:'excluded'}});
  await waitFor(async()=>expect((await store.load()).draft).toContain('resume'));
  expect((await store.load()).draft).not.toContain('excluded');
  view.unmount();
  const same=render(<SchemaSettingsRenderer {...initial} drafts={drafts} onSave={onSave}/>);
  expect(await screen.findByDisplayValue('resume')).toBeInTheDocument();
  expect(screen.getByLabelText('api_key')).not.toHaveValue('excluded');
  same.unmount();
  render(<SchemaSettingsRenderer {...initial} revision={2} drafts={drafts} onSave={onSave}/>);
  expect(await screen.findByRole('alert')).toBeInTheDocument();
  expect(screen.getByRole('button',{name:'Save Settings'})).toBeDisabled();
  expect(onSave).not.toHaveBeenCalled();
});

it('only asks for a container image when needed and keeps unsaved input across switches', () => {
  const save = vi.fn();
  render(<SchemaSettingsRenderer {...initial} onSave={save} scope="tenant"
    focusTarget={{viewId: initial.pluginId, tab:'', params:{field:'image'}}}
    schema={{ properties: {
      backend: { type: 'string', title: 'Backend', enum: ['local', 'docker'] },
      image: { type: 'string', title: 'Image' },
    } }} uiSchema={{ image: { visible_when: { field: 'backend', equals: 'docker' } } }}
    value={{ backend: 'local', image: 'original' }} />);
  expect(screen.queryByLabelText('Image')).toBeNull();
  expect(screen.getByLabelText('Backend')).toHaveFocus();
  expect(screen.getByText('Choose docker under Backend to see Image.')).toBeVisible();
  const choose = (value: string) => fireEvent.change(screen.getByLabelText('Backend'), { target: {value} });
  const saveButton = screen.getByRole('button', {name: 'Save Settings'});
  choose('docker');
  choose('local');
  expect(saveButton).toBeDisabled();
  choose('docker');
  fireEvent.change(screen.getByLabelText('Image'), { target: {value: 'next'} });
  choose('local');
  expect(saveButton).toBeEnabled();
  expect(screen.queryByLabelText('Image')).toBeNull();
  choose('docker');
  expect(screen.getByLabelText('Image')).toHaveValue('next');
  expect(save).not.toHaveBeenCalled();
});
