import '@testing-library/jest-dom/vitest';
import { fireEvent, render, screen, within } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { AcpSelection, sharingTargets } from './AcpSelection';
import { Connections } from './Connections';
import { draftBot, type BotClient } from './client';
import type { BotAcpPaths } from '@agistack/bot-contracts/generated/BotAcpPaths';

const first = { target: 'acp:one', transport: 'docker_stdio', workspace: 'changes', allow_network: true, binding: 'image-one' };
const other = { ...first, target: 'acp:two', binding: 'image-two', allow_network: false };
const bot = { ...draftBot(), id: 'a', version: 3, autonomous: false, workspace: 'repo', tools: ['read', 'write'],
  targets: ['agent:default', first.target, other.target], acp_grants: [first, other] };

it('separates workspace and external agents, allowing only revocation for an unavailable endpoint', () => {
  const patch = vi.fn();
  const catalog = { root: '/repo', tools: bot.tools, targets: bot.targets, endpoints: [first, { ...other, available: false }] };
  const props = { bots: [bot], patch, catalog, moved: false, suggested: [] };
  const { rerender } = render(<Connections {...props} value={bot} />);
  const local = within(screen.getByRole('group', { name: 'Workspace agents' }));
  expect(local.getByRole('checkbox', { name: 'agent:default' })).toBeChecked();
  expect(local.getByText(/private session/)).toBeVisible();
  const external = within(screen.getByRole('group', { name: 'External agents' }));
  expect(external.getByText(/delegated message/)).toBeVisible();
  expect(external.getByRole('checkbox', { name: other.target })).toBeEnabled();
  expect(external.queryByLabelText(/Workspace access.*acp:two/)).toBeNull();
  rerender(<Connections {...props} value={{ ...bot, targets: [], acp_grants: [] }} />);
  expect(screen.getByRole('checkbox', { name: other.target })).toBeDisabled();
  expect(screen.getByRole('checkbox', { name: first.target })).toBeEnabled();
});

it('clears paths, approvals and preview on recipient changes or revocation and never redirects to another grant', async () => {
  const previewAcp = vi.fn(async (request: BotAcpPaths) => ({
    request, bot_version: 3, binding: 'snapshot', workspace: 'changes', allow_network: false, files: [],
  }));
  const send = vi.fn();
  const props = { client: { previewAcp } as unknown as BotClient, send, close: vi.fn() };
  const { rerender } = render(<AcpSelection bot={bot} {...props} />);
  const choose = (value: string) => fireEvent.change(screen.getByLabelText('Recipient'), { target: { value } });
  expect(screen.getByLabelText('Recipient')).toHaveValue('');
  choose(first.target);
  fireEvent.change(screen.getByLabelText(/Find a file/), { target: { value: 'notes.md' } });
  fireEvent.click(screen.getByText('Add path'));
  fireEvent.click(screen.getByLabelText('Allow edits to notes.md'));
  fireEvent.change(screen.getByLabelText(/New paths/), { target: { value: 'out.md' } });
  choose(other.target);
  expect(screen.queryByText('notes.md')).toBeNull();
  expect(screen.getByLabelText(/New paths/)).toHaveValue('');
  expect(screen.getByRole('button', { name: /Preview sharing/ })).toBeDisabled();
  fireEvent.change(screen.getByLabelText(/New paths/), { target: { value: 'safe.md' } });
  fireEvent.click(screen.getByRole('button', { name: /Preview sharing/ }));
  await screen.findByText('Confirm and send');
  expect(previewAcp).toHaveBeenCalledWith({ bot_id: 'a', target: other.target, paths: [], editable: [], create: ['safe.md'] });
  rerender(<AcpSelection bot={{ ...bot, version: 4, targets: [first.target], acp_grants: [first] }} {...props} />);
  expect(screen.queryByText('Confirm and send')).toBeNull();
  expect(screen.getByLabelText('Recipient')).toHaveValue('');
  expect(screen.getByRole('alert')).toHaveTextContent(/changed/);
  expect(send).not.toHaveBeenCalled();
});

it('does not offer file sharing for disabled or archived Bots', () => {
  expect(sharingTargets({ ...bot, disabled: true })).toEqual([]);
  expect(sharingTargets({ ...bot, archived: true })).toEqual([]);
});
