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
  icon: 'data:image/png;base64,iVBORw0KGgo=',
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
    expect(payload.icon).toBe('data:image/png;base64,iVBORw0KGgo=');
    expect(payload).not.toHaveProperty('input_values');
    expect(payload).not.toHaveProperty('env_overrides');
    expect(payload).not.toHaveProperty('extra_headers');
    expect(payload).not.toHaveProperty('is_installed');
    expect(payload).not.toHaveProperty('source');

    const roundTrip = JSON.parse(formatPrivateShareJson(viewModel)) as ServerDefinition;
    expect(roundTrip.transport).toEqual(baseDefinition.transport);
    expect(roundTrip.auth).toEqual(baseDefinition.auth);
  });

  it('detects and scrubs literal secrets across env, headers, args, url, defaults, and partial placeholders', () => {
    expect(findLiteralSecretWarnings(baseDefinition)).toEqual([]);

    const withLiteralSecret: ServerDefinition = {
      ...baseDefinition,
      transport: {
        type: 'stdio',
        command: 'npx',
        args: ['-y', '@acme/mcp', '--api-key=sk-live-argsecret123'],
        env: {
          NODE_ENV: 'production',
          API_KEY: 'sk-live-literal-${input:ENV}',
          PUBLIC_VAR: '${input:PUBLIC_VAR}',
        },
        metadata: {
          inputs: [
            {
              id: 'SECRET_DEFAULT',
              label: 'Secret Default',
              type: 'password',
              required: true,
              secret: true,
              default: 'super-secret-default',
            },
          ],
        },
      },
    };

    const warnings = findLiteralSecretWarnings(withLiteralSecret);
    expect(warnings).toContain('API_KEY');
    expect(warnings).toContain('args:--api-key');
    expect(warnings).toContain('input:SECRET_DEFAULT.default');

    // Formatted share JSON must scrub literal secrets before touching clipboard.
    const formatted = formatPrivateShareJson(withLiteralSecret);
    expect(formatted).not.toContain('sk-live-literal');
    expect(formatted).not.toContain('sk-live-argsecret123');
    expect(formatted).not.toContain('super-secret-default');
    expect(formatted).toContain('${input:API_KEY}');
  });

  it('detects and scrubs literal secrets in HTTP headers and query parameters', () => {
    const httpWithSecrets: ServerDefinition = {
      ...baseDefinition,
      transport: {
        type: 'http',
        url: 'https://mcp.example.com/sse?api_key=ghp_1234567890abcdef',
        headers: {
          Authorization: 'Bearer sk-live-headertoken99',
        },
        metadata: { inputs: [] },
      },
    };

    const warnings = findLiteralSecretWarnings(httpWithSecrets);
    expect(warnings).toContain('Authorization');
    expect(warnings).toContain('url:api_key');

    const formatted = formatPrivateShareJson(httpWithSecrets);
    expect(formatted).not.toContain('ghp_1234567890abcdef');
    expect(formatted).not.toContain('sk-live-headertoken99');
    expect(formatted).toContain('Bearer ${input:AUTHORIZATION}');
  });
});
