/**
 * OAuthClientCredentialsModal - Configure pre-registered (user-supplied) OAuth client
 * credentials for remote HTTP MCP servers that do not support Dynamic Client Registration
 * (e.g. HubSpot Remote MCP).
 *
 * Security invariants:
 * - Never receives or pre-fills a previously stored `client_secret`.
 * - Only displays whether a secret is currently saved (`hasClientSecret`).
 * - Leaving the secret input blank preserves a saved encrypted secret ONLY when
 *   `clientId` is unchanged; changing `clientId` requires entering a new secret
 *   or explicitly checking "Remove saved client secret".
 */

import { type FormEvent, useEffect, useRef, useState } from 'react';
import {
  AlertTriangle,
  Check,
  Copy,
  Eye,
  EyeOff,
  KeyRound,
  Loader2,
  RefreshCw,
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
  const [loadError, setLoadError] = useState<string | null>(null);
  const [reloadNonce, setReloadNonce] = useState(0);
  const [saving, setSaving] = useState(false);
  const [clearing, setClearing] = useState(false);
  const [confirmingClear, setConfirmingClear] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [clientId, setClientId] = useState('');
  const [clientSecret, setClientSecret] = useState('');
  const [showSecret, setShowSecret] = useState(false);
  const [clearSecret, setClearSecret] = useState(false);
  // What "Remove saved client secret" was before choosing 'none' checked it,
  // so leaving 'none' gives it back (null: 'none' didn't check it).
  const clearSecretBeforeNoneRef = useRef<boolean | null>(null);
  const [authMethod, setAuthMethod] = useState<TokenEndpointAuthMethod>('auto');
  const [redirectHost, setRedirectHost] = useState<OAuthRedirectHost>('localhost');
  const [scopes, setScopes] = useState('');
  const [copied, setCopied] = useState(false);

  const targetKey = `${spaceId}:${serverId}`;
  const targetKeyRef = useRef(targetKey);
  targetKeyRef.current = targetKey;

  const mountedRef = useRef(true);
  const copiedTimeoutRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const dialogRef = useRef<HTMLFormElement>(null);
  const clientIdInputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (copiedTimeoutRef.current) {
        clearTimeout(copiedTimeoutRef.current);
      }
    };
  }, []);

  // Focus moves into the dialog when it opens
  useEffect(() => {
    dialogRef.current?.focus();
  }, []);

  const loaded = !loading && !loadError && info !== null;
  // Then to the Client ID field once it can be edited, unless the user has
  // already moved focus elsewhere
  useEffect(() => {
    if (!loaded) return;
    const active = document.activeElement;
    if (!active || active === document.body || active === dialogRef.current) {
      clientIdInputRef.current?.focus();
    }
  }, [loaded]);

  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && !saving && !clearing) {
        onClose();
      }
    };
    window.addEventListener('keydown', handleKeyDown);
    return () => window.removeEventListener('keydown', handleKeyDown);
  }, [onClose, saving, clearing]);

  useEffect(() => {
    let active = true;
    // Immediately clear prior server/Space state so stale credentials or errors
    // from another Space or server can never leak into this target.
    setInfo(null);
    setLoading(true);
    setLoadError(null);
    setError(null);
    setClientId('');
    setClientSecret('');
    setShowSecret(false);
    setClearSecret(false);
    clearSecretBeforeNoneRef.current = null;
    setAuthMethod('auto');
    setRedirectHost('localhost');
    setScopes('');
    setCopied(false);
    setConfirmingClear(false);

    getServerOAuthClient(spaceId, serverId)
      .then((data) => {
        if (!active) return;
        setInfo(data);
        if (data.userConfigured) {
          setClientId(data.clientId ?? '');
          setRedirectHost(data.redirectHost);
          setAuthMethod((data.tokenEndpointAuthMethod as TokenEndpointAuthMethod | null) ?? 'auto');
          setScopes(data.scopes ?? '');
        } else {
          setClientId('');
          setRedirectHost('localhost');
          setAuthMethod('auto');
          setScopes('');
        }
        setClientSecret('');
        setClearSecret(false);
        clearSecretBeforeNoneRef.current = null;
      })
      .catch((err) => {
        if (!active) return;
        setLoadError(err instanceof Error ? err.message : String(err));
      })
      .finally(() => {
        if (active) setLoading(false);
      });

    return () => {
      active = false;
    };
  }, [spaceId, serverId, reloadNonce]);

  const activeRedirectUri = info
    ? redirectHost === 'localhost'
      ? info.localhostRedirectUri
      : info.loopbackIpRedirectUri
    : '';

  const savedClientId = info?.userConfigured ? (info.clientId ?? '') : '';
  const trimmedClientId = clientId.trim();
  const clientIdChanged = Boolean(
    info?.userConfigured && savedClientId && trimmedClientId !== savedClientId
  );
  const hasExistingSavedSecret = Boolean(
    info?.userConfigured && info?.hasClientSecret && !clientIdChanged
  );
  const hasSecretInput = clientSecret.trim().length > 0;
  const isWhitespaceOnlySecret = clientSecret.length > 0 && !hasSecretInput;
  const requiresSecretDecisionOnIdChange = Boolean(
    clientIdChanged && info?.hasClientSecret && !clearSecret && !hasSecretInput
  );

  const hasEffectiveSecret = !clearSecret && (hasSecretInput || hasExistingSavedSecret);

  const validateBeforeSave = (): string | null => {
    if (!info || loadError) {
      return 'OAuth client settings could not be loaded. Retry before saving.';
    }
    if (!trimmedClientId) {
      return 'Client ID is required.';
    }
    if (isWhitespaceOnlySecret) {
      return 'Client Secret cannot be whitespace only.';
    }
    if (requiresSecretDecisionOnIdChange) {
      return 'Client ID changed while a secret is saved. Enter the new Client Secret or check "Remove saved client secret" to clear the previous secret.';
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
      if (!mountedRef.current) return;
      setCopied(true);
      if (copiedTimeoutRef.current) clearTimeout(copiedTimeoutRef.current);
      copiedTimeoutRef.current = setTimeout(() => {
        if (mountedRef.current) setCopied(false);
      }, 2000);
    } catch (err) {
      if (!mountedRef.current) return;
      setError(err instanceof Error ? err.message : 'Failed to copy redirect URL');
    }
  };

  const handleSave = async (shouldConnect: boolean) => {
    const validationError = validateBeforeSave();
    if (validationError) {
      setError(validationError);
      return;
    }

    const requestTarget = targetKeyRef.current;
    setError(null);
    setSaving(true);
    try {
      const updated = await setServerOAuthClient(spaceId, serverId, {
        clientId: trimmedClientId,
        clientSecret: hasSecretInput ? clientSecret : undefined,
        clearClientSecret: clearSecret,
        // Always send the selected method. 'auto' explicitly resets a saved
        // override; null/undefined would mean "keep the saved method".
        tokenEndpointAuthMethod: authMethod,
        redirectHost,
        // Always sent: empty requests the scopes the server advertises.
        scopes: scopes.trim(),
      });
      if (!mountedRef.current || targetKeyRef.current !== requestTarget) return;
      onSaved(updated, shouldConnect);
    } catch (err) {
      if (!mountedRef.current || targetKeyRef.current !== requestTarget) return;
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      if (mountedRef.current && targetKeyRef.current === requestTarget) {
        setSaving(false);
      }
    }
  };

  const handleClear = async () => {
    const requestTarget = targetKeyRef.current;
    setError(null);
    setClearing(true);
    try {
      await clearServerOAuthClient(spaceId, serverId);
      if (!mountedRef.current || targetKeyRef.current !== requestTarget) return;
      onCleared();
    } catch (err) {
      if (!mountedRef.current || targetKeyRef.current !== requestTarget) return;
      setError(err instanceof Error ? err.message : String(err));
      setConfirmingClear(false);
    } finally {
      if (mountedRef.current && targetKeyRef.current === requestTarget) {
        setClearing(false);
      }
    }
  };

  const handleSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    void handleSave(false);
  };

  const busy = loading || saving || clearing;
  const formDisabled = busy || Boolean(loadError) || !info;

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4 backdrop-blur-sm"
      data-testid="oauth-client-modal-overlay"
    >
      <form
        ref={dialogRef}
        tabIndex={-1}
        onSubmit={handleSubmit}
        className="dropdown-menu animate-in fade-in scale-in flex max-h-[90vh] w-full max-w-lg flex-col overflow-hidden outline-none duration-150"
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
            className="rounded-lg p-1 text-[rgb(var(--muted))] transition-colors hover:bg-[rgb(var(--surface-hover))] hover:text-[rgb(var(--foreground))] disabled:opacity-50"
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
          ) : loadError ? (
            <div
              className="space-y-3 rounded-lg border border-[rgb(var(--error))]/30 bg-[rgb(var(--error))]/10 p-4 text-xs text-[rgb(var(--error))]"
              data-testid="oauth-client-load-error"
            >
              <p className="font-semibold">Failed to load OAuth client settings</p>
              <p>{loadError}</p>
              <button
                type="button"
                onClick={() => setReloadNonce((n) => n + 1)}
                className="inline-flex items-center gap-1.5 rounded-md border border-[rgb(var(--border))] bg-[rgb(var(--surface-elevated))] px-3 py-1.5 text-xs font-medium text-[rgb(var(--foreground))] transition-colors hover:bg-[rgb(var(--surface-hover))]"
                data-testid="oauth-client-retry-load-btn"
              >
                <RefreshCw className="h-3.5 w-3.5" />
                Retry
              </button>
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
                      disabled={busy}
                      aria-pressed={redirectHost === 'localhost'}
                      className={`rounded px-2 py-0.5 transition-colors disabled:opacity-50 ${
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
                      disabled={busy}
                      aria-pressed={redirectHost === '127.0.0.1'}
                      className={`rounded px-2 py-0.5 transition-colors disabled:opacity-50 ${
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
                    disabled={!activeRedirectUri || busy}
                    className="inline-flex shrink-0 items-center gap-1.5 rounded-md border border-[rgb(var(--border))] bg-[rgb(var(--surface-elevated))] px-2.5 py-1.5 text-xs font-medium text-[rgb(var(--foreground))] transition-colors hover:bg-[rgb(var(--surface-hover))] disabled:opacity-50"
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
                  ref={clientIdInputRef}
                  id="oauth-client-id-input"
                  type="text"
                  value={clientId}
                  onChange={(e) => {
                    setClientId(e.target.value);
                    if (error) setError(null);
                  }}
                  placeholder="Enter pre-registered OAuth client_id"
                  autoComplete="off"
                  autoCorrect="off"
                  autoCapitalize="off"
                  spellCheck={false}
                  disabled={formDisabled}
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
                  {hasExistingSavedSecret && !clearSecret && (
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
                      if (e.target.value.trim().length > 0 && clearSecret) {
                        setClearSecret(false);
                      }
                      if (error) setError(null);
                    }}
                    placeholder={
                      authMethod === 'none'
                        ? 'Disabled for public PKCE clients (auth method: none)'
                        : requiresSecretDecisionOnIdChange
                          ? 'Enter new Client Secret for this Client ID'
                          : hasExistingSavedSecret && !clearSecret
                            ? 'Leave blank to keep saved secret'
                            : 'Leave blank for public PKCE clients'
                    }
                    autoComplete="new-password"
                    autoCorrect="off"
                    autoCapitalize="off"
                    spellCheck={false}
                    disabled={formDisabled || authMethod === 'none'}
                    className="input w-full pr-9 font-mono text-sm"
                    data-testid="oauth-client-secret-input"
                  />
                  <button
                    type="button"
                    onClick={() => setShowSecret((prev) => !prev)}
                    disabled={formDisabled || authMethod === 'none'}
                    className="absolute inset-y-0 right-0 flex items-center px-2.5 text-[rgb(var(--muted))] hover:text-[rgb(var(--foreground))] disabled:opacity-50"
                    aria-label={showSecret ? 'Hide secret' : 'Show secret'}
                    aria-controls="oauth-client-secret-input"
                  >
                    {showSecret ? <EyeOff className="h-4 w-4" /> : <Eye className="h-4 w-4" />}
                  </button>
                </div>
                <p className="mt-1 text-[11px] text-[rgb(var(--muted))]">
                  Encrypted at rest in local storage and never displayed again after saving.
                </p>

                {requiresSecretDecisionOnIdChange && (
                  <p
                    className="mt-1.5 text-[11px] text-amber-700 dark:text-amber-300"
                    data-testid="oauth-client-id-changed-secret-hint"
                  >
                    Client ID changed — enter the new Client Secret or check &ldquo;Remove saved
                    client secret&rdquo; below so the previous app&apos;s secret is not reused.
                  </p>
                )}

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
                        if (error) setError(null);
                      }}
                      disabled={formDisabled || authMethod === 'none'}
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
                    const next = e.target.value as TokenEndpointAuthMethod;
                    const previous = authMethod;
                    setAuthMethod(next);
                    if (next === 'none') {
                      setClientSecret('');
                      if (
                        info?.userConfigured &&
                        info.hasClientSecret &&
                        clearSecretBeforeNoneRef.current === null
                      ) {
                        clearSecretBeforeNoneRef.current = clearSecret;
                        setClearSecret(true);
                      }
                    } else if (previous === 'none' && clearSecretBeforeNoneRef.current !== null) {
                      // 'none' removed the saved secret only for itself: leaving
                      // it keeps the secret again, unless removal was chosen
                      // before.
                      setClearSecret(clearSecretBeforeNoneRef.current);
                      clearSecretBeforeNoneRef.current = null;
                    }
                    if (error) setError(null);
                  }}
                  disabled={formDisabled}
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

              {/* Scopes */}
              <div>
                <label
                  htmlFor="oauth-scopes-input"
                  className="mb-1 block text-sm font-medium text-[rgb(var(--foreground))]"
                >
                  Scopes{' '}
                  <span className="text-xs font-normal text-[rgb(var(--muted))]">(optional)</span>
                </label>
                <input
                  id="oauth-scopes-input"
                  type="text"
                  value={scopes}
                  onChange={(e) => {
                    setScopes(e.target.value);
                    if (error) setError(null);
                  }}
                  placeholder="Leave empty to request the scopes the server advertises"
                  autoComplete="off"
                  autoCorrect="off"
                  autoCapitalize="off"
                  spellCheck={false}
                  disabled={formDisabled}
                  className="input w-full font-mono text-sm"
                  data-testid="oauth-scopes-input"
                />
                <p className="mt-1 text-xs text-[rgb(var(--muted))]">
                  The scopes your OAuth app allows, separated by spaces.
                </p>
              </div>
            </>
          )}

          {error && (
            <div
              role="alert"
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
            {info?.userConfigured &&
              !loadError &&
              (confirmingClear ? (
                <div className="flex items-center gap-1.5">
                  <button
                    type="button"
                    onClick={handleClear}
                    disabled={busy}
                    className="inline-flex items-center gap-1.5 rounded-lg bg-[rgb(var(--error))] px-3 py-2 text-xs font-medium text-white transition-colors hover:bg-[rgb(var(--error))]/90 disabled:opacity-50"
                    data-testid="oauth-confirm-clear-custom-client-btn"
                  >
                    {clearing ? (
                      <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    ) : (
                      <Trash2 className="h-3.5 w-3.5" />
                    )}
                    Confirm Clear
                  </button>
                  <button
                    type="button"
                    onClick={() => setConfirmingClear(false)}
                    disabled={busy}
                    className="rounded-lg border border-[rgb(var(--border))] px-2.5 py-2 text-xs text-[rgb(var(--muted))] transition-colors hover:bg-[rgb(var(--surface-hover))] disabled:opacity-50"
                    data-testid="oauth-cancel-clear-custom-client-btn"
                  >
                    Keep
                  </button>
                </div>
              ) : (
                <button
                  type="button"
                  onClick={() => setConfirmingClear(true)}
                  disabled={busy}
                  className="inline-flex items-center gap-1.5 rounded-lg border border-[rgb(var(--error))]/40 px-3 py-2 text-xs font-medium text-[rgb(var(--error))] transition-colors hover:bg-[rgb(var(--error))]/10 disabled:opacity-50"
                  data-testid="oauth-clear-custom-client-btn"
                >
                  <Trash2 className="h-3.5 w-3.5" />
                  Clear Custom Client
                </button>
              ))}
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
              type="submit"
              disabled={formDisabled || !trimmedClientId}
              className="rounded-lg border border-[rgb(var(--border))] bg-[rgb(var(--surface-elevated))] px-4 py-2 text-sm font-medium text-[rgb(var(--foreground))] transition-colors hover:bg-[rgb(var(--surface-hover))] disabled:opacity-50"
              data-testid="oauth-client-save-btn"
            >
              {saving ? 'Saving...' : 'Save'}
            </button>
            {canConnect && (
              <button
                type="button"
                onClick={() => void handleSave(true)}
                disabled={formDisabled || !trimmedClientId}
                className="rounded-lg bg-[rgb(var(--primary))] px-4 py-2 text-sm font-medium text-[rgb(var(--primary-foreground))] transition-colors hover:bg-[rgb(var(--primary-hover))] disabled:opacity-50"
                data-testid="oauth-client-save-connect-btn"
              >
                {saving ? 'Saving...' : 'Save & Connect'}
              </button>
            )}
          </div>
        </div>
      </form>
    </div>
  );
}
