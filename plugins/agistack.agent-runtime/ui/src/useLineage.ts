import { useEffect, useRef, useState } from 'react';
import type { SessionLineageDto } from '@agistack/plugin-contracts/generated/SessionLineageDto';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';

export function useLineage(activeSessionId: string | null, routes: PluginUiSdk['routes']) {
  const [lineageOpen, setLineageOpen] = useState(false);
  const [lineage, setLineage] = useState<SessionLineageDto | null>(null);
  const lineageRequest = useRef(0);
  useEffect(() => {
    ++lineageRequest.current;
    setLineageOpen(false);
    setLineage(null);
  }, [activeSessionId]);

  const toggleLineage = async (): Promise<void> => {
    if (!activeSessionId) return;
    const request = ++lineageRequest.current;
    if (lineageOpen) {
      setLineageOpen(false);
      return;
    }
    setLineageOpen(true);
    try {
      const data = await routes.fetch<SessionLineageDto>(
        `/sessions/${encodeURIComponent(activeSessionId)}/lineage`,
      );
      if (request === lineageRequest.current) setLineage(data);
    } catch {
      if (request === lineageRequest.current) setLineage(null);
    }
  };

  return { lineageOpen, lineage, setLineageOpen, toggleLineage };
}
