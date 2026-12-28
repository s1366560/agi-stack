import { vi } from 'vitest';
import type { PrincipalDto } from '@/generated/PrincipalDto';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';

export const samplePrincipal: PrincipalDto = {
  user_id: 'usr-admin',
  email: 'admin@agistack.local',
  tenant_id: 'default',
  role: 'owner',
  permissions: ['*'],
  auth_method: 'local',
};

export const baseAssembly: UiAssemblyDto = {
  active_plugins: ['demo.alpha', 'demo.declarative', 'demo.sandbox'],
  views: [
    {
      plugin_id: 'demo.alpha',
      plugin_name: 'Alpha Plugin',
      full_view_id: 'demo.alpha:main',
      view: {
        id: 'main',
        title: 'Alpha Studio',
        description: 'Client module plugin view',
        icon: 'box',
        nav_group: 'workspace',
        order: 10,
        chrome: 'standard',
        renderer: 'client_module',
        entry: null,
        declarative_spec: null,
      },
      asset_url: null,
      module_url: null,
    },
    {
      plugin_id: 'demo.declarative',
      plugin_name: 'Text Metrics',
      full_view_id: 'demo.declarative:analyzer',
      view: {
        id: 'analyzer',
        title: 'Text Analyzer',
        description: 'Zero-code declarative plugin view',
        icon: 'file-text',
        nav_group: 'workspace',
        order: 20,
        chrome: 'standard',
        renderer: 'declarative',
        entry: null,
        declarative_spec: {
          title: 'Text Metrics Analyzer',
          action: {
            label: 'Analyze',
            method: 'POST',
            path: '/analyze',
            fields: [
              { name: 'text', label: 'Input Text', type: 'textarea', placeholder: 'Enter text...' },
            ],
          },
        },
      },
      asset_url: null,
      module_url: null,
    },
    {
      plugin_id: 'demo.sandbox',
      plugin_name: 'JSON Playground',
      full_view_id: 'demo.sandbox:playground',
      view: {
        id: 'playground',
        title: 'JSON Playground',
        description: 'Sandboxed third-party HTML UI',
        icon: 'braces',
        nav_group: 'workspace',
        order: 30,
        chrome: 'standard',
        renderer: 'sandbox_iframe',
        entry: 'ui/index.html',
        declarative_spec: null,
      },
      asset_url: '/api/v1/plugins/demo.sandbox/assets/ui/index.html',
      module_url: null,
    },
  ],
  slots: [],
  commands: [
    {
      plugin_id: 'demo.alpha',
      command: {
        id: 'open-alpha',
        title: 'Open Alpha Studio',
        keywords: ['alpha'],
        view_id: 'main',
        event_topic: null,
      },
    },
  ],
  settings_sections: [
    {
      plugin_id: 'demo.alpha',
      plugin_name: 'Alpha Plugin',
      description: 'Alpha plugin settings',
      scope: 'tenant',
      category: 'extensions',
      schema: {
        type: 'object',
        properties: {
          endpoint: { type: 'string', title: 'Endpoint URL' },
          api_token: { type: 'string', title: 'API Token' },
        },
      },
      ui_schema: {},
      secret_fields: ['api_token'],
      settings_view: null,
      settings_asset_url: null,
      value: { endpoint: 'https://alpha.example', api_token: '[REDACTED]' },
    },
  ],
};

export class StubWebSocket {
  static OPEN = 1;
  readyState = 1;
  onopen: (() => void) | null = null;
  onclose: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  send = vi.fn();
  close = vi.fn();
}
