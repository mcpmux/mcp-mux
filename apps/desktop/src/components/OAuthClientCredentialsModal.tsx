/**
 * OAuthClientCredentialsModal - Configure pre-registered (user-supplied) OAuth client
 * credentials for remote HTTP MCP servers that do not support Dynamic Client Registration
 * (e.g. HubSpot Remote MCP).
 *
 * Security invariants:
 * - Never receives or pre-fills a previously stored `client_secret`.
 * - Only displays whether a secret is currently saved (`hasClientSecret`).
 * - Leaving the secret input blank preserves any saved encrypted secret unless
 *   the user explicitly checks "Remove saved secret".
 */

import { useEffect, useState } from 'react';
import {
  AlertTriangle,
  Check,
  Copy,
  Eye,
  EyeOff,
  KeyRound,
  Loader2,
  ShieldCheck,
  Trash2,
  X,
} from 'lucide-react';
import {
  clearServerOAuthClient,
  getServerOAuthClient,
  setServerOAuthClient,
  type OAuthRedirectHost,
  type ServerOAuthClientInfo,
  type TokenEndpointAuthMethod,
} from '@/lib/api/oauthClient';

export interface OAuthClientCredentialsModalProps {
  spaceId: string;
  serverId: string;
  serverName: string;
  authInstructions?: string | null;
  dcrUnsupported?: boolean;
  canConnect?: boolean;
  onClose: () => void;
  onSaved: (info: ServerOAuthClientInfo, shouldConnect: boolean) => void;
  onCleared: () => void;
}

export function OAuthClientCredentialsModal({
  spaceId,
  serverId,
  serverName,
  authInstructions,
  dcrUnsupported = false,
  canConnect = false,
  onClose,
  onSaved,
  onCleared,
}: OAuthClientCredentialsModalProps) {
  const [info, setInfo] = useState<ServerOAuthClientInfo | null>(null);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [clearing, setClearing] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [clientId, setClientId] = useState('');
  const [clientSecret, setClientSecret] = useState('');
  const [showSecret, setShowSecret] = useState(false);
  const [clearSecret, setClearSecret] = useState(false);
  const [authMethod, setAuthMethod] = useState<TokenEndpointAuthMethod>('auto');
  const [redirectHost, setRedirectHost] = useState<OAuthRedirectHost>('localhost');
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    let active = true;
    setLoading(true);
    setError(null);

    getServerOAuthClient(spaceId, serverId)
      .then((data) => {
        if (!active) return;
        setInfo(data);
        if (data.userConfigured) {
          setClientId(data.clientId ?? '');
          setRedirectHost(data.redirectHost);
          setAuthMethod((data.tokenEndpointAuthMethod as TokenEndpointAuthMethod | null) ?? 'auto');
        } else {
          setClientId('');
          setRedirectHost('localhost');
          setAuthMethod('auto');
        }
        setClientSecret('');
        setClearSecret(false);
      })
      .catch((err) => {
        if (!active) return;
        setError(err instanceof Error ? err.message : String(err));
      })
      .finally(() => {
        if (active) setLoading(false);
      });

    return () => {
      active = false;
    };
  }, [spaceId, serverId]);

  const activeRedirectUri = info
    ? redirectHost === 'localhost'
      ? info.localhostRedirectUri
      : info.loopbackIpRedirectUri
    : '';

  const hasEffectiveSecret =
    !clearSecret &&
    (clientSecret.trim().length > 0 || Boolean(info?.userConfigured && info?.hasClientSecret));

  const validateBeforeSave = (): string | null => {
    if (!clientId.trim()) {
      return 'Client ID is required.';
    }
    if (
      (authMethod === 'client_secret_post' || authMethod === 'client_secret_basic') &&
      !hasEffectiveSecret
    ) {
      return `A Client Secret is required when using ${authMethod}.`;
    }
    if (authMethod === 'none' && hasEffectiveSecret) {
      return "Token endpoint auth method 'none' cannot be combined with a Client Secret.";
    }
    return null;
  };

  const handleCopyRedirectUri = async () => {
    if (!activeRedirectUri) return;
    try {
      await navigator.clipboard.writeText(activeRedirectUri);
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to copy redirect URL');
    }
  };

  const handleSave = async (shouldConnect: boolean) => {
    const validationError = validateBeforeSave();
    if (validationError) {
      setError(validationError);
      return;
    }

    setError(null);
    setSaving(true);
    try {
      const updated = await setServerOAuthClient(spaceId, serverId, {
        clientId: clientId.trim(),
        clientSecret: clientSecret.length > 0 ? clientSecret : undefined,
        clearClientSecret: clearSecret,
        tokenEndpointAuthMethod: authMethod === 'auto' ? null : authMethod,
        redirectHost,
      });
      onSaved(updated, shouldConnect);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setSaving(false);
    }
  };

  const handleClear = async () => {
    setError(null);
    setClearing(true);
    try {
      await clearServerOAuthClient(spaceId, serverId);
      onCleared();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setClearing(false);
    }
  };

  const busy = loading || saving || clearing;

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4 backdrop-blur-sm"
      data-testid="oauth-client-modal-overlay"
    >
      <div
        className="dropdown-menu animate-in fade-in scale-in flex max-h-[90vh] w-full max-w-lg flex-col overflow-hidden duration-150"
        data-testid="oauth-client-modal"
        role="dialog"
        aria-modal="true"
        aria-labelledby="oauth-client-modal-title"
      >
        {/* Header */}
        <div className="flex items-start justify-between gap-3 px-6 pb-4 pt-6">
          <div className="flex items-start gap-3">
            <span className="mt-0.5 flex h-9 w-9 shrink-0 items-center justify-center rounded-lg bg-[rgb(var(--primary))]/10 text-[rgb(var(--primary))]">
              <KeyRound className="h-5 w-5" />
            </span>
            <div>
              <h3
                id="oauth-client-modal-title"
                className="text-lg font-semibold text-[rgb(var(--foreground))]"
              >
                OAuth Client for {serverName}
              </h3>
              <p className="mt-0.5 text-xs text-[rgb(var(--muted))]">
                Provide credentials from a pre-registered OAuth app when the server does not support
                automatic Dynamic Client Registration.
              </p>
            </div>
          </div>
          <button
            type="button"
            onClick={onClose}
            disabled={saving || clearing}
            className="rounded-lg p-1 text-[rgb(var(--muted))] transition-colors hover:bg-[rgb(var(--surface-hover))] hover:text-[rgb(var(--foreground))]"
            aria-label="Close"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        {/* Scrollable body */}
        <div className="flex-1 space-y-4 overflow-y-auto px-6 pb-4">
          {dcrUnsupported && (
            <div
              className="flex items-start gap-2.5 rounded-lg border border-amber-300 bg-amber-50 p-3 text-xs text-amber-800 dark:border-amber-700/60 dark:bg-amber-900/20 dark:text-amber-200"
              data-testid="oauth-dcr-unsupported-banner"
            >
              <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
              <div>
                <p className="font-semibold">Pre-registered OAuth client required</p>
                <p className="mt-0.5">
                  This server does not support Dynamic Client Registration. Copy McpMux&apos;s
                  Redirect URL into your provider&apos;s OAuth app settings, then enter the Client
                  ID and Client Secret below.
                </p>
              </div>
            </div>
          )}

          {authInstructions && (
            <div
              className="rounded-lg border border-[rgb(var(--border-subtle))] bg-[rgb(var(--surface-dim))] p-3 text-xs text-[rgb(var(--muted))]"
              data-testid="oauth-auth-instructions"
            >
              <p className="mb-1 font-medium text-[rgb(var(--foreground))]">Setup instructions</p>
              <p className="whitespace-pre-line">{authInstructions}</p>
            </div>
          )}

          {loading ? (
            <div className="flex items-center justify-center py-8 text-sm text-[rgb(var(--muted))]">
              <Loader2 className="mr-2 h-4 w-4 animate-spin" />
              Loading OAuth client settings...
            </div>
          ) : (
            <>
              {/* OAuth Redirect URL */}
              <div className="space-y-2 rounded-lg border border-[rgb(var(--border-subtle))] bg-[rgb(var(--surface))] p-3">
                <div className="flex items-center justify-between gap-2">
                  <label className="text-xs font-medium text-[rgb(var(--foreground))]">
                    OAuth Redirect URL
                  </label>
                  <div className="inline-flex rounded-md border border-[rgb(var(--border))] bg-[rgb(var(--surface-dim))] p-0.5 text-xs">
                    <button
                      type="button"
                      onClick={() => setRedirectHost('localhost')}
                      className={`rounded px-2 py-0.5 transition-colors ${
                        redirectHost === 'localhost'
                          ? 'bg-[rgb(var(--surface-elevated))] font-medium text-[rgb(var(--foreground))] shadow-sm'
                          : 'text-[rgb(var(--muted))] hover:text-[rgb(var(--foreground))]'
                      }`}
                      data-testid="oauth-redirect-host-localhost"
                    >
                      localhost
                    </button>
                    <button
                      type="button"
                      onClick={() => setRedirectHost('127.0.0.1')}
                      className={`rounded px-2 py-0.5 transition-colors ${
                        redirectHost === '127.0.0.1'
                          ? 'bg-[rgb(var(--surface-elevated))] font-medium text-[rgb(var(--foreground))] shadow-sm'
                          : 'text-[rgb(var(--muted))] hover:text-[rgb(var(--foreground))]'
                      }`}
                      data-testid="oauth-redirect-host-ip"
                    >
                      127.0.0.1
                    </button>
                  </div>
                </div>

                <div className="flex items-center gap-2">
                  <code
                    className="flex-1 truncate rounded-md border border-[rgb(var(--border))] bg-[rgb(var(--surface-dim))] px-2.5 py-1.5 font-mono text-xs text-[rgb(var(--foreground))]"
                    data-testid="oauth-redirect-uri-value"
                    title={activeRedirectUri}
                  >
                    {activeRedirectUri}
                  </code>
                  <button
                    type="button"
                    onClick={handleCopyRedirectUri}
                    className="inline-flex shrink-0 items-center gap-1.5 rounded-md border border-[rgb(var(--border))] bg-[rgb(var(--surface-elevated))] px-2.5 py-1.5 text-xs font-medium text-[rgb(var(--foreground))] transition-colors hover:bg-[rgb(var(--surface-hover))]"
                    data-testid="oauth-copy-redirect-btn"
                  >
                    {copied ? (
                      <>
                        <Check className="h-3.5 w-3.5 text-[rgb(var(--success))]" />
                        Copied
                      </>
                    ) : (
                      <>
                        <Copy className="h-3.5 w-3.5" />
                        Copy
                      </>
                    )}
                  </button>
                </div>

                <p className="text-[11px] text-[rgb(var(--muted))]">
                  Add this exact URL as an allowed Redirect URL in your provider&apos;s OAuth app.
                  Use <span className="font-mono">localhost</span> for providers such as HubSpot
                  that reject raw IP addresses.
                </p>
              </div>

              {/* Client ID */}
              <div>
                <label
                  htmlFor="oauth-client-id-input"
                  className="mb-1 block text-sm font-medium text-[rgb(var(--foreground))]"
                >
                  Client ID <span className="text-[rgb(var(--error))]">*</span>
                </label>
                <input
                  id="oauth-client-id-input"
                  type="text"
                  value={clientId}
                  onChange={(e) => {
                    setClientId(e.target.value);
                    if (error) setError(null);
                  }}
                  placeholder="Enter pre-registered OAuth client_id"
                  autoComplete="off"
                  spellCheck={false}
                  disabled={busy}
                  className="input w-full font-mono text-sm"
                  data-testid="oauth-client-id-input"
                />
              </div>

              {/* Client Secret */}
              <div>
                <div className="mb-1 flex items-center justify-between">
                  <label
                    htmlFor="oauth-client-secret-input"
                    className="text-sm font-medium text-[rgb(var(--foreground))]"
                  >
                    Client Secret{' '}
                    <span className="text-xs font-normal text-[rgb(var(--muted))]">(optional)</span>
                  </label>
                  {info?.userConfigured && info.hasClientSecret && !clearSecret && (
                    <span
                      className="inline-flex items-center gap-1 rounded bg-[rgb(var(--success))]/15 px-1.5 py-0.5 text-[11px] font-medium text-[rgb(var(--success))]"
                      data-testid="oauth-secret-saved-badge"
                    >
                      <ShieldCheck className="h-3 w-3" />
                      Secret saved (encrypted)
                    </span>
                  )}
                </div>
                <div className="relative">
                  <input
                    id="oauth-client-secret-input"
                    type={showSecret ? 'text' : 'password'}
                    value={clientSecret}
                    onChange={(e) => {
                      setClientSecret(e.target.value);
                      if (e.target.value.length > 0 && clearSecret) {
                        setClearSecret(false);
                      }
                      if (error) setError(null);
                    }}
                    placeholder={
                      info?.userConfigured && info.hasClientSecret && !clearSecret
                        ? 'Leave blank to keep saved secret'
                        : 'Leave blank for public PKCE clients'
                    }
                    autoComplete="new-password"
                    spellCheck={false}
                    disabled={busy}
                    className="input w-full pr-9 font-mono text-sm"
                    data-testid="oauth-client-secret-input"
                  />
                  <button
                    type="button"
                    onClick={() => setShowSecret((prev) => !prev)}
                    className="absolute inset-y-0 right-0 flex items-center px-2.5 text-[rgb(var(--muted))] hover:text-[rgb(var(--foreground))]"
                    aria-label={showSecret ? 'Hide secret' : 'Show secret'}
                    tabIndex={-1}
                  >
                    {showSecret ? <EyeOff className="h-4 w-4" /> : <Eye className="h-4 w-4" />}
                  </button>
                </div>
                <p className="mt-1 text-[11px] text-[rgb(var(--muted))]">
                  Encrypted at rest in local storage and never displayed again after saving.
                </p>

                {info?.userConfigured && info.hasClientSecret && (
                  <label className="mt-2 flex cursor-pointer items-center gap-2 text-xs text-[rgb(var(--muted))]">
                    <input
                      type="checkbox"
                      checked={clearSecret}
                      onChange={(e) => {
                        setClearSecret(e.target.checked);
                        if (e.target.checked) {
                          setClientSecret('');
                        }
                      }}
                      disabled={busy}
                      className="h-3.5 w-3.5 rounded border-[rgb(var(--border))]"
                      data-testid="oauth-clear-secret-checkbox"
                    />
                    Remove saved client secret (switch to public client)
                  </label>
                )}
              </div>

              {/* Token Endpoint Auth Method */}
              <div>
                <label
                  htmlFor="oauth-auth-method-select"
                  className="mb-1 block text-sm font-medium text-[rgb(var(--foreground))]"
                >
                  Token Endpoint Auth Method
                </label>
                <select
                  id="oauth-auth-method-select"
                  value={authMethod}
                  onChange={(e) => {
                    setAuthMethod(e.target.value as TokenEndpointAuthMethod);
                    if (error) setError(null);
                  }}
                  disabled={busy}
                  className="input w-full text-sm"
                  data-testid="oauth-auth-method-select"
                >
                  <option value="auto">Automatic (recommended — matches server metadata)</option>
                  <option value="client_secret_post">client_secret_post (form body)</option>
                  <option value="client_secret_basic">
                    client_secret_basic (Authorization header)
                  </option>
                  <option value="none">none (public client / PKCE only)</option>
                </select>
              </div>
            </>
          )}

          {error && (
            <div
              className="rounded-lg border border-[rgb(var(--error))]/30 bg-[rgb(var(--error))]/10 p-3 text-xs text-[rgb(var(--error))]"
              data-testid="oauth-client-modal-error"
            >
              {error}
            </div>
          )}
        </div>

        {/* Pinned footer */}
        <div className="flex items-center justify-between gap-2 border-t border-[rgb(var(--border))] px-6 py-4">
          <div>
            {info?.userConfigured && (
              <button
                type="button"
                onClick={handleClear}
                disabled={busy}
                className="inline-flex items-center gap-1.5 rounded-lg border border-[rgb(var(--error))]/40 px-3 py-2 text-xs font-medium text-[rgb(var(--error))] transition-colors hover:bg-[rgb(var(--error))]/10 disabled:opacity-50"
                data-testid="oauth-clear-custom-client-btn"
              >
                {clearing ? (
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                ) : (
                  <Trash2 className="h-3.5 w-3.5" />
                )}
                Clear Custom Client
              </button>
            )}
          </div>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={onClose}
              disabled={saving || clearing}
              className="rounded-lg border border-[rgb(var(--border))] px-4 py-2 text-sm text-[rgb(var(--muted))] transition-colors hover:bg-[rgb(var(--surface-hover))] disabled:opacity-50"
              data-testid="oauth-client-cancel-btn"
            >
              Cancel
            </button>
            <button
              type="button"
              onClick={() => handleSave(false)}
              disabled={busy || !clientId.trim()}
              className="rounded-lg border border-[rgb(var(--border))] bg-[rgb(var(--surface-elevated))] px-4 py-2 text-sm font-medium text-[rgb(var(--foreground))] transition-colors hover:bg-[rgb(var(--surface-hover))] disabled:opacity-50"
              data-testid="oauth-client-save-btn"
            >
              {saving ? 'Saving...' : 'Save'}
            </button>
            {canConnect && (
              <button
                type="button"
                onClick={() => handleSave(true)}
                disabled={busy || !clientId.trim()}
                className="rounded-lg bg-[rgb(var(--primary))] px-4 py-2 text-sm font-medium text-[rgb(var(--primary-foreground))] transition-colors hover:bg-[rgb(var(--primary-hover))] disabled:opacity-50"
                data-testid="oauth-client-save-connect-btn"
              >
                {saving ? 'Saving...' : 'Save & Connect'}
              </button>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
