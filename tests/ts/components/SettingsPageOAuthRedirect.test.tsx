import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { invoke } from '@tauri-apps/api/core';

const { gatewayEventCallbacks, getOAuthRedirectInfoMock } = vi.hoisted(() => ({
  gatewayEventCallbacks: [] as Array<(payload: { action: string }) => void>,
  getOAuthRedirectInfoMock: vi.fn(),
}));

vi.mock('@/stores', () => ({
  useAppStore: (selector: (s: Record<string, unknown>) => unknown) =>
    selector({
      setTheme: vi.fn(),
      setAnalyticsEnabled: vi.fn(),
    }),
  useTheme: () => 'dark',
  useAnalyticsEnabled: () => false,
  usePendingSettingsSection: () => null,
  useSetPendingSettingsSection: () => vi.fn(),
  useNavigateTo: () => vi.fn(),
}));

vi.mock('@/features/settings/UpdateChecker', () => ({ UpdateChecker: () => null }));
vi.mock('@/features/gateway/useGatewayControl', () => ({
  useGatewayControl: () => ({
    restart: vi.fn(),
    ConfirmDialogElement: null,
  }),
}));
vi.mock('@/hooks/useDomainEvents', () => ({
  useGatewayEvents: (cb: (payload: { action: string }) => void) => {
    gatewayEventCallbacks.push(cb);
  },
}));
vi.mock('@/lib/api/featureSets', () => ({
  getStarterAutoIncludeDefault: async () => true,
  setStarterAutoIncludeDefault: async () => {},
}));
vi.mock('@/lib/api/oauthClient', () => ({
  getOAuthRedirectInfo: getOAuthRedirectInfoMock,
}));

import { SettingsPage } from '@/features/settings/SettingsPage';

const invokeMock = vi.mocked(invoke);
const writeTextMock = vi.fn().mockResolvedValue(undefined);

describe('SettingsPage OAuth Redirect URL & port validation', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    gatewayEventCallbacks.length = 0;
    writeTextMock.mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', {
      value: { writeText: writeTextMock },
      configurable: true,
    });

    getOAuthRedirectInfoMock.mockResolvedValue({
      callbackPort: 45819,
      localhostRedirectUri: 'http://localhost:45819/oauth2redirect',
      loopbackIpRedirectUri: 'http://127.0.0.1:45819/oauth2redirect',
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case 'get_gateway_port_settings':
          return { configuredPort: null, defaultPort: 45818, activePort: 45818 };
        case 'get_gateway_public_url_settings':
          return {
            configuredPublicBaseUrl: null,
            activePublicBaseUrl: null,
            localBaseUrl: 'http://localhost:45818',
          };
        case 'get_logs_path':
          return '/tmp/mcpmux/logs';
        case 'get_log_retention_days':
          return 7;
        case 'get_startup_settings':
          return { autoLaunch: false, startMinimized: false, closeToTray: true };
        case 'get_gateway_auth_disabled':
          return false;
        case 'get_gateway_network_access':
          return false;
        default:
          return null;
      }
    });
  });

  it('displays localhost and loopback IP redirect URLs, rejects colliding gateway port 45819, and reloads on gateway-changed', async () => {
    render(<SettingsPage />);

    expect(await screen.findByTestId('settings-oauth-redirect-uri')).toHaveTextContent(
      'http://localhost:45819/oauth2redirect'
    );
    expect(screen.getByTestId('settings-oauth-loopback-ip-redirect-uri')).toHaveTextContent(
      'http://127.0.0.1:45819/oauth2redirect'
    );

    // Copy both localhost and 127.0.0.1 redirect URLs
    fireEvent.click(screen.getByTestId('copy-oauth-redirect-url-btn'));
    await waitFor(() =>
      expect(writeTextMock).toHaveBeenCalledWith('http://localhost:45819/oauth2redirect')
    );

    fireEvent.click(screen.getByTestId('copy-oauth-loopback-ip-redirect-url-btn'));
    await waitFor(() =>
      expect(writeTextMock).toHaveBeenCalledWith('http://127.0.0.1:45819/oauth2redirect')
    );

    // Setting gateway port equal to the OAuth callback port (45819) must be rejected
    const portInput = screen.getByTestId('gateway-port-input');
    fireEvent.change(portInput, { target: { value: '45819' } });
    fireEvent.click(screen.getByTestId('gateway-port-save-btn'));
    expect(await screen.findByTestId('gateway-port-error')).toHaveTextContent(
      'Port 45819 is reserved for OAuth callbacks'
    );

    // gateway-changed event triggers OAuth redirect info refresh
    getOAuthRedirectInfoMock.mockResolvedValueOnce({
      callbackPort: 45900,
      localhostRedirectUri: 'http://localhost:45900/oauth2redirect',
      loopbackIpRedirectUri: 'http://127.0.0.1:45900/oauth2redirect',
    });
    expect(gatewayEventCallbacks.length).toBeGreaterThan(0);
    gatewayEventCallbacks[0]({ action: 'started' });

    await waitFor(() =>
      expect(screen.getByTestId('settings-oauth-redirect-uri')).toHaveTextContent(
        'http://localhost:45900/oauth2redirect'
      )
    );
  });
});
