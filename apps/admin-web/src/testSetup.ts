import '@testing-library/jest-dom/vitest';
import { beforeEach } from 'vitest';

import { adminI18n } from '@/i18n';

beforeEach(() => {
  adminI18n.resetExplicitSelection();
  adminI18n.setLocale('en', { persist: false, explicit: false });
  adminI18n.setTimezone('UTC', { persist: false, explicit: false });
});
