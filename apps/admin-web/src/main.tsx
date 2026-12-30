import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';

import '@/styles/tokens.css';
import '@agistack/ui-primitives/styles.css';
import '@/styles/admin.css';
import { App } from '@/App';

const rootEl = document.getElementById('root');
if (!rootEl) {
  throw new Error('Missing #root element for AGI Stack Admin Portal');
}

createRoot(rootEl).render(
  <StrictMode>
    <App />
  </StrictMode>,
);
