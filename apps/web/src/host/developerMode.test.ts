import { afterEach, describe, expect, it } from 'vitest';

import { DeveloperModeRuntime, developerModeRuntime } from './developerMode';

describe('DeveloperModeRuntime', () => {
  afterEach(() => {
    developerModeRuntime.resetDefaults();
    localStorage.clear();
  });

  it('defaults to false, persists updates, and notifies subscribers', () => {
    expect(developerModeRuntime.getSnapshot()).toBe(false);
    let calls = 0;
    const unsub = developerModeRuntime.subscribe(() => {
      calls += 1;
    });

    developerModeRuntime.setEnabled(true);
    expect(developerModeRuntime.getSnapshot()).toBe(true);
    expect(localStorage.getItem('agistack.developer.mode')).toBe('true');
    expect(calls).toBe(1);

    const fresh = new DeveloperModeRuntime();
    expect(fresh.getSnapshot()).toBe(true);

    developerModeRuntime.resetDefaults();
    expect(developerModeRuntime.getSnapshot()).toBe(false);
    expect(localStorage.getItem('agistack.developer.mode')).toBeNull();
    expect(calls).toBe(2);
    unsub();
  });
});
