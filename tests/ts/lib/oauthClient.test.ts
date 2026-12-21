import { describe, it, expect, vi, beforeEach } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import {
  clearServerOAuthClient,
  getOAuthRedirectInfo,
  getServerOAuthClient,
  isDcrNotSupportedError,
  listSpaceOAuthClients,
  setServerOAuthClient,
} from '@/lib/api/oauthClient';

const invokeMock = vi.mocked(invoke);

beforeEach(() => {
  invokeMock.mockReset();
});

describe('oauthClient API helpers', () => {
  it('listSpaceOAuthClients defaults null/undefined IPC responses to an empty object', async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    expect(await listSpaceOAuthClients('space-1')).toEqual({});

    invokeMock.mockResolvedValueOnce(null);
    expect(await listSpaceOAuthClients('space-1')).toEqual({});
  });

  it('forwards invoke payloads for redirect info, get, set, and clear', async () => {
    invokeMock.mockResolvedValueOnce({
      callbackPort: 45819,
      localhostRedirectUri: 'http://localhost:45819/oauth2redirect',
      loopbackIpRedirectUri: 'http://127.0.0.1:45819/oauth2redirect',
    });
    const redirect = await getOAuthRedirectInfo();
    expect(redirect.callbackPort).toBe(45819);
    expect(invokeMock).toHaveBeenCalledWith('get_oauth_redirect_info');

    invokeMock.mockResolvedValueOnce({ serverId: 'hubspot', userConfigured: false });
    await getServerOAuthClient('space-1', 'hubspot');
    expect(invokeMock).toHaveBeenCalledWith('get_server_oauth_client', {
      spaceId: 'space-1',
      serverId: 'hubspot',
    });

    invokeMock.mockResolvedValueOnce({ serverId: 'hubspot', userConfigured: true });
    await setServerOAuthClient('space-1', 'hubspot', {
      clientId: 'cid',
      tokenEndpointAuthMethod: 'client_secret_post',
      redirectHost: 'localhost',
    });
    expect(invokeMock).toHaveBeenCalledWith('set_server_oauth_client', {
      spaceId: 'space-1',
      serverId: 'hubspot',
      request: {
        clientId: 'cid',
        tokenEndpointAuthMethod: 'client_secret_post',
        redirectHost: 'localhost',
      },
    });

    invokeMock.mockResolvedValueOnce({ serverId: 'hubspot', userConfigured: false });
    await clearServerOAuthClient('space-1', 'hubspot');
    expect(invokeMock).toHaveBeenCalledWith('clear_server_oauth_client', {
      spaceId: 'space-1',
      serverId: 'hubspot',
    });
  });

  it('detects all DCR-not-supported error variants', () => {
    expect(isDcrNotSupportedError('HTTP 401: Unauthorized [dcr_not_supported]')).toBe(true);
    expect(isDcrNotSupportedError('{"error":"registration_not_supported"}')).toBe(true);
    expect(isDcrNotSupportedError('Dynamic client registration not supported')).toBe(true);
    expect(isDcrNotSupportedError('Provider does not support dynamic client registration')).toBe(
      true
    );
    expect(isDcrNotSupportedError('invalid_client')).toBe(false);
    expect(isDcrNotSupportedError('')).toBe(false);
    expect(isDcrNotSupportedError(undefined)).toBe(false);
  });
});
