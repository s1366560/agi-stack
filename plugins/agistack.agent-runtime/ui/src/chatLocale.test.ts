import { expect, it } from 'vitest';
import { askUserCopy } from './askUserFeedback';
import { translateLocal } from './locale';

it('uses plugin translations for chat actions when the host has no matching key', () => {
  const missing = (key: string) => key;
  expect(translateLocal('remote.status.running', 'zh-CN', missing)).toBe('远端正在执行任务');
  expect(translateLocal('queue.waiting', 'zh', missing)).toBe('全部批准且本轮完成后发送');
  expect(translateLocal('queue.waiting', 'fr', missing)).toBe('Queued for the next turn');
  expect(translateLocal('queue.waiting', 'en', () => 'Queued')).toBe('Queued');
});

it('selects the matching localized question label and receipt text', () => {
  expect(askUserCopy('zh-CN')).toMatchObject({ answerLabel: '你的回复', receivedStatus: '已收到回复' });
  expect(askUserCopy('en')).toMatchObject({ answerLabel: 'Your reply', receivedStatus: 'Reply received' });
});
