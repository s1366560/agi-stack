import { usePluginScope, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { PermissionPresetDto } from '@agistack/plugin-contracts/generated/PermissionPresetDto';

const en = {
  runtime: 'Temporary tool approval verified for all sessions.',
  default: 'The new default is active for all sessions.',
  files: 'File access',
  location: 'The workspace and sandbox determine which files a command can read or change. Check Process file access in Workspace & Sandbox Tools.',
  count: (count: number) => `Current workspace · ${count} ${count === 1 ? 'folder' : 'folders'}`,
  tools: 'Tool approval',
  scope: 'Changing approval here affects all sessions and cannot expand command file access.',
  read_only: 'The current rule blocks changes and high-risk tools.',
  workspace_write: 'The current rule allows ordinary edits. High-risk tools can ask for approval.',
  full_access: 'The current rule allows tools without individual prompts. Separate consent requirements still apply.',
};
const zh: typeof en = {
  runtime: '已核对，临时审批规则已对所有会话生效。',
  default: '新的默认审批规则已对所有会话生效。',
  files: '允许访问哪些文件',
  location: '命令可读写哪些文件，由工作区和沙箱共同约束。可在“工作区与沙箱工具”中查看“命令的文件访问范围”。',
  count: (count) => `当前工作区 · ${count} 个文件夹`,
  tools: '哪些操作会再询问',
  scope: '这里的审批设置影响所有会话。更改审批不会扩大命令的文件访问范围。',
  read_only: '当前规则禁止修改和高风险操作。',
  workspace_write: '当前规则允许常规编辑，高风险操作可能需要审批。',
  full_access: '当前规则允许工具直接执行，其他独立授权要求仍然生效。',
};

// File policy belongs to another plugin. A directory count is descriptive only,
// and the verified approval preset says nothing about the sandbox's write scope.
export function PermissionScopeSummary({ sdk, current, verified }: {
  sdk: PluginUiSdk;
  current: PermissionPresetDto | null;
  verified?: 'runtime' | 'default';
}) {
  const { locale, folderCount } = usePluginScope(sdk);
  const copy = locale.startsWith('zh') ? zh : en;
  const preset = current?.preset;
  const rule = preset === 'read_only' || preset === 'workspace_write' || preset === 'full_access'
    ? copy[preset] : null;
  return (
    <div className="settings-row" style={{ flexWrap: 'wrap', alignItems: 'start', gap: 16 }}>
      <div className="settings-row-info" style={{ flex: '1 1 220px' }}>
        <strong className="settings-row-label">{copy.files}</strong>
        {folderCount > 0 && <span className="settings-row-desc">{copy.count(folderCount)}</span>}
        <span className="settings-row-desc">{copy.location}</span>
      </div>
      <div className="settings-row-info" style={{ flex: '1 1 220px' }}>
        <strong className="settings-row-label">{copy.tools}</strong>
        {verified && rule && <span role="status">{copy[verified]}</span>}
        {rule && <span className="settings-row-desc">{rule}</span>}
        <span className="settings-row-desc">{copy.scope}</span>
      </div>
    </div>
  );
}
