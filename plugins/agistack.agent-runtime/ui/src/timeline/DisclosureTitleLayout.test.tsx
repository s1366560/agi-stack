import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import '@testing-library/jest-dom/vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it } from 'vitest';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import { UiSurfaceProvider, type UiSurface } from '@agistack/plugin-ui-sdk';
import { en, zhCN } from '../locale';
import { TimelineTurnView } from './TimelineTurnView';
import { assembleTimeline } from './timelineAssembler';

const LONG_EN_TOOL_72 = 'mcp_enterprise_workspace_sync_very_long_spaceless_tool_name_0123456789ab';
const LONG_ZH_TOOL_72 =
  '超长无空格中文工具名称用于三百二十像素窄屏布局回归测试验证示例条目编号零一二三四五六七八九十甲乙丙丁戊己庚辛壬癸子丑寅卯辰巳午未申酉戌亥一二三四';

const TIMELINE_CSS_PATH = resolve(dirname(fileURLToPath(import.meta.url)), '../styles/timeline.css');

function makeEvent(seq: number, payload: SessionEventDto['payload']): SessionEventDto {
  return { seq, event_type: payload.type, timestamp_ms: 1700000000000 + seq * 1000, text: null, payload };
}

function makeSurface(locale: 'en' | 'zh-CN'): UiSurface {
  const dict: Record<string, string> = locale === 'zh-CN' ? zhCN : en;
  const fallbackDict: Record<string, string> = en;
  return {
    i18n: {
      locale,
      t(key, params) {
        let out = dict[key] ?? fallbackDict[key] ?? key;
        if (params) {
          for (const [k, v] of Object.entries(params)) {
            out = out.replaceAll(`{${k}}`, String(v));
          }
        }
        return out;
      },
      formatDuration: (ms) => `${Math.round(ms / 1000)}s`,
      formatRelativeTime: () => 'now',
    },
    Outlet: ({ children, fallback }) => children ?? fallback ?? null,
  };
}

function extractCssRuleBlock(css: string, selector: string): string {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const match = css.match(new RegExp(`${escaped}\\s*\\{([^}]*)\\}`));
  if (!match) {
    throw new Error(`CSS rule not found for selector: ${selector}`);
  }
  return match[1];
}

afterEach(cleanup);

describe('timeline .disclosure-title narrow-viewport wrapping regression', () => {
  it('allows .disclosure-title and running shimmer titles to shrink and wrap cleanly inside .disclosure-header', () => {
    const css = readFileSync(TIMELINE_CSS_PATH, 'utf8');

    const headerRule = extractCssRuleBlock(css, '.disclosure-header');
    expect(headerRule).toMatch(/min-width:\s*0\b/);
    expect(headerRule).toMatch(/max-width:\s*100%/);
    expect(headerRule).toMatch(/box-sizing:\s*border-box/);

    const titleRule = extractCssRuleBlock(css, '.disclosure-title');
    expect(titleRule).not.toMatch(/flex-shrink:\s*0\b/);
    expect(titleRule).toMatch(/flex:\s*0\s+1\s+auto\b/);
    expect(titleRule).toMatch(/min-width:\s*0\b/);
    expect(titleRule).toMatch(/max-width:\s*100%/);
    expect(titleRule).toMatch(/overflow-wrap:\s*anywhere\b/);
    expect(titleRule).toMatch(/word-break:\s*break-word\b/);

    const shimmerRule = extractCssRuleBlock(css, '.disclosure-title .text-shimmer');
    expect(shimmerRule).toMatch(/white-space:\s*normal\b/);
    expect(shimmerRule).toMatch(/overflow-wrap:\s*anywhere\b/);
    expect(shimmerRule).toMatch(/word-break:\s*break-word\b/);
  });

  it.each(['en', 'zh-CN'] as const)(
    'renders full 72-char spaceless and short tool titles and preserves disclosure expand/collapse (%s)',
    (locale) => {
      expect(LONG_EN_TOOL_72).toHaveLength(72);
      expect(Array.from(LONG_ZH_TOOL_72)).toHaveLength(72);

      const [turn] = assembleTimeline([
        makeEvent(1, { type: 'turn_start', data: { turn: 1 } }),
        makeEvent(2, {
          type: 'user_message',
          data: { message_id: 'u1', source: { kind: 'user' }, content: [{ kind: 'text', text: 'test' }] },
        }),
        makeEvent(3, {
          type: 'tool_call',
          data: { turn: 1, step: 1, call_id: 'short-1', name: 'read', raw_arguments: '{"path":"a.ts"}' },
        }),
        makeEvent(4, {
          type: 'tool_result',
          data: { turn: 1, step: 1, call_id: 'short-1', content: [{ kind: 'text', text: 'ok' }], is_error: false },
        }),
        makeEvent(5, {
          type: 'tool_call',
          data: { turn: 1, step: 2, call_id: 'long-en-1', name: LONG_EN_TOOL_72, raw_arguments: '{}' },
        }),
        makeEvent(6, {
          type: 'tool_result',
          data: {
            turn: 1,
            step: 2,
            call_id: 'long-en-1',
            content: [{ kind: 'text', text: 'synthetic-en-output' }],
            is_error: false,
          },
        }),
        makeEvent(7, {
          type: 'tool_call',
          data: { turn: 1, step: 3, call_id: 'long-zh-1', name: LONG_ZH_TOOL_72, raw_arguments: '{}' },
        }),
        makeEvent(8, {
          type: 'tool_result',
          data: {
            turn: 1,
            step: 3,
            call_id: 'long-zh-1',
            content: [],
            is_error: true,
            error: { code: 'APPROVAL_REQUIRED', name: LONG_ZH_TOOL_72, reason: 'synthetic' },
          },
        }),
        makeEvent(9, {
          type: 'tool_call',
          data: { turn: 1, step: 4, call_id: 'long-run-1', name: LONG_EN_TOOL_72, raw_arguments: '{}' },
        }),
      ]);

      render(
        <UiSurfaceProvider value={makeSurface(locale)}>
          <TimelineTurnView turn={turn} isLatestTurn />
        </UiSurfaceProvider>,
      );

      const enRow = screen.getByTestId('timeline-tool-long-en-1');
      const enTitle = enRow.querySelector('.disclosure-title');
      expect(enTitle).toHaveTextContent(LONG_EN_TOOL_72);

      const zhRow = screen.getByTestId('timeline-tool-long-zh-1');
      expect(zhRow.querySelector('.disclosure-title')).toHaveTextContent(LONG_ZH_TOOL_72);
      expect(zhRow.querySelector('.disclosure-trailing')).toBeInTheDocument();

      const runRow = screen.getByTestId('timeline-tool-long-run-1');
      expect(runRow.querySelector('.disclosure-title .text-shimmer')).toHaveTextContent(LONG_EN_TOOL_72);

      const header = enRow.querySelector<HTMLElement>('.disclosure-header');
      expect(header).not.toBeNull();
      expect(header).toHaveAttribute('aria-expanded', 'false');
      expect(enRow.querySelector('.disclosure-indent-body')).toBeNull();

      fireEvent.click(header!);
      expect(header).toHaveAttribute('aria-expanded', 'true');
      expect(enRow.querySelector('.disclosure-indent-body')).toBeInTheDocument();

      fireEvent.keyDown(header!, { key: 'Enter' });
      expect(header).toHaveAttribute('aria-expanded', 'false');
      expect(enRow.querySelector('.disclosure-indent-body')).toBeNull();

      fireEvent.keyDown(header!, { key: ' ' });
      expect(header).toHaveAttribute('aria-expanded', 'true');
    },
  );
});
