import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';

const {
  listCredentialProfilesMock,
  getCredentialProfilesForServerMock,
  getCredentialProfileMock,
  createCredentialProfileMock,
  saveServerInputsMock,
  listInstalledServersMock,
  enableServerMock,
} = vi.hoisted(() => ({
  listCredentialProfilesMock: vi.fn(),
  getCredentialProfilesForServerMock: vi.fn(),
  getCredentialProfileMock: vi.fn(),
  createCredentialProfileMock: vi.fn(),
  saveServerInputsMock: vi.fn(),
  listInstalledServersMock: vi.fn(),
  enableServerMock: vi.fn(),
}));

vi.mock('@/stores', () => ({
  useViewSpace: () => ({ id: 'space-work', name: 'Work' }),
  useNavigateTo: () => vi.fn(),
}));

vi.mock('@/hooks/useServerManager', () => ({
  useServerManager: () => ({
    statuses: {},
    authProgress: {},
    enable: enableServerMock,
    disable: vi.fn(),
    connect: vi.fn(),
    cancel: vi.fn(),
    retry: vi.fn(),
  }),
}));
vi.mock('@/features/gateway/useGatewayControl', () => ({ useGatewayControl: () => ({}) }));
vi.mock('@/hooks/useDomainEvents', () => ({
  useGatewayEvents: () => {},
  useDomainEvents: () => ({ subscribe: () => () => {} }),
}));
vi.mock('@/lib/api/credentials', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api/credentials')>()),
  findPriorCredential: async () => null,
  getPriorCredentialValues: async () => ({}),
  listCredentialProfiles: listCredentialProfilesMock,
  getCredentialProfilesForServer: getCredentialProfilesForServerMock,
  getCredentialProfile: getCredentialProfileMock,
  createCredentialProfile: createCredentialProfileMock,
}));
vi.mock('@/lib/api/registry', () => ({
  listInstalledServers: listInstalledServersMock,
  saveServerInputs: saveServerInputsMock,
  discoverServers: async () => [
    {
      id: 'github',
      name: 'GitHub',
      description: 'GitHub MCP',
      categories: [],
      source: { type: 'Bundled' },
      transport: {
        type: 'stdio',
        command: 'github-mcp',
        args: [],
        env: {},
        metadata: {
          inputs: [
            { id: 'GITHUB_TOKEN', label: 'GitHub Token', required: true, secret: true },
            { id: 'GITHUB_HOST', label: 'GitHub Host', required: false, secret: false },
          ],
        },
      },
    },
  ],
}));
vi.mock('@/lib/api/gateway', () => ({
  getGatewayStatus: async () => ({ running: false, url: null }),
}));
vi.mock('@/lib/api/serverManager', () => ({ getServerStatuses: async () => ({}) }));
vi.mock('@/lib/api/serverFeatures', () => ({ listServerFeaturesByServer: async () => [] }));
vi.mock('@/components/ServerActionMenu', () => ({ ServerActionMenu: () => null }));
vi.mock('@/components/ServerLogViewer', () => ({ ServerLogViewer: () => null }));
vi.mock('@/components/ConfigEditorModal', () => ({ ConfigEditorModal: () => null }));
vi.mock('@/components/ServerDefinitionModal', () => ({ ServerDefinitionModal: () => null }));
vi.mock('@/components/SourceBadge', () => ({ SourceBadge: () => null }));

import { ServersPage } from '@/features/servers/ServersPage';

const workProfileSummary = {
  id: 'prof-github-work',
  name: 'Work GitHub',
  server_id: 'github',
  server_name: 'GitHub',
  input_keys: ['GITHUB_TOKEN'],
  usage_count: 1,
  usages: [],
  created_at: '2026-11-10T00:00:00Z',
  updated_at: '2026-11-10T00:00:00Z',
};

describe('ServersPage central credential profile linking', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    listInstalledServersMock.mockResolvedValue([
      {
        server_id: 'github',
        server_name: 'GitHub',
        input_values: {},
        credential_profile_id: null,
        enabled: false,
        oauth_connected: false,
        source: { type: 'registry' },
        env_overrides: {},
        args_append: [],
        extra_headers: {},
      },
    ]);
    listCredentialProfilesMock.mockResolvedValue([workProfileSummary]);
    getCredentialProfilesForServerMock.mockResolvedValue([workProfileSummary]);
    saveServerInputsMock.mockResolvedValue(undefined);
  });

  it('links a profile without fetching plaintext secrets and strips profile-managed keys on save', async () => {
    const user = userEvent.setup();
    render(<ServersPage />);

    // Clicking Enable on a server with missing required inputs opens the Config modal
    await user.click(await screen.findByTestId('enable-server-github'));
    const select = await screen.findByTestId('config-credential-profile-select');

    // Before selecting profile, Save is disabled because required GITHUB_TOKEN is missing
    expect(screen.getByTestId('config-save-btn')).toBeDisabled();

    await user.selectOptions(select, 'prof-github-work');

    // Never fetches plaintext profile secrets into ServersPage
    expect(getCredentialProfileMock).not.toHaveBeenCalled();

    // Managed key renders read-only indicator and Save is now enabled
    expect(await screen.findByTestId('config-input-managed-GITHUB_TOKEN')).toHaveTextContent(
      'Work GitHub'
    );
    expect(screen.getByTestId('config-save-btn')).toBeEnabled();

    // Optional per-Space input remains editable
    await user.type(screen.getByTestId('config-input-GITHUB_HOST'), 'github.corp.example');
    await user.click(screen.getByTestId('config-save-btn'));

    await waitFor(() => {
      expect(saveServerInputsMock).toHaveBeenCalledWith(
        'github',
        { GITHUB_HOST: 'github.corp.example' },
        'space-work',
        {},
        [],
        {},
        'prof-github-work'
      );
    });
  });

  it('strips empty optional fields when saving inputs as a new reusable profile', async () => {
    listCredentialProfilesMock.mockResolvedValue([]);
    getCredentialProfilesForServerMock.mockResolvedValue([]);
    createCredentialProfileMock.mockResolvedValueOnce({
      ...workProfileSummary,
      id: 'prof-created',
      name: 'My Reusable Token',
      input_keys: ['GITHUB_TOKEN'],
    });

    const user = userEvent.setup();
    render(<ServersPage />);

    await user.click(await screen.findByTestId('enable-server-github'));
    await user.type(screen.getByTestId('config-input-GITHUB_TOKEN'), 'ghp_real_secret');
    // Leave optional GITHUB_HOST blank

    await user.click(screen.getByTestId('config-save-as-profile-check'));
    await user.type(screen.getByTestId('config-new-profile-name'), 'My Reusable Token');
    await user.click(screen.getByTestId('config-save-btn'));

    await waitFor(() => {
      expect(createCredentialProfileMock).toHaveBeenCalledWith('My Reusable Token', 'github', 'GitHub', {
        GITHUB_TOKEN: 'ghp_real_secret',
      });
    });

    // Profile-owned GITHUB_TOKEN must not be duplicated in installed_servers.input_values
    await waitFor(() => {
      expect(saveServerInputsMock).toHaveBeenCalledWith(
        'github',
        {},
        'space-work',
        {},
        [],
        {},
        'prof-created'
      );
    });
  });

  it('enables directly without opening config modal when required inputs are covered by a linked profile', async () => {
    listInstalledServersMock.mockResolvedValue([
      {
        server_id: 'github',
        server_name: 'GitHub',
        input_values: {},
        credential_profile_id: 'prof-github-work',
        enabled: false,
        oauth_connected: false,
        source: { type: 'registry' },
        env_overrides: {},
        args_append: [],
        extra_headers: {},
      },
    ]);

    const user = userEvent.setup();
    render(<ServersPage />);

    await user.click(await screen.findByTestId('enable-server-github'));
    await waitFor(() => {
      expect(enableServerMock).toHaveBeenCalledWith('github');
    });
    expect(screen.queryByTestId('config-save-btn')).not.toBeInTheDocument();
  });
});
