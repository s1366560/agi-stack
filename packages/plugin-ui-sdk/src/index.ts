export { useLocalDraft, useDraftPort, type DraftPort, type DraftAccess } from './localDraft';
export type * from './types';
export { PluginSdkProvider, usePluginSdk, usePluginScope, usePluginProjection } from './context';
export { UiSurfaceProvider, SlotHost, useI18n } from './surface';
export type { UiSurface, OutletProps } from './surface';
export { createRecoveryContext } from './recovery';
export type { DraftEdit, RecoveryStore, LocalRecovery, LocalOperation } from './recovery';
export type * from './rightbar';
export { SessionProviderHost, createSessionContext } from './session';

export { AutomationControls } from './automation';
export { createPluginI18n, isChineseLocale, interpolateMessage } from './i18n';
export type { PluginI18nBundle, PluginLocaleMessages } from './i18n';
