import { useCallback, useLayoutEffect, useRef, useState } from 'react';
import { HttpError } from '@/services/httpBase';

type ListRead<T> = () => Promise<T[]>;
type Result<T> = {
  source: ListRead<T>;
  phase: 'loading' | 'ready' | 'failed' | 'denied';
  rows: T[];
  checkedAt?: number;
  retrying?: boolean;
};
export type AdminListState = Pick<Result<unknown>, 'phase'|'rows'|'checkedAt'>;

// A new reader denotes a new scope, e.g. a different tenant. Only an
// authorized refresh of the same scope may reuse a previous snapshot.
export function useAdminList<T>(enabled: boolean, source: ListRead<T>) {
  const [state, setState] = useState<Result<T>>();
  const owner = useRef<ListRead<T> | undefined>(undefined);
  const serial = useRef(0);
  const reload = useCallback(async () => {
    if (!enabled || owner.current !== source) return;
    const request = ++serial.current;
    const current = () => serial.current === request && owner.current === source;
    setState(previous => previous?.source === source
      ? {...previous, phase:'loading', retrying:previous.phase === 'failed' || previous.retrying}
      : {source, phase:'loading', rows:[]});
    try {
      const rows = await source();
      if (!current()) return;
      if (!Array.isArray(rows)) throw Error('Invalid list');
      setState({source, phase:'ready', rows, checkedAt:Date.now()});
      return rows;
    } catch (error) {
      if (!current()) return;
      const status = error instanceof HttpError ? error.status : 0;
      const denied = status === 401 || status === 403;
      setState(previous => {
        if ((!status || status >= 500) && previous?.source === source) {
          return {...previous, phase:'failed', retrying:false};
        }
        return {source, phase:denied ? 'denied' : 'failed', rows:[]};
      });
    }
  }, [enabled, source]);

  useLayoutEffect(() => {
    owner.current = source;
    if (enabled) void reload();
    else setState(undefined);
    return () => {
      owner.current = undefined;
      serial.current++;
    };
  },[enabled, source, reload]);

  const visible:Result<T> = enabled && state?.source === source ? state :
    {source, phase:enabled ? 'loading' : 'denied', rows:[]};
  return {...visible, enabled, reload};
}
