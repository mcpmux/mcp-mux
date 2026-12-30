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
  it('matches structured code and DCR-not-supported gateway errors case-insensitively', () => {
    expect(isDcrNotSupportedError('Client registration failed [dcr_not_supported]')).toBe(true);
    expect(isDcrNotSupportedError('HTTP 400: {"error":"registration_not_supported"}')).toBe(true);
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
          scopes: '',
        },
      })
    );
    expect(onSaved).toHaveBeenCalledWith(savedInfo, true);
  });

  it('blocks silent cross-clientId secret carryover, preserves secret on same clientId, and requires two-step clear confirmation', async () => {
    const existingInfo: ServerOAuthClientInfo = {
      ...baseInfo,
      userConfigured: true,
      clientId: 'hs-existing-id',
      hasClientSecret: true,
      tokenEndpointAuthMethod: 'client_secret_post',
    };
    const updatedInfo: ServerOAuthClientInfo = {
      ...existingInfo,
      redirectHost: '127.0.0.1',
      redirectUri: 'http://127.0.0.1:45819/oauth2redirect',
    };

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_server_oauth_client') return existingInfo;
      if (cmd === 'set_server_oauth_client') return updatedInfo;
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

    // S2: Changing client_id without a new secret or clearSecret is blocked
    fireEvent.change(clientIdInput, { target: { value: 'hs-different-app' } });
    expect(screen.getByTestId('oauth-client-id-changed-secret-hint')).toBeInTheDocument();
    fireEvent.click(screen.getByTestId('oauth-client-save-btn'));
    expect(await screen.findByTestId('oauth-client-modal-error')).toHaveTextContent(
      'Client ID changed while a secret is saved'
    );
    expect(invokeMock).toHaveBeenCalledTimes(1); // Only initial GET

    // Keeping SAME client_id while updating redirectHost preserves the saved secret
    fireEvent.change(clientIdInput, { target: { value: 'hs-existing-id' } });
    fireEvent.click(screen.getByTestId('oauth-redirect-host-ip'));
    fireEvent.click(screen.getByTestId('oauth-client-save-btn'));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith('set_server_oauth_client', {
        spaceId: 'space-1',
        serverId: 'hubspot',
        request: {
          clientId: 'hs-existing-id',
          clientSecret: undefined,
          clearClientSecret: false,
          tokenEndpointAuthMethod: 'client_secret_post',
          redirectHost: '127.0.0.1',
          scopes: '',
        },
      })
    );
    expect(onSaved).toHaveBeenCalledWith(updatedInfo, false);

    // Two-step confirmation on destructive Clear Custom Client
    fireEvent.click(screen.getByTestId('oauth-clear-custom-client-btn'));
    expect(onCleared).not.toHaveBeenCalled();
    expect(screen.getByTestId('oauth-confirm-clear-custom-client-btn')).toBeInTheDocument();
    fireEvent.click(screen.getByTestId('oauth-confirm-clear-custom-client-btn'));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith('clear_server_oauth_client', {
        spaceId: 'space-1',
        serverId: 'hubspot',
      })
    );
    expect(onCleared).toHaveBeenCalled();
  });

  it('sends an explicit auto reset when switching a saved override back to Automatic', async () => {
    const existingInfo: ServerOAuthClientInfo = {
      ...baseInfo,
      userConfigured: true,
      clientId: 'hs-existing-id',
      hasClientSecret: true,
      tokenEndpointAuthMethod: 'client_secret_post',
    };
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_server_oauth_client') return existingInfo;
      if (cmd === 'set_server_oauth_client')
        return { ...existingInfo, hasClientSecret: false, tokenEndpointAuthMethod: null };
      return undefined;
    });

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

    const methodSelect = (await screen.findByTestId(
      'oauth-auth-method-select'
    )) as HTMLSelectElement;
    expect(methodSelect.value).toBe('client_secret_post');

    fireEvent.change(methodSelect, { target: { value: 'auto' } });
    fireEvent.click(screen.getByTestId('oauth-clear-secret-checkbox'));
    fireEvent.click(screen.getByTestId('oauth-client-save-btn'));

    // null would tell the backend to keep the saved client_secret_post, and
    // removing the secret would then be rejected.
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith('set_server_oauth_client', {
        spaceId: 'space-1',
        serverId: 'hubspot',
        request: {
          clientId: 'hs-existing-id',
          clientSecret: undefined,
          clearClientSecret: true,
          tokenEndpointAuthMethod: 'auto',
          redirectHost: 'localhost',
          scopes: '',
        },
      })
    );
  });

  it('loads saved scopes and sends the edited scopes (empty resets to advertised)', async () => {
    const existingInfo: ServerOAuthClientInfo = {
      ...baseInfo,
      userConfigured: true,
      clientId: 'hs-existing-id',
      hasClientSecret: true,
      tokenEndpointAuthMethod: 'client_secret_post',
      scopes: 'crm.objects.contacts.read oauth',
    };
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_server_oauth_client') return existingInfo;
      if (cmd === 'set_server_oauth_client') return existingInfo;
      return undefined;
    });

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

    const scopesInput = (await screen.findByTestId('oauth-scopes-input')) as HTMLInputElement;
    expect(scopesInput.value).toBe('crm.objects.contacts.read oauth');

    fireEvent.change(scopesInput, { target: { value: '  ' } });
    fireEvent.click(screen.getByTestId('oauth-client-save-btn'));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith(
        'set_server_oauth_client',
        expect.objectContaining({
          request: expect.objectContaining({ scopes: '' }),
        })
      )
    );
  });

  it('auto-checks clearSecret and disables secret input when selecting auth method none', async () => {
    const existingInfo: ServerOAuthClientInfo = {
      ...baseInfo,
      userConfigured: true,
      clientId: 'hs-existing-id',
      hasClientSecret: true,
      tokenEndpointAuthMethod: 'client_secret_post',
    };
    invokeMock.mockResolvedValueOnce(existingInfo);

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

    const methodSelect = await screen.findByTestId('oauth-auth-method-select');
    const secretInput = screen.getByTestId('oauth-client-secret-input') as HTMLInputElement;
    const clearCheckbox = screen.getByTestId('oauth-clear-secret-checkbox') as HTMLInputElement;

    fireEvent.change(methodSelect, { target: { value: 'none' } });
    expect(clearCheckbox.checked).toBe(true);
    expect(secretInput.disabled).toBe(true);
  });

  it('leaving auth method none keeps the saved secret unless its removal was chosen before', async () => {
    const existingInfo: ServerOAuthClientInfo = {
      ...baseInfo,
      userConfigured: true,
      clientId: 'hs-existing-id',
      hasClientSecret: true,
      tokenEndpointAuthMethod: 'client_secret_post',
    };
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_server_oauth_client') return existingInfo;
      if (cmd === 'set_server_oauth_client') return existingInfo;
      return undefined;
    });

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

    const methodSelect = await screen.findByTestId('oauth-auth-method-select');
    const clearCheckbox = screen.getByTestId('oauth-clear-secret-checkbox') as HTMLInputElement;

    // Trying 'none' and going back to Automatic keeps the saved secret
    fireEvent.change(methodSelect, { target: { value: 'none' } });
    expect(clearCheckbox.checked).toBe(true);
    fireEvent.change(methodSelect, { target: { value: 'auto' } });
    expect(clearCheckbox.checked).toBe(false);

    fireEvent.click(screen.getByTestId('oauth-client-save-btn'));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith(
        'set_server_oauth_client',
        expect.objectContaining({
          request: expect.objectContaining({
            clearClientSecret: false,
            tokenEndpointAuthMethod: 'auto',
          }),
        })
      )
    );

    // A removal chosen before trying 'none' stays chosen
    fireEvent.click(clearCheckbox);
    expect(clearCheckbox.checked).toBe(true);
    fireEvent.change(methodSelect, { target: { value: 'none' } });
    fireEvent.change(methodSelect, { target: { value: 'auto' } });
    expect(clearCheckbox.checked).toBe(true);
  });

  it('rejects whitespace-only secret and incompatible auth method combinations before backend call', async () => {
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
    fireEvent.change(screen.getByTestId('oauth-client-secret-input'), {
      target: { value: '    ' },
    });
    fireEvent.click(screen.getByTestId('oauth-client-save-btn'));

    expect(await screen.findByTestId('oauth-client-modal-error')).toHaveTextContent(
      'Client Secret cannot be whitespace only.'
    );

    fireEvent.change(screen.getByTestId('oauth-client-secret-input'), {
      target: { value: '' },
    });
    fireEvent.change(screen.getByTestId('oauth-auth-method-select'), {
      target: { value: 'client_secret_post' },
    });
    fireEvent.click(screen.getByTestId('oauth-client-save-btn'));

    expect(await screen.findByTestId('oauth-client-modal-error')).toHaveTextContent(
      'A Client Secret is required when using client_secret_post.'
    );
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it('shows load error with Retry button instead of an editable form when initial fetch fails', async () => {
    invokeMock
      .mockRejectedValueOnce(new Error('database temporarily busy'))
      .mockResolvedValueOnce(baseInfo);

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

    expect(await screen.findByTestId('oauth-client-load-error')).toHaveTextContent(
      'database temporarily busy'
    );
    expect(screen.getByTestId('oauth-client-save-btn')).toBeDisabled();

    fireEvent.click(screen.getByTestId('oauth-client-retry-load-btn'));
    expect(await screen.findByTestId('oauth-redirect-uri-value')).toHaveTextContent(
      'http://localhost:45819/oauth2redirect'
    );
  });

  it('surfaces clipboard failures and resets stale info when switching Space', async () => {
    writeTextMock.mockRejectedValueOnce(new Error('Clipboard unavailable'));
    invokeMock
      .mockResolvedValueOnce({
        ...baseInfo,
        userConfigured: true,
        clientId: 'space-a-client',
        hasClientSecret: true,
      })
      .mockRejectedValueOnce(new Error('Space B unavailable'));

    const { rerender } = render(
      <OAuthClientCredentialsModal
        spaceId="space-a"
        serverId="hubspot"
        serverName="HubSpot"
        onClose={vi.fn()}
        onSaved={vi.fn()}
        onCleared={vi.fn()}
      />
    );

    expect(await screen.findByTestId('oauth-client-id-input')).toHaveValue('space-a-client');
    fireEvent.click(screen.getByTestId('oauth-copy-redirect-btn'));
    expect(await screen.findByTestId('oauth-client-modal-error')).toHaveTextContent(
      'Clipboard unavailable'
    );

    // Switch Space while modal stays mounted: Space A info must be cleared immediately
    rerender(
      <OAuthClientCredentialsModal
        spaceId="space-b"
        serverId="hubspot"
        serverName="HubSpot"
        onClose={vi.fn()}
        onSaved={vi.fn()}
        onCleared={vi.fn()}
      />
    );

    expect(await screen.findByTestId('oauth-client-load-error')).toHaveTextContent(
      'Space B unavailable'
    );
    expect(screen.queryByTestId('oauth-client-id-input')).not.toBeInTheDocument();
  });

  it('moves focus into the dialog, reaches the secret toggle by keyboard, and announces errors', async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_server_oauth_client') return baseInfo;
      throw new Error('Saved the new OAuth client, but signing out of the previous one failed');
    });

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

    // In the dialog right away, then on the Client ID field once it loads
    expect(screen.getByTestId('oauth-client-modal')).toHaveFocus();
    const clientIdInput = await screen.findByTestId('oauth-client-id-input');
    await waitFor(() => expect(clientIdInput).toHaveFocus());

    const toggle = screen.getByRole('button', { name: 'Show secret' });
    expect(toggle).not.toHaveAttribute('tabindex');
    fireEvent.click(toggle);
    expect(screen.getByTestId('oauth-client-secret-input')).toHaveAttribute('type', 'text');
    expect(screen.getByRole('button', { name: 'Hide secret' })).toBeInTheDocument();

    fireEvent.change(clientIdInput, { target: { value: 'hs-client-123' } });
    fireEvent.click(screen.getByTestId('oauth-client-save-btn'));
    expect(await screen.findByRole('alert')).toHaveTextContent(
      'signing out of the previous one failed'
    );
  });
});
