import type { CloudSandboxInstanceDto } from '@agistack/cloud-sandbox-contracts/generated/CloudSandboxInstanceDto';
import { Pause, Play, Trash2 } from 'lucide-react';
import type { CloudSandboxI18nKey } from './locale';

export interface ActiveSandboxesListProps {
  sandboxes: CloudSandboxInstanceDto[];
  locked: boolean;
  tr: (key: CloudSandboxI18nKey, params?: Record<string, string | number>) => string;
  onPause: (sandboxId: string) => void;
  onResume: (sandboxId: string) => void;
  onDestroy: (sandbox: CloudSandboxInstanceDto) => void;
}

export function ActiveSandboxesList({
  sandboxes,
  locked,
  tr,
  onPause,
  onResume,
  onDestroy,
}: ActiveSandboxesListProps) {
  return (
    <div>
      <h4 style={{ margin: '8px 0' }}>
        {tr('cloudSandbox.activeSandboxes', { count: sandboxes.length })}
      </h4>
      {sandboxes.length === 0 ? (
        <div style={{ opacity: 0.7, fontSize: 13 }}>{tr('cloudSandbox.noSandboxes')}</div>
      ) : (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
          {sandboxes.map((s) => (
            <div
              key={s.sandbox_id}
              style={{
                display: 'flex',
                justifyContent: 'space-between',
                alignItems: 'center',
                padding: 8,
                border: '1px solid var(--border-subtle)',
                borderRadius: 6,
              }}
            >
              <div>
                <div style={{ fontWeight: 600 }}>
                  {s.sandbox_id} ({s.provider_id})
                </div>
                <div style={{ fontSize: 12, opacity: 0.75 }}>
                  {tr('cloudSandbox.sandboxMeta', {
                    session: s.session_id,
                    template: s.template_id,
                    state: s.state,
                  })}
                </div>
              </div>
              <div style={{ display: 'flex', gap: 6 }}>
                {s.state === 'running' && (
                  <button
                    type="button"
                    className="btn sm"
                    disabled={locked}
                    title={tr('cloudSandbox.pause')}
                    onClick={() => onPause(s.sandbox_id)}
                  >
                    <Pause size={13} />
                  </button>
                )}
                {s.state === 'paused' && (
                  <button
                    type="button"
                    className="btn sm"
                    disabled={locked}
                    title={tr('cloudSandbox.resume')}
                    onClick={() => onResume(s.sandbox_id)}
                  >
                    <Play size={13} />
                  </button>
                )}
                <button
                  type="button"
                  className="btn sm danger"
                  disabled={locked}
                  title={tr('cloudSandbox.destroy')}
                  aria-label={tr('cloudSandbox.destroy')}
                  onClick={() => onDestroy(s)}
                >
                  <Trash2 size={13} />
                </button>
              </div>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
