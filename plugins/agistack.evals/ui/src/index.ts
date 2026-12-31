import type { ClientUiContributions } from '@agistack/plugin-ui-sdk';
import { Evaluations } from './Evaluations';
import { en, zhCN } from './locale';

export { Evaluations, Evaluations as default } from './Evaluations';

export const agistackUi = {
  sdkVersion: 1,
  translations: { en, 'zh-CN': zhCN },
  views: { evals: Evaluations },
} satisfies ClientUiContributions;
