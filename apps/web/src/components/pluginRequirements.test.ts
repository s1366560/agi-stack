import { expect, it } from 'vitest';
import { cloudOnly, desktopOnly, incompatibleProfile, missingDependencies } from './pluginRequirements';
import { sampleInspection, sampleOverview } from './PluginsPanel.fixtures';

it('matches required IDs and capabilities independently from platform and engine constraints',()=>{
  const installed=[{...sampleOverview.plugins[0],id:'local',provides:['capability:execution']}];
  const report={...sampleInspection,dependencies:['local','capability:execution','missing']};
  expect(missingDependencies(report,installed)).toEqual(['missing']);
  expect(missingDependencies(report,undefined)).toEqual([]);
  expect(desktopOnly(['desktop'],'cloud')).toBe(true);
  expect(desktopOnly(['desktop'],'desktop')).toBe(false);
  expect(desktopOnly(['desktop','cloud'],'cloud')).toBe(false);
  expect(desktopOnly(['linux'],'cloud')).toBe(false);
  expect(cloudOnly(['cloud'],'desktop')).toBe(true);
  expect(cloudOnly(['cloud'],'cloud')).toBe(false);
  expect(cloudOnly(['cloud','desktop'],'desktop')).toBe(false);
  expect(incompatibleProfile(['desktop'],'cloud')).toBe('desktop');
  expect(incompatibleProfile(['cloud'],'desktop')).toBe('cloud');
  expect(incompatibleProfile(['*'],'desktop')).toBeNull();
});
