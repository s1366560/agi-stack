import { useEffect, useState } from 'react';
import { SIDEBAR_DRAWER_BREAKPOINT } from './columns';

function viewport() {
  return typeof window !== 'undefined' && window.innerWidth > 0 ? window.innerWidth : 1440;
}

export function useSidebarLayout() {
  const [viewportWidth, setWidth] = useState(viewport);
  const [docked, setDocked] = useState(true);
  const [drawer, setDrawer] = useState(false);
  const compact = viewportWidth < SIDEBAR_DRAWER_BREAKPOINT;

  useEffect(() => {
    let narrow = compact;
    const onResize = () => {
      if (window.innerWidth <= 0) return;
      const next = viewport() < SIDEBAR_DRAWER_BREAKPOINT;
      // The expanded desktop rail is a preference, not a request to cover
      // the editor. Preserve an active sidebar interaction across the switch.
      if (next !== narrow) {
        setDrawer(next && !!document.activeElement?.closest('aside.sidebar-v2'));
        narrow = next;
      }
      setWidth(viewport());
    };
    window.addEventListener('resize', onResize);
    return () => window.removeEventListener('resize', onResize);
  }, [compact]);

  return {
    viewportWidth,
    sidebarOpen: compact ? drawer : docked,
    setSidebarOpen: compact ? setDrawer : setDocked,
  };
}
