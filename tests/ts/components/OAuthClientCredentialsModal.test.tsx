import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { invoke } from '@tauri-apps/api/core';
import { OAuthClientCredentialsModal } from '@/components/OAuthClientCredentialsModal';
import { isDcrNotSupportedError, type ServerOAuthClientInfo } from '@/lib/api/oauthClient';

const invokeMock = vi.mocked(invoke);

const baseInfo: ServerOAuthClientInfo = {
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
};

const writeTextMock = vi.fn().mockResolvedValue(undefined);

beforeEach(() => {
  invokeMock.mockReset();
  writeTextMock.mockReset();
  writeTextMock.mockResolvedValue(undefined);
  Object.defineProperty(navigator, 'clipboard', {
    value: { writeText: writeTextMock },
    configurable: true,
  });
});

describe('isDcrNotSupportedError', () => {
  it('matches DCR-not-supported gateway errors case-insensitively', () => {
    expect(
      isDcrNotSupportedError('Dynamic client registration not supported by authorization server')
    ).toBe(true);
    expect(isDcrNotSupportedError('Server does not support dynamic client registration')).toBe(
      true
    );
    expect(isDcrNotSupportedError('Connection timed out')).toBe(false);
    expect(isDcrNotSupportedError(null)).toBe(false);
  });
});

describe('OAuthClientCredentialsModal', () => {
  it('displays localhost redirect URL by default, switches host, and copies to clipboard', async () => {
    invokeMock.mockResolvedValueOnce(baseInfo);

    render(
      <OAuthClientCredentialsModal
        spaceId="space-1"
        serverId="hubspot"
        serverName="HubSpot"
        dcrUnsupported
        authInstructions="Create a HubSpot MCP Connector app and paste its credentials."
        onClose={vi.fn()}
        onSaved={vi.fn()}
        onCleared={vi.fn()}
      />
    );

    expect(await screen.findByTestId('oauth-redirect-uri-value')).toHaveTextContent(
      'http://localhost:45819/oauth2redirect'
    );
    expect(screen.getByTestId('oauth-dcr-unsupported-banner')).toBeInTheDocument();
    expect(screen.getByTestId('oauth-auth-instructions')).toHaveTextContent(
      'Create a HubSpot MCP Connector app'
    );

    // Copy localhost URL
    fireEvent.click(screen.getByTestId('oauth-copy-redirect-btn'));
    await waitFor(() =>
      expect(writeTextMock).toHaveBeenCalledWith('http://localhost:45819/oauth2redirect')
    );

    // Switch to 127.0.0.1 and copy
    fireEvent.click(screen.getByTestId('oauth-redirect-host-ip'));
    expect(screen.getByTestId('oauth-redirect-uri-value')).toHaveTextContent(
      'http://127.0.0.1:45819/oauth2redirect'
    );
    fireEvent.click(screen.getByTestId('oauth-copy-redirect-btn'));
    await waitFor(() =>
      expect(writeTextMock).toHaveBeenCalledWith('http://127.0.0.1:45819/oauth2redirect')
    );
  });

  it('saves pre-registered credentials and supports Save & Connect', async () => {
    const savedInfo: ServerOAuthClientInfo = {
      ...baseInfo,
      userConfigured: true,
      clientId: 'hs-client-123',
      hasClientSecret: true,
      tokenEndpointAuthMethod: 'client_secret_post',
    };
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_server_oauth_client') return baseInfo;
      if (cmd === 'set_server_oauth_client') return savedInfo;
      return undefined;
    });

    const onSaved = vi.fn();
    render(
      <OAuthClientCredentialsModal
        spaceId="space-1"
        serverId="hubspot"
        serverName="HubSpot"
        canConnect
        onClose={vi.fn()}
        onSaved={onSaved}
        onCleared={vi.fn()}
      />
    );

    const clientIdInput = await screen.findByTestId('oauth-client-id-input');
    const secretInput = screen.getByTestId('oauth-client-secret-input');
    const methodSelect = screen.getByTestId('oauth-auth-method-select');

    fireEvent.change(clientIdInput, { target: { value: 'hs-client-123' } });
    fireEvent.change(secretInput, { target: { value: 'hs-secret-xyz' } });
    fireEvent.change(methodSelect, { target: { value: 'client_secret_post' } });
    fireEvent.click(screen.getByTestId('oauth-client-save-connect-btn'));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith('set_server_oauth_client', {
        spaceId: 'space-1',
        serverId: 'hubspot',
        request: {
          clientId: 'hs-client-123',
          clientSecret: 'hs-secret-xyz',
          clearClientSecret: false,
          tokenEndpointAuthMethod: 'client_secret_post',
          redirectHost: 'localhost',
        },
      })
    );
    expect(onSaved).toHaveBeenCalledWith(savedInfo, true);
  });

  it('never prefills saved secret, preserves it when left blank, and supports clearing custom client', async () => {
    const existingInfo: ServerOAuthClientInfo = {
      ...baseInfo,
      userConfigured: true,
      clientId: 'hs-existing-id',
      hasClientSecret: true,
      tokenEndpointAuthMethod: null,
    };

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_server_oauth_client') return existingInfo;
      if (cmd === 'set_server_oauth_client') return { ...existingInfo, clientId: 'hs-updated-id' };
      if (cmd === 'clear_server_oauth_client') return baseInfo;
      return undefined;
    });

    const onSaved = vi.fn();
    const onCleared = vi.fn();

    render(
      <OAuthClientCredentialsModal
        spaceId="space-1"
        serverId="hubspot"
        serverName="HubSpot"
        onClose={vi.fn()}
        onSaved={onSaved}
        onCleared={onCleared}
      />
    );

    const clientIdInput = (await screen.findByTestId('oauth-client-id-input')) as HTMLInputElement;
    const secretInput = screen.getByTestId('oauth-client-secret-input') as HTMLInputElement;

    expect(clientIdInput.value).toBe('hs-existing-id');
    expect(secretInput.value).toBe('');
    expect(screen.getByTestId('oauth-secret-saved-badge')).toBeInTheDocument();

    // Update client_id without touching secret -> keeps saved secret
    fireEvent.change(clientIdInput, { target: { value: 'hs-updated-id' } });
    fireEvent.click(screen.getByTestId('oauth-client-save-btn'));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith('set_server_oauth_client', {
        spaceId: 'space-1',
        serverId: 'hubspot',
        request: {
          clientId: 'hs-updated-id',
          clientSecret: undefined,
          clearClientSecret: false,
          tokenEndpointAuthMethod: null,
          redirectHost: 'localhost',
        },
      })
    );
    expect(onSaved).toHaveBeenCalledWith({ ...existingInfo, clientId: 'hs-updated-id' }, false);

    // Clear custom client reverts to CIMD/DCR
    fireEvent.click(screen.getByTestId('oauth-clear-custom-client-btn'));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith('clear_server_oauth_client', {
        spaceId: 'space-1',
        serverId: 'hubspot',
      })
    );
    expect(onCleared).toHaveBeenCalled();
  });

  it('validates incompatible auth method and secret combinations before calling backend', async () => {
    invokeMock.mockResolvedValueOnce(baseInfo);

    render(
      <OAuthClientCredentialsModal
        spaceId="space-1"
        serverId="hubspot"
        serverName="HubSpot"
        onClose={vi.fn()}
        onSaved={vi.fn()}
        onCleared={vi.fn()}
      />
    );

    fireEvent.change(await screen.findByTestId('oauth-client-id-input'), {
      target: { value: 'hs-client-123' },
    });
    fireEvent.change(screen.getByTestId('oauth-auth-method-select'), {
      target: { value: 'client_secret_post' },
    });
    fireEvent.click(screen.getByTestId('oauth-client-save-btn'));

    expect(await screen.findByTestId('oauth-client-modal-error')).toHaveTextContent(
      'A Client Secret is required when using client_secret_post.'
    );
    expect(invokeMock).toHaveBeenCalledTimes(1); // Only initial GET
  });
});
