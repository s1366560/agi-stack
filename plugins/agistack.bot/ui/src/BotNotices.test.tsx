import '@testing-library/jest-dom/vitest';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { UiSurfaceProvider, type PluginNotice } from '@agistack/plugin-ui-sdk';
import type { BotSnapshot } from '@agistack/bot-contracts/generated/BotSnapshot';
import { BotHeaderAction } from './BotHeaderAction';
import { botNotices } from './botNotices';
import { draftBot } from './client';
import { task } from './fixtures';
import { OfferedCapabilities } from './Evidence';
import { FailureNotice, failureHint } from './FailureNotice';
import { RecoveryActions } from './RecoveryActions';
import { Section, TaskState } from './TaskFeed';

function setup(fetch?: (path: string, init?: RequestInit) => Promise<unknown>) {
  const publishNotice = vi.fn<(notice: PluginNotice) => void>();
  const withdrawNotice = vi.fn();
  const navigate = vi.fn();
  const { sdk } = createTestUiSdk('agistack.bot', {fetch, ui: {publishNotice,withdrawNotice,navigate}});
  sdk.auth.getPrincipal = () => ({tenant_id:'tenant',project_id:'default',user_id:'user',role:'member',email:'',permissions:['agistack.bot:use'],auth_method:'cloud'});
  return {sdk, publishNotice, withdrawNotice, navigate};
}
const bot = {...draftBot(), id:'host', name:'private-bot'};
const failed = task({state:'failed', task_id:'private-id', objective:'private-path'});
const data: BotSnapshot = {revision:1, bots:[bot], rooms:[], messages:[], tasks:[failed]};

describe('Bot notice lifecycle', () => {
  afterEach(() => { vi.useRealTimers(); });
  it('does not poll or offer a workspace without a Bot grant', () => {
    const fetch = vi.fn();
    const {sdk} = setup(fetch);
    const user = sdk.auth.getPrincipal()!;
    sdk.auth.getPrincipal = () => ({...user, permissions:['agistack.bot:admin']});
    const open = vi.fn();
    const view = render(<BotHeaderAction sdk={sdk} open={open} />);
    expect(screen.queryByRole('button')).toBeNull();
    sdk.auth.getPrincipal = () => null;
    view.rerender(<BotHeaderAction sdk={sdk} indicator={{unread:3,pending:2}} open={open} />);
    expect(screen.queryByRole('button')).toBeNull();
    expect(fetch).not.toHaveBeenCalled();
    sdk.auth.getPrincipal = () => ({...user, permissions:[], auth_method:'local_ipc'});
    view.rerender(<BotHeaderAction sdk={sdk} indicator={{unread:3,pending:2}} open={open} />);
    expect(screen.getByRole('button')).toHaveAccessibleName(/3 unread/);
    expect(fetch).not.toHaveBeenCalled();
  });

  it.each([401,403])('retires stale actions and stops polling after access denial %s', async status => {
    vi.useFakeTimers();
    const fetch = vi.fn().mockRejectedValueOnce({status:503}).mockRejectedValue({status});
    const {sdk,publishNotice,withdrawNotice,navigate} = setup(fetch);
    const open = vi.fn();
    const view = render(<BotHeaderAction sdk={sdk} open={open} />);
    await act(() => vi.advanceTimersByTimeAsync(0));
    const button = screen.getByRole('button',{name:/check connection/i});
    button.click();
    expect(open).toHaveBeenCalledOnce();
    const notice = publishNotice.mock.calls[0][0];
    await act(() => vi.advanceTimersByTimeAsync(15000));
    expect(screen.queryByRole('button')).toBeNull();
    expect(fetch).toHaveBeenCalledTimes(2);
    expect(withdrawNotice).toHaveBeenCalledWith(notice.id,'removed');
    notice.action!.run();
    expect(navigate).not.toHaveBeenCalled();
    view.unmount();
  });

  it('honors denial and transient states from a separate workspace document', () => {
    const fetch = vi.fn();
    const {sdk} = setup(fetch);
    const view = render(<BotHeaderAction sdk={sdk} indicator={{unread:0,pending:0,state:'denied'}} open={vi.fn()} />);
    expect(screen.queryByRole('button')).toBeNull();
    view.rerender(<BotHeaderAction sdk={sdk} indicator={{unread:5,pending:1,state:'offline'}} open={vi.fn()} />);
    expect(screen.getByRole('button',{name:/5 unread.*check connection/i})).toBeEnabled();
    expect(fetch).not.toHaveBeenCalled();
  });

  it('preserves unread and approval counts through transient failures, then clears one badge', async () => {
    vi.useFakeTimers();
    let offline = false;
    const {sdk, publishNotice, withdrawNotice} = setup(async path => {
      if (offline) throw new Error('private-path');
      return path === '/status' ? {revision:1, unread:1,pending_approvals:3} : {...data,tasks:[]};
    });
    const view = render(<BotHeaderAction sdk={sdk} open={vi.fn()} />);
    await act(() => vi.advanceTimersByTimeAsync(0));
    offline = true;
    await act(() => vi.advanceTimersByTimeAsync(10000));
    expect(screen.getByRole('button')).toHaveAccessibleName(/1 unread.*3 pending approvals/);
    expect(publishNotice).toHaveBeenCalledTimes(1);
    expect(JSON.stringify(publishNotice.mock.calls)).not.toContain('private');
    offline = false;
    await act(() => vi.advanceTimersByTimeAsync(5000));
    expect(withdrawNotice).toHaveBeenCalledWith(publishNotice.mock.calls[0][0].id,'resolved');
    view.unmount();
  });

  it('reads only lightweight counters before the host grants the signed page lease', async () => {
    const fetch = vi.fn(async (path:string) => path === '/status' ? {revision:1,unread:1,pending_approvals:1} : data);
    const {sdk,publishNotice} = setup(fetch);
    const view = render(<BotHeaderAction sdk={sdk} open={vi.fn()} />);
    await screen.findByRole('button',{name:/1 unread/});
    expect(fetch.mock.calls.map(([path]) => path)).toEqual(['/status']);
    expect(publishNotice).not.toHaveBeenCalled();
    view.unmount();
  });

  it('ignores old failures, follows a new failure, and retires stale actions', () => {
    const {sdk, publishNotice, navigate, withdrawNotice} = setup();
    const notices = botNotices(sdk);
    notices.snapshot({...data, revision:0, tasks:[task({state:'waiting_approval'}),task({task_id:'old',state:'failed'})]});
    expect(publishNotice).not.toHaveBeenCalled();
    notices.snapshot(data);
    expect(publishNotice).toHaveBeenCalledTimes(1);
    const notice = publishNotice.mock.calls[0][0];
    expect(JSON.stringify(notice)).not.toContain('private');
    notice.action!.run();
    expect(navigate).toHaveBeenCalledWith('agistack.bot:workspace');
    const receive = vi.fn();
    const close = notices.mount(receive);
    expect(receive).toHaveBeenCalledWith(expect.objectContaining({conversation:'bot:host',taskId:'private-id'}));
    notices.visible('bot:host');
    notices.snapshot(data);
    expect(publishNotice.mock.lastCall![0]).toMatchObject({id:notice.id,inline:true});
    close();
    expect(publishNotice.mock.lastCall![0]).toMatchObject({id:notice.id,inline:false});
    notices.snapshot({...data, revision:2, tasks:[{...failed, successor_id:"next"}]});
    expect(withdrawNotice).toHaveBeenCalledWith(notice.id,'resolved');
    notice.action!.run();
    expect(navigate).toHaveBeenCalledTimes(1);
  });

  it('isolates owner changes, ignores muted tasks and never auto-resolves an uncertain delivery on close', () => {
    const {sdk,publishNotice,withdrawNotice,navigate} = setup();
    const notices = botNotices(sdk);
    notices.snapshot({...data,bots:[{...bot, muted:true}]});
    expect(publishNotice).not.toHaveBeenCalled();
    const close = notices.mount(vi.fn());
    notices.visible('bot:host');
    notices.delivery('bot:host','private-id',true);
    close();
    const notice = publishNotice.mock.lastCall![0];
    expect(notice.inline).toBe(false);
    expect(withdrawNotice).not.toHaveBeenCalled();
    sdk.auth.getPrincipal = () => ({tenant_id:'tenant',project_id:'other',user_id:'user',role:'',email:'',permissions:[],auth_method:''});
    botNotices(sdk);
    expect(withdrawNotice).toHaveBeenCalledWith(notice.id,'removed');
    notice.action!.run();
    expect(navigate).not.toHaveBeenCalled();
  });

  it('groups uncertain messages by chat, closes only the last receipt and localizes summaries', () => {
    const publishNotice = vi.fn<(notice:PluginNotice) => void>();
    const withdrawNotice = vi.fn();
    const {sdk} = createTestUiSdk('agistack.bot',{scope:{locale:'zh-CN'},ui:{publishNotice,withdrawNotice}});
    const notices = botNotices(sdk);
    notices.delivery('bot:host','first',true);
    notices.delivery('bot:host','second',true);
    expect(publishNotice).toHaveBeenCalledTimes(1);
    expect(publishNotice.mock.calls[0][0].title).toBe('Bot 消息投递待确认');
    notices.delivery('bot:host','first',false);
    expect(withdrawNotice).not.toHaveBeenCalled();
    notices.delivery('bot:host','second',false);
    expect(withdrawNotice).toHaveBeenCalledWith(publishNotice.mock.calls[0][0].id,'resolved');
  });

  it('drops stale observer responses across a rapid workspace open and close', async () => {
    let finish!: (value:BotSnapshot) => void;
    const stale = new Promise<BotSnapshot>(resolve => {finish=resolve;});
    const fetch = vi.fn(async (path:string) => path === '/status' ? {revision:1,unread:1,pending_approvals:0} : stale);
    const {sdk,publishNotice} = setup(fetch);
    Object.assign(sdk,{execution:{id:'lease',generation:'first'}});
    const view = render(<BotHeaderAction sdk={sdk} open={vi.fn()} />);
    await waitFor(() => expect(fetch).toHaveBeenCalledTimes(2));
    const notices = botNotices(sdk);
    const close = notices.mount(vi.fn());
    notices.snapshot({...data, revision:2, tasks:[]});
    close();
    await act(async () => finish(data));
    expect(publishNotice).not.toHaveBeenCalled();
    view.unmount();
  });

  it.each([
    ['TOOL_FAILED', '工具执行失败。', 'Tool execution failed.'],
    ['DELEGATION_FAILED', '委派任务执行失败。', 'The delegated task failed.'],
    ['DELEGATION_TIMED_OUT', '委派任务执行超时。', 'The delegated task timed out.'],
    ['DELEGATION_ORPHANED', '委派任务中断，未返回最终结果。', 'The delegated task was interrupted before it returned a final result.'],
  ])('describes %s in both locales without a manual review prompt', (code, zh, en) => {
    expect(failureHint({ code, domain: code === 'TOOL_FAILED' ? 'tool' : 'coordination',
      severity: 'error', effect: 'unknown', diagnostic_id: 'd', actions: [] })).toEqual([zh, en]);
  });

  it('distinguishes unrecorded capabilities, zero direct tools and bound workspaces', () => {
    const view = render(<OfferedCapabilities task={failed} />);
    expect(view.container).toBeEmptyDOMElement();
    const caps = { direct_tools: 0, workspace_tools: [], delegation_targets: 1, workspace_bound: false };
    view.rerender(<OfferedCapabilities task={{ ...failed, offered_capabilities: caps }} />);
    expect(screen.getByText(/Direct tools offered: 0.*Delegation targets: 1.*No workspace bound/)).toBeVisible();
    view.rerender(<OfferedCapabilities task={{ ...failed, offered_capabilities: {
      ...caps, direct_tools: 2, workspace_tools: ['read', 'list'], workspace_bound: true,
    } }} />);
    expect(screen.getByText(/Direct tools offered: 2.*read, list.*Workspace bound/)).toBeVisible();
  });

  it('distinguishes app consent from macOS recording and accessibility permissions', () => {
    render(<FailureNotice compact source={{stage:'tool', code:'CUA_APP_CONSENT_REQUIRED',
      tool:'private-bundle-id', partial:false, retryable:false}} />);
    expect(screen.getByText(/CUA_APP_CONSENT_REQUIRED.*target app needs your consent/)).toBeVisible();
    expect(document.body.textContent).not.toMatch(/private-bundle-id|screen recording|accessibility/i);
  });

  it('shows source and missing review together while rejecting private source fields', () => {
    const failure = {domain:'coordination',severity:'error',effect:'unknown',code:'REQUIRED_REVIEW_MISSING',
      diagnostic_id:'12345678-abcd-4321-8abc-999999999999',actions:[]} as const;
    const source = {stage:'model',code:'PROVIDER_FAILURE',diagnostic_id:'LLM-0123456789abcdef01234567',
      step:10,completed_calls:105,partial:false,retryable:false};
    const view = render(<FailureNotice failure={{...failure,actions:[]}} source={source} />);
    expect(screen.getByText(/A required review is missing/)).toBeVisible();
    expect(screen.getByText(/Agent model.*PROVIDER_FAILURE/)).toBeVisible();
    expect(document.body.textContent).toContain('105');
    fireEvent.click(screen.getByText('View diagnostic'));
    expect(document.body.textContent).toContain(source.diagnostic_id);
    view.rerender(<FailureNotice source={{...source,code:'PRIVATE_KEY',diagnostic_id:'private-data'}} />);
    expect(document.body.textContent).not.toContain('PRIVATE_KEY');
    expect(document.body.textContent).not.toContain('private-data');
  });

  it('keeps unrecognized diagnostics private and requires confirmation for risky retries', () => {
    const failure = {domain:'model',severity:'error',effect:'unknown',code:'constructor',diagnostic_id:'private-path',actions:[]} as const;
    const current = task({state:'failed',failure:{...failure,actions:[]},result:'private-path'});
    const control = vi.fn();
    render(<><FailureNotice failure={current.failure} />
      <RecoveryActions task={current} tasks={[current]} control={control} bots={[bot]} settings={vi.fn()} reply={vi.fn()} /></>);
    expect(screen.getByText('Task incomplete')).toBeVisible();
    fireEvent.click(screen.getByRole('button', {name:'Retry'}));
    expect(screen.getByRole('dialog')).toBeVisible();
    expect(document.body.textContent).not.toContain('private');
    expect(control).not.toHaveBeenCalled();
  });

  it('resolves TaskFeed labels through typed i18n keys in en, zh-CN, and host overrides', () => {
    const blocked = task({
      task_id: 'blocked-1',
      state: 'waiting_input',
      blocked_tool: 'bash',
      revision: 3,
      failure: { domain: 'permission', severity: 'error', effect: 'none', code: 'POLICY_DENIED', diagnostic_id: 'd1', actions: [] },
    });
    const surface = (locale: string, t: (key: string) => string = (k) => k) => ({
      i18n: {
        locale,
        t,
        formatDuration: (ms: number) => `${ms}ms`,
        formatRelativeTime: (ts: number) => String(ts),
      },
      Outlet: ({ children, fallback }: { children?: React.ReactNode; fallback?: React.ReactNode }) => children ?? fallback ?? null,
    });
    const hostOverride = render(
      <UiSurfaceProvider value={surface('en', (k) => k === 'bot.taskFeed.checkPermissions' ? 'HOST_CHECK_PERMS' : k)}>
        <TaskState task={blocked} bots={[bot]} />
      </UiSurfaceProvider>,
    );
    expect(screen.getByText('HOST_CHECK_PERMS')).toBeInTheDocument();
    hostOverride.unmount();

    const zhFeed = render(
      <UiSurfaceProvider value={surface('zh-CN')}>
        <Section
          title="待处理"
          prompts={new Map()}
          data={{ ...data, tasks: [blocked], activity_reads: {} }}
          tasks={[{ root: blocked, primary: blocked, members: [blocked], attention: true, active: true }]}
          control={vi.fn(async () => true)}
          select={vi.fn()}
        />
      </UiSurfaceProvider>,
    );
    expect(screen.getByText('权限待校验')).toBeInTheDocument();
    expect(screen.getByText('本次操作尚未执行。请检查权限。')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '标为已读' })).toBeInTheDocument();
    expect(screen.getByText('查看任务')).toBeInTheDocument();
    zhFeed.unmount();
  });

  it('localizes botNotices titles and action labels in en and zh-CN via typed i18n keys', () => {
    for (const [locale, expectedTitle, expectedAction, expectedTaskAction] of [
      ['en', 'Bot sync unavailable', 'Open Bot', 'View task'],
      ['zh-CN', 'Bot 暂时无法同步', '打开 Bot', '查看任务'],
    ] as const) {
      const publishNotice = vi.fn<(notice: PluginNotice) => void>();
      const withdrawNotice = vi.fn();
      const { sdk } = createTestUiSdk('agistack.bot', {
        scope: { locale },
        ui: { publishNotice, withdrawNotice },
      });
      const notices = botNotices(sdk);
      notices.sync(true);
      expect(publishNotice.mock.lastCall?.[0]).toMatchObject({
        title: expectedTitle,
        action: expect.objectContaining({ label: expectedAction }),
      });
      notices.snapshot({...data, revision:0, tasks:[]});
      notices.snapshot(data);
      expect(publishNotice.mock.lastCall?.[0].action?.label).toBe(expectedTaskAction);
    }
  });
});
