import { invoke } from '@tauri-apps/api/core';

export type OAuthRedirectHost = 'localhost' | '127.0.0.1';

export type TokenEndpointAuthMethod =
  | 'auto'
  | 'client_secret_post'
  | 'client_secret_basic'
  | 'none';

/** McpMux's active loopback OAuth redirect URLs for external OAuth app setup. */
export interface OAuthRedirectInfo {
  callbackPort: number;
  localhostRedirectUri: string;
  loopbackIpRedirectUri: string;
}

/**
 * Safe metadata about a server's outbound OAuth client configuration.
 * Never includes `client_secret` — only reports `hasClientSecret`.
 */
export interface ServerOAuthClientInfo {
  serverId: string;
  spaceId: string;
  userConfigured: boolean;
  clientId: string | null;
  hasClientSecret: boolean;
  tokenEndpointAuthMethod: string | null;
  redirectHost: OAuthRedirectHost;
  redirectUri: string;
  callbackPort: number;
  localhostRedirectUri: string;
  loopbackIpRedirectUri: string;
  /** Scopes requested for a user-configured client, when overridden. */
  scopes?: string | null;
}

/** Request payload for saving a pre-registered OAuth client. */
export interface SetServerOAuthClientRequest {
  clientId: string;
  clientSecret?: string | null;
  clearClientSecret?: boolean;
  tokenEndpointAuthMethod?: TokenEndpointAuthMethod | null;
  redirectHost?: OAuthRedirectHost;
  /**
   * Scopes to request (space- or comma-separated). Omitted keeps the saved
   * scopes; an empty string requests the scopes the server advertises.
   */
  scopes?: string;
}

/** Get McpMux's active loopback OAuth redirect URLs. */
export async function getOAuthRedirectInfo(): Promise<OAuthRedirectInfo> {
  return invoke<OAuthRedirectInfo>('get_oauth_redirect_info');
}

/** Get safe metadata about a server's outbound OAuth client configuration. */
export async function getServerOAuthClient(
  spaceId: string,
  serverId: string
): Promise<ServerOAuthClientInfo> {
  return invoke<ServerOAuthClientInfo>('get_server_oauth_client', {
    spaceId,
    serverId,
  });
}

/** List safe outbound OAuth client metadata for all servers in a Space. */
export async function listSpaceOAuthClients(
  spaceId: string
): Promise<Record<string, ServerOAuthClientInfo>> {
  const result = await invoke<Record<string, ServerOAuthClientInfo> | null | undefined>(
    'list_space_oauth_clients',
    {
      spaceId,
    }
  );
  return result ?? {};
}

/** Save a pre-registered (user-supplied) OAuth client for an installed HTTP server. */
export async function setServerOAuthClient(
  spaceId: string,
  serverId: string,
  request: SetServerOAuthClientRequest
): Promise<ServerOAuthClientInfo> {
  return invoke<ServerOAuthClientInfo>('set_server_oauth_client', {
    spaceId,
    serverId,
    request,
  });
}

/** Clear custom OAuth client credentials and revert to CIMD/DCR discovery. */
export async function clearServerOAuthClient(
  spaceId: string,
  serverId: string
): Promise<ServerOAuthClientInfo> {
  return invoke<ServerOAuthClientInfo>('clear_server_oauth_client', {
    spaceId,
    serverId,
  });
}

/**
 * Whether an error message indicates that the remote authorization server
 * does not support Dynamic Client Registration (DCR) and needs a pre-registered
 * OAuth client.
 */
export function isDcrNotSupportedError(message?: string | null): boolean {
  if (!message) return false;
  const lower = message.toLowerCase();
  return (
    lower.includes('[dcr_not_supported]') ||
    lower.includes('registration_not_supported') ||
    lower.includes('dynamic client registration not supported') ||
    lower.includes('does not support dynamic client registration')
  );
}
