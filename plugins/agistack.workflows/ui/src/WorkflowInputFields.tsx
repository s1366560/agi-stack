import React from 'react';
import type { WorkflowSummaryDto } from '@agistack/workflows-contracts/generated/WorkflowSummaryDto';

const INPUT_PLACEHOLDER_RE = /\{\{\s*input\.([a-zA-Z_][a-zA-Z0-9_]*)(?:\.[a-zA-Z0-9_]+)*\s*\}\}/g;

function collectStrings(value: unknown, out: string[]): void {
  if (typeof value === 'string') {
    out.push(value);
    return;
  }
  if (Array.isArray(value)) {
    for (const item of value) collectStrings(item, out);
    return;
  }
  if (value && typeof value === 'object') {
    for (const entry of Object.values(value as Record<string, unknown>)) {
      collectStrings(entry, out);
    }
  }
}

/**
 * Extracts unique top-level `{{input.<key>}}` parameter names referenced across
 * the loaded workflow definitions so users can fill structured fields directly.
 */
export function extractWorkflowInputFields(workflows: readonly WorkflowSummaryDto[]): string[] {
  const seen = new Set<string>();
  const strings: string[] = [];
  for (const wf of workflows) {
    if (wf.description) strings.push(wf.description);
    collectStrings(wf.steps, strings);
  }
  for (const text of strings) {
    INPUT_PLACEHOLDER_RE.lastIndex = 0;
    let match: RegExpExecArray | null;
    while ((match = INPUT_PLACEHOLDER_RE.exec(text)) !== null) {
      const key = match[1];
      if (key) seen.add(key);
    }
  }
  return Array.from(seen);
}

function parseJsonObject(raw: string): Record<string, unknown> {
  if (!raw.trim()) return {};
  try {
    const parsed: unknown = JSON.parse(raw);
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
      return { ...(parsed as Record<string, unknown>) };
    }
  } catch {
    // Keep partial manual JSON untouched until a field overrides it.
  }
  return {};
}

export function WorkflowInputFields({
  fields,
  rawJson,
  disabled,
  heading,
  onChangeJson,
}: {
  fields: readonly string[];
  rawJson: string;
  disabled: boolean;
  heading: string;
  onChangeJson: (nextJson: string) => void;
}): React.JSX.Element | null {
  if (fields.length === 0) return null;
  const current = parseJsonObject(rawJson);

  const handleFieldChange = (field: string, value: string) => {
    const next = parseJsonObject(rawJson);
    if (value) next[field] = value;
    else delete next[field];
    onChangeJson(Object.keys(next).length > 0 ? JSON.stringify(next) : '');
  };

  return (
    <div
      data-testid="workflow-structured-inputs"
      style={{ display: 'grid', gap: 6, marginBottom: 4 }}
    >
      <span className="form-label">{heading}</span>
      <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(160px, 1fr))', gap: 8 }}>
        {fields.map((field) => {
          const val = current[field];
          const strVal = typeof val === 'string' || typeof val === 'number' ? String(val) : '';
          return (
            <label key={field} className="form-label" style={{ gap: 4 }}>
              <span className="mono" style={{ fontSize: 11 }}>{field}</span>
              <input
                type="text"
                className="text-input"
                aria-label={field}
                data-testid={`workflow-input-field-${field}`}
                disabled={disabled}
                value={strVal}
                onChange={(e) => handleFieldChange(field, e.target.value)}
              />
            </label>
          );
        })}
      </div>
    </div>
  );
}
