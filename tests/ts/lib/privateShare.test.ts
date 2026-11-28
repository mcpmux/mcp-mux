import { describe, it, expect } from 'vitest';
import {
  buildPrivateSharePayload,
  findLiteralSecretWarnings,
  formatPrivateShareJson,
} from '../../../apps/desktop/src/lib/privateShare';
import type { ServerDefinition, ServerViewModel } from '../../../apps/desktop/src/types/registry';

const baseDefinition: ServerDefinition = {
  id: 'brevo',
  name: 'Brevo MCP',
  description: 'Internal Brevo server',
  alias: 'brevo',
  auth: { type: 'api_key', instructions: 'Use team API key' },
  icon: 'data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=',
  transport: {
    type: 'http',
    url: 'https://mcp.brevo.com/v1/brevo/mcp',
    headers: { Authorization: 'Bearer ${input:BREVO_API_KEY}' },
    metadata: {
      inputs: [
        {
          id: 'BREVO_API_KEY',
          label: 'Brevo API Key',
          type: 'text',
          required: true,
          secret: true,
        },
      ],
    },
  },
  categories: ['private'],
  publisher: null,
  source: { type: 'PrivateLibrary' },
  hosting_type: 'remote',
};

describe('privateShare', () => {
  it('strips per-Space runtime fields while preserving shareable template fields', () => {
    const viewModel: ServerViewModel = {
      ...baseDefinition,
      is_installed: true,
      enabled: true,
      oauth_connected: false,
      input_values: { BREVO_API_KEY: 'super-secret-value' },
      connection_status: 'connected',
      missing_required_inputs: false,
      last_error: null,
      env_overrides: { SECRET_ENV: 'do-not-share' },
      extra_headers: { 'X-Secret': 'do-not-share' },
    };

    const payload = buildPrivateSharePayload(viewModel);
    expect(payload.id).toBe('brevo');
    expect(payload.name).toBe('Brevo MCP');
    expect(payload.icon).toBe('data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=');
    expect(payload).not.toHaveProperty('input_values');
    expect(payload).not.toHaveProperty('env_overrides');
    expect(payload).not.toHaveProperty('extra_headers');
    expect(payload).not.toHaveProperty('is_installed');
    expect(payload).not.toHaveProperty('source');

    const roundTrip = JSON.parse(formatPrivateShareJson(viewModel)) as ServerDefinition;
    expect(roundTrip.transport).toEqual(baseDefinition.transport);
    expect(roundTrip.auth).toEqual(baseDefinition.auth);
  });

  it('flags literal secret-looking env/header values while allowing ${input:...} placeholders', () => {
    expect(findLiteralSecretWarnings(baseDefinition)).toEqual([]);

    const withLiteralSecret: ServerDefinition = {
      ...baseDefinition,
      transport: {
        type: 'stdio',
        command: 'npx',
        args: ['-y', '@acme/mcp'],
        env: {
          NODE_ENV: 'production',
          API_KEY: 'sk-live-literal',
          PUBLIC_VAR: '${input:PUBLIC_VAR}',
        },
        metadata: { inputs: [] },
      },
    };

    expect(findLiteralSecretWarnings(withLiteralSecret)).toEqual(['API_KEY']);
  });
});
