import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';

const { startAuthMock, listSpaceOAuthClientsMock, getServerOAuthClientMock, statusesRef } =
  vi.hoisted(() => ({
    startAuthMock: vi.fn(),
    listSpaceOAuthClientsMock: vi.fn(),
    getServerOAuthClientMock: vi.fn(),
    statusesRef: {
      current: {} as Record<
        string,
        { status: string; message?: string | null; has_connected_before?: boolean }
      >,
    },
  }));

vi.mock('@/stores', () => ({
  useViewSpace: () => ({ id: 'space-1', name: 'Default Space' }),
  useNavigateTo: () => vi.fn(),
}));

vi.mock('@/hooks/useServerManager', () => ({
  useServerManager: () => ({
    statuses: statusesRef.current,
    authProgress: {},
    enable: vi.fn(),
    disable: vi.fn(),
    connect: startAuthMock,
    cancel: vi.fn(),
    retry: vi.fn(),
  }),
}));

vi.mock('@/features/gateway/useGatewayControl', () => ({ useGatewayControl: () => ({}) }));
vi.mock('@/hooks/useDomainEvents', () => ({
  useGatewayEvents: () => {},
  useDomainEvents: () => ({ subscribe: () => () => {} }),
}));

vi.mock('@/lib/api/oauthClient', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api/oauthClient')>()),
  listSpaceOAuthClients: listSpaceOAuthClientsMock,
  getServerOAuthClient: getServerOAuthClientMock,
}));

vi.mock('@/lib/api/credentials', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api/credentials')>()),
  listCredentialProfiles: async () => [],
  getCredentialProfilesForServer: async () => [],
}));

vi.mock('@/lib/api/registry', () => ({
  listInstalledServers: async () => [
    {
      server_id: 'hubspot',
      server_name: 'HubSpot',
      input_values: {},
      enabled: true,
      oauth_connected: false,
      source: 'registry',
      env_overrides: {},
      args_append: [],
      extra_headers: {},
    },
  ],
  discoverServers: async () => [
    {
      id: 'hubspot',
      name: 'HubSpot',
      description: 'HubSpot Remote MCP',
      categories: [],
      source: { type: 'Bundled' },
      auth: {
        type: 'oauth',
        instructions: 'Create an OAuth app in HubSpot.',
      },
      transport: {
        type: 'http',
        url: 'https://mcp.hubspot.com/',
        headers: {},
        metadata: { inputs: [] },
      },
    },
  ],
}));

vi.mock('@/lib/api/gateway', () => ({
  getGatewayStatus: async () => ({ running: true, url: 'http://localhost:45818' }),
}));
vi.mock('@/lib/api/serverManager', () => ({ getServerStatuses: async () => ({}) }));
vi.mock('@/lib/api/serverFeatures', () => ({ listServerFeaturesByServer: async () => [] }));
vi.mock('@/components/ServerLogViewer', () => ({ ServerLogViewer: () => null }));
vi.mock('@/components/ConfigEditorModal', () => ({ ConfigEditorModal: () => null }));
vi.mock('@/components/ServerDefinitionModal', () => ({ ServerDefinitionModal: () => null }));
vi.mock('@/components/SourceBadge', () => ({ SourceBadge: () => null }));

import { ServersPage } from '@/features/servers/ServersPage';

describe('ServersPage pre-registered OAuth client UX', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    statusesRef.current = {};
    listSpaceOAuthClientsMock.mockResolvedValue({});
    getServerOAuthClientMock.mockResolvedValue({
      serverId: 'hubspot',
      spaceId: 'space-1',
      userConfigured: false,
      clientId: null,
      hasClientSecret: false,
      tokenEndpointAuthMethod: null,
      redirectHost: 'localhost',
      redirectUri: 'http://localhost:45819/oauth2redirect',
      callbackPort: 45819,
      localhostRedirectUri: 'http://localhost:45819/oauth2redirect',
      loopbackIpRedirectUri: 'http://127.0.0.1:45819/oauth2redirect',
    });
  });

  it('auto-opens OAuthClientCredentialsModal when Connect reports DCR not supported', async () => {
    startAuthMock.mockRejectedValueOnce(
      new Error('OAuth flow failed: Client registration failed [dcr_not_supported]')
    );

    const user = userEvent.setup();
    render(<ServersPage />);

    const connectBtn = await screen.findByRole('button', { name: 'Connect' });
    await user.click(connectBtn);

    expect(await screen.findByTestId('oauth-client-modal')).toBeInTheDocument();
    expect(screen.getByTestId('oauth-dcr-unsupported-banner')).toBeInTheDocument();
  });

  it('shows Custom OAuth badge and inline auth_required error message (e.g. invalid_client)', async () => {
    statusesRef.current = {
      hubspot: {
        status: 'auth_required',
        message: 'Token exchange failed: invalid_client',
        has_connected_before: false,
      },
    };
    listSpaceOAuthClientsMock.mockResolvedValue({
      hubspot: {
        serverId: 'hubspot',
        spaceId: 'space-1',
        userConfigured: true,
        clientId: 'hs-app-1',
        hasClientSecret: true,
        tokenEndpointAuthMethod: 'client_secret_post',
        redirectHost: 'localhost',
        redirectUri: 'http://localhost:45819/oauth2redirect',
        callbackPort: 45819,
        localhostRedirectUri: 'http://localhost:45819/oauth2redirect',
        loopbackIpRedirectUri: 'http://127.0.0.1:45819/oauth2redirect',
      },
    });

    render(<ServersPage />);

    expect(await screen.findByTestId('custom-oauth-badge-hubspot')).toHaveTextContent(
      'Custom OAuth'
    );
    await waitFor(() =>
      expect(screen.getByTestId('auth-required-error-hubspot')).toHaveTextContent('invalid_client')
    );
  });
});
