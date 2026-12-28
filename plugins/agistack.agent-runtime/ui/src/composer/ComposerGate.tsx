import type { ReactNode } from 'react';

export function ComposerGate({ children }: { children: ReactNode }) {
  return (
    <div className="composer-gate-wrap" data-testid="hitl-takeover-gate">
      {children}
    </div>
  );
}
