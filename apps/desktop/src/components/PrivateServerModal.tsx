import { useState, useEffect, useMemo } from 'react';
import {
  X,
  Plus,
  Trash2,
  Code,
  AlertCircle,
  Lock,
  Globe,
  Terminal,
  Upload,
  Sparkles,
  Copy,
  Check,
  ClipboardPaste,
} from 'lucide-react';
import { ServerIcon } from '@/components/ServerIcon';
import { copyPrivateShareJson } from '@/lib/privateShare';
import type {
  AuthConfig,
  InputDefinition,
  ServerDefinition,
  TransportConfig,
} from '@/types/registry';
import {
  deletePrivateServer,
  getPrivateServerUsage,
  savePrivateServer,
} from '@/lib/api/privateLibrary';

interface PrivateServerModalProps {
  initialServer?: ServerDefinition | null;
  onClose: () => void;
  onSaved: (message: string) => void;
}

type AuthType = 'none' | 'api_key' | 'optional_api_key' | 'basic' | 'oauth';

const INPUT_PLACEHOLDER_RE = /\$\{input:([A-Z_][A-Z0-9_]*)\}/g;

function normalizePrivateId(raw: string): string {
  return raw
    .trim()
    .toLowerCase()
    .replace(/_/g, '-')
    .replace(/[^a-z0-9./-]/g, '');
}

function collectPlaceholders(values: string[]): string[] {
  const found = new Set<string>();
  for (const val of values) {
    for (const match of val.matchAll(INPUT_PLACEHOLDER_RE)) {
      if (match[1]) found.add(match[1]);
    }
  }
  return Array.from(found).sort();
}

const MAX_LOGO_FILE_BYTES = 2 * 1024 * 1024;
const MAX_SVG_BYTES = 64 * 1024;
const LOGO_TARGET_PX = 128;

async function readLogoFileAsDataUrl(file: File): Promise<string> {
  if (file.size > MAX_LOGO_FILE_BYTES) {
    throw new Error('Logo image must be under 2 MB');
  }

  if (file.type === 'image/svg+xml' || file.name.toLowerCase().endsWith('.svg')) {
    if (file.size > MAX_SVG_BYTES) {
      throw new Error('SVG logo must be under 64 KB');
    }
    return new Promise<string>((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => {
        if (typeof reader.result === 'string') resolve(reader.result);
        else reject(new Error('Failed to read SVG file'));
      };
      reader.onerror = () => reject(new Error('Failed to read SVG file'));
      reader.readAsDataURL(file);
    });
  }

  const objectUrl = URL.createObjectURL(file);
  try {
    const img = await new Promise<HTMLImageElement>((resolve, reject) => {
      const el = new Image();
      el.onload = () => resolve(el);
      el.onerror = () => reject(new Error('Unsupported or invalid image file'));
      el.src = objectUrl;
    });

    const scale = Math.min(1, LOGO_TARGET_PX / Math.max(img.width || 1, img.height || 1));
    const width = Math.max(1, Math.round(img.width * scale));
    const height = Math.max(1, Math.round(img.height * scale));
    const canvas = document.createElement('canvas');
    canvas.width = width;
    canvas.height = height;
    const ctx = canvas.getContext('2d');
    if (!ctx) {
      throw new Error('Canvas 2D context unavailable');
    }
    ctx.drawImage(img, 0, 0, width, height);
    return canvas.toDataURL('image/png');
  } finally {
    URL.revokeObjectURL(objectUrl);
  }
}

function deriveFaviconUrl(rawUrl: string): string | null {
  try {
    const parsed = new URL(rawUrl.trim());
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
      return null;
    }
    return `https://www.google.com/s2/favicons?domain=${encodeURIComponent(parsed.hostname)}&sz=128`;
  } catch {
    return null;
  }
}

export function PrivateServerModal({ initialServer, onClose, onSaved }: PrivateServerModalProps) {
  const isEditing = !!initialServer;

  const [name, setName] = useState(initialServer?.name ?? '');
  const [serverId, setServerId] = useState(initialServer?.id ?? '');
  const [idTouched, setIdTouched] = useState(isEditing);
  const [description, setDescription] = useState(initialServer?.description ?? '');
  const [icon, setIcon] = useState(initialServer?.icon ?? '');
  const [alias, setAlias] = useState(initialServer?.alias ?? '');

  const initialTransport = initialServer?.transport;
  const [transportType, setTransportType] = useState<'stdio' | 'http'>(
    initialTransport?.type ?? 'stdio'
  );
  const [command, setCommand] = useState(
    initialTransport?.type === 'stdio' ? initialTransport.command : ''
  );
  const [argsText, setArgsText] = useState(
    initialTransport?.type === 'stdio' ? initialTransport.args.join('\n') : ''
  );
  const [envPairs, setEnvPairs] = useState<[string, string][]>(
    initialTransport?.type === 'stdio' ? Object.entries(initialTransport.env) : []
  );
  const [url, setUrl] = useState(initialTransport?.type === 'http' ? initialTransport.url : '');
  const [headerPairs, setHeaderPairs] = useState<[string, string][]>(
    initialTransport?.type === 'http' ? Object.entries(initialTransport.headers) : []
  );

  const [authType, setAuthType] = useState<AuthType>(initialServer?.auth?.type ?? 'none');
  const [authInstructions, setAuthInstructions] = useState(
    initialServer?.auth && 'instructions' in initialServer.auth
      ? (initialServer.auth.instructions ?? '')
      : ''
  );
  const [inputs, setInputs] = useState<InputDefinition[]>(initialTransport?.metadata?.inputs ?? []);

  const [propagate, setPropagate] = useState(true);
  const [usageCount, setUsageCount] = useState<number>(0);

  const [showJsonImport, setShowJsonImport] = useState(false);
  const [jsonSnippet, setJsonSnippet] = useState('');
  const [isSaving, setIsSaving] = useState(false);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [copiedShare, setCopiedShare] = useState(false);
  const [shareWarning, setShareWarning] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!initialServer) return;
    getPrivateServerUsage(initialServer.id)
      .then((u) => setUsageCount(u.count))
      .catch(() => setUsageCount(0));
  }, [initialServer]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [onClose]);

  const detectedPlaceholders = useMemo(() => {
    const strings =
      transportType === 'stdio'
        ? [command, ...argsText.split('\n'), ...envPairs.map(([, v]) => v)]
        : [url, ...headerPairs.map(([, v]) => v)];
    return collectPlaceholders(strings);
  }, [transportType, command, argsText, envPairs, url, headerPairs]);

  const handleNameChange = (value: string) => {
    setName(value);
    if (!isEditing && !idTouched) {
      setServerId(normalizePrivateId(value.replace(/\s+/g, '-')));
    }
  };

  const handleApplyJsonSnippet = () => {
    setError(null);
    try {
      const parsed = JSON.parse(jsonSnippet) as Record<string, unknown>;
      let entry = parsed;
      let inferredId = '';

      if (parsed.mcpServers && typeof parsed.mcpServers === 'object') {
        const keys = Object.keys(parsed.mcpServers as Record<string, unknown>);
        if (keys.length === 0) {
          throw new Error('mcpServers object is empty');
        }
        inferredId = keys[0];
        entry = (parsed.mcpServers as Record<string, Record<string, unknown>>)[inferredId];
      } else if (typeof parsed.id === 'string') {
        inferredId = parsed.id;
      }

      if (!isEditing && inferredId) {
        setServerId(normalizePrivateId(inferredId));
        setIdTouched(true);
      }
      if (typeof entry.name === 'string') setName(entry.name);
      else if (!name && inferredId) setName(inferredId);
      if (typeof entry.description === 'string') setDescription(entry.description);
      if (typeof entry.icon === 'string') setIcon(entry.icon);
      if (typeof entry.alias === 'string') setAlias(entry.alias);

      const transport =
        entry.transport && typeof entry.transport === 'object'
          ? (entry.transport as Record<string, unknown>)
          : entry;

      if (typeof transport.url === 'string') {
        setTransportType('http');
        setUrl(transport.url);
        if (transport.headers && typeof transport.headers === 'object') {
          setHeaderPairs(
            Object.entries(transport.headers as Record<string, string>).map(([k, v]) => [
              k,
              String(v),
            ])
          );
        }
      } else if (typeof transport.command === 'string') {
        setTransportType('stdio');
        setCommand(transport.command);
        if (Array.isArray(transport.args)) {
          setArgsText(transport.args.map(String).join('\n'));
        }
        if (transport.env && typeof transport.env === 'object') {
          setEnvPairs(
            Object.entries(transport.env as Record<string, string>).map(([k, v]) => [k, String(v)])
          );
        }
      }

      const metaInputs =
        (transport.metadata as { inputs?: InputDefinition[] } | undefined)?.inputs ??
        (entry.metadata as { inputs?: InputDefinition[] } | undefined)?.inputs;
      if (Array.isArray(metaInputs)) {
        setInputs(metaInputs);
      }

      if (entry.auth && typeof entry.auth === 'object' && 'type' in entry.auth) {
        const a = entry.auth as AuthConfig;
        setAuthType(a.type);
        if ('instructions' in a && a.instructions) {
          setAuthInstructions(a.instructions);
        }
      }

      setShowJsonImport(false);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const buildAuthConfig = (): AuthConfig => {
    const instr = authInstructions.trim() || null;
    switch (authType) {
      case 'api_key':
        return { type: 'api_key', instructions: instr };
      case 'optional_api_key':
        return { type: 'optional_api_key', instructions: instr };
      case 'basic':
        return { type: 'basic', instructions: instr };
      case 'oauth':
        return { type: 'oauth' };
      case 'none':
      default:
        return { type: 'none' };
    }
  };

  const buildDraftDefinition = (): ServerDefinition | null => {
    const cleanId = normalizePrivateId(serverId);
    if (!cleanId) {
      setError('Server ID is required (lowercase letters, digits, hyphens, dots, or /)');
      return null;
    }
    if (!name.trim()) {
      setError('Display name is required');
      return null;
    }

    let transport: TransportConfig;
    const cleanInputs = inputs.filter((i) => i.id.trim().length > 0);
    if (transportType === 'stdio') {
      if (!command.trim()) {
        setError('Command is required for stdio transport');
        return null;
      }
      const args = argsText
        .split('\n')
        .map((a) => a.trim())
        .filter((a) => a.length > 0);
      const env = Object.fromEntries(
        envPairs.filter(([k]) => k.trim().length > 0).map(([k, v]) => [k.trim(), v])
      );
      transport = {
        type: 'stdio',
        command: command.trim(),
        args,
        env,
        metadata: { inputs: cleanInputs },
      };
    } else {
      if (!url.trim()) {
        setError('URL is required for HTTP transport');
        return null;
      }
      const headers = Object.fromEntries(
        headerPairs.filter(([k]) => k.trim().length > 0).map(([k, v]) => [k.trim(), v])
      );
      transport = {
        type: 'http',
        url: url.trim(),
        headers,
        metadata: { inputs: cleanInputs },
      };
    }

    return {
      id: cleanId,
      name: name.trim(),
      description: description.trim() || null,
      alias: alias.trim() || null,
      icon: icon.trim() || null,
      auth: buildAuthConfig(),
      transport,
      categories: initialServer?.categories ?? ['private'],
      publisher: initialServer?.publisher ?? null,
      source: { type: 'PrivateLibrary' },
      hosting_type: transportType === 'stdio' ? 'local' : 'remote',
    };
  };

  const handleCopyShareJson = async () => {
    setError(null);
    setShareWarning(null);
    const definition = buildDraftDefinition();
    if (!definition) return;

    try {
      const { warnings } = await copyPrivateShareJson(definition);
      setCopiedShare(true);
      if (warnings.length > 0) {
        setShareWarning(
          `Literal secret-like values found in (${warnings.join(', ')}). Consider replacing them with \${input:VAR_NAME} before sharing with teammates.`
        );
      }
      setTimeout(() => setCopiedShare(false), 2500);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const handlePasteFromClipboard = async () => {
    setError(null);
    try {
      if (!navigator.clipboard?.readText) {
        setError('Clipboard read is unavailable — paste directly into the text box.');
        return;
      }
      const text = await navigator.clipboard.readText();
      setJsonSnippet(text);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const handleSave = async () => {
    setError(null);
    const definition = buildDraftDefinition();
    if (!definition) return;

    try {
      setIsSaving(true);
      const result = await savePrivateServer(definition, isEditing ? propagate : false);
      const msg =
        result.propagated_spaces.length > 0
          ? `Saved "${result.definition.name}" and updated ${result.propagated_spaces.length} space(s)`
          : `Saved "${result.definition.name}" to your Private Library`;
      onSaved(msg);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setIsSaving(false);
    }
  };

  const handleDelete = async () => {
    if (!initialServer) return;
    if (!confirmDelete) {
      setConfirmDelete(true);
      return;
    }
    try {
      setIsSaving(true);
      await deletePrivateServer(initialServer.id);
      onSaved(`Removed "${initialServer.name}" from Private Library`);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setIsSaving(false);
    }
  };

  const addInput = (presetId = '') => {
    setInputs([
      ...inputs,
      {
        id: presetId,
        label: presetId || '',
        type: 'text',
        required: true,
        secret: true,
        placeholder: '',
      },
    ]);
  };

  const undeclaredPlaceholders = detectedPlaceholders.filter(
    (id) => !inputs.some((i) => i.id.trim() === id)
  );

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center p-4">
      <div className="absolute inset-0 bg-black/60 backdrop-blur-sm" onClick={onClose} />

      <div
        className="relative flex max-h-[90vh] w-full max-w-2xl flex-col overflow-hidden rounded-xl border border-[rgb(var(--border))] bg-[rgb(var(--surface))] shadow-2xl"
        data-testid="private-server-modal"
      >
        {/* Header */}
        <div className="flex items-center justify-between border-b border-[rgb(var(--border))] px-6 py-4">
          <div>
            <div className="flex items-center gap-2">
              <Lock className="h-4 w-4 text-purple-500" />
              <h2 className="text-lg font-semibold">
                {isEditing ? `Edit "${initialServer.name}"` : 'New Private Server'}
              </h2>
            </div>
            <p className="text-xs text-[rgb(var(--muted))]">
              Reusable across any Space — stored locally and never published publicly
            </p>
          </div>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={handleCopyShareJson}
              className="flex items-center gap-1.5 rounded-lg border border-[rgb(var(--border))] px-3 py-1.5 text-xs font-medium hover:bg-[rgb(var(--surface-hover))]"
              title="Copy clean JSON to share with teammates"
              data-testid="copy-private-share-btn"
            >
              {copiedShare ? (
                <>
                  <Check className="h-3.5 w-3.5 text-green-500" />
                  Copied!
                </>
              ) : (
                <>
                  <Copy className="h-3.5 w-3.5" />
                  Copy JSON
                </>
              )}
            </button>
            <button
              type="button"
              onClick={() => setShowJsonImport(!showJsonImport)}
              className="flex items-center gap-1.5 rounded-lg border border-[rgb(var(--border))] px-3 py-1.5 text-xs font-medium hover:bg-[rgb(var(--surface-hover))]"
            >
              <Code className="h-3.5 w-3.5" />
              {showJsonImport ? 'Back to Form' : 'Paste JSON'}
            </button>
            <button
              type="button"
              onClick={onClose}
              className="rounded-lg p-1.5 text-[rgb(var(--muted))] hover:bg-[rgb(var(--surface-hover))]"
            >
              <X className="h-5 w-5" />
            </button>
          </div>
        </div>

        {/* Body */}
        <div className="flex-1 space-y-5 overflow-y-auto p-6">
          {error && (
            <div className="flex items-center gap-2 rounded-lg border border-[rgb(var(--error))]/30 bg-[rgb(var(--error))]/10 p-3 text-sm text-[rgb(var(--error))]">
              <AlertCircle className="h-4 w-4 shrink-0" />
              <span>{error}</span>
            </div>
          )}

          {shareWarning && (
            <div className="flex items-center gap-2 rounded-lg border border-amber-500/30 bg-amber-500/10 p-3 text-xs text-amber-700 dark:text-amber-300">
              <AlertCircle className="h-4 w-4 shrink-0" />
              <span>{shareWarning}</span>
            </div>
          )}

          {showJsonImport ? (
            <div className="space-y-3">
              <p className="text-sm text-[rgb(var(--muted))]">
                Paste an MCP config snippet (<code>{`{"mcpServers": {...}}`}</code>,{' '}
                <code>{`{"command": ...}`}</code>, <code>{`{"url": ...}`}</code>, or a shared{' '}
                <code>Private Library</code> JSON) to prefill the form:
              </p>
              <textarea
                value={jsonSnippet}
                onChange={(e) => setJsonSnippet(e.target.value)}
                rows={12}
                placeholder='{"mcpServers":{"brevo":{"command":"npx","args":["-y","@acme/brevo-mcp"],"env":{"BREVO_API_KEY":"${input:BREVO_API_KEY}"}}}}'
                className="input w-full font-mono text-xs"
              />
              <div className="flex justify-end gap-2">
                <button
                  type="button"
                  onClick={handlePasteFromClipboard}
                  className="inline-flex items-center gap-1.5 rounded-lg border border-[rgb(var(--border))] px-3 py-2 text-xs font-medium hover:bg-[rgb(var(--surface-hover))]"
                >
                  <ClipboardPaste className="h-3.5 w-3.5" />
                  Paste from Clipboard
                </button>
                <button
                  type="button"
                  onClick={handleApplyJsonSnippet}
                  className="rounded-lg bg-[rgb(var(--primary))] px-4 py-2 text-sm text-[rgb(var(--primary-foreground))] hover:bg-[rgb(var(--primary-hover))]"
                >
                  Apply JSON to Form
                </button>
              </div>
            </div>
          ) : (
            <>
              {/* Identity */}
              <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                <div>
                  <label className="mb-1 block text-xs font-medium text-[rgb(var(--muted))]">
                    Display Name *
                  </label>
                  <input
                    type="text"
                    value={name}
                    onChange={(e) => handleNameChange(e.target.value)}
                    placeholder="Brevo MCP"
                    className="input w-full"
                    data-testid="private-server-name"
                  />
                </div>
                <div>
                  <label className="mb-1 block text-xs font-medium text-[rgb(var(--muted))]">
                    Server ID *
                  </label>
                  <input
                    type="text"
                    value={serverId}
                    disabled={isEditing}
                    onChange={(e) => {
                      setIdTouched(true);
                      setServerId(normalizePrivateId(e.target.value));
                    }}
                    placeholder="brevo-mcp"
                    className="input w-full font-mono text-sm disabled:opacity-60"
                    data-testid="private-server-id"
                  />
                </div>
                <div className="sm:col-span-2">
                  <label className="mb-1 block text-xs font-medium text-[rgb(var(--muted))]">
                    Description
                  </label>
                  <input
                    type="text"
                    value={description}
                    onChange={(e) => setDescription(e.target.value)}
                    placeholder="Internal Brevo email and contacts integration"
                    className="input w-full"
                  />
                </div>
                <div>
                  <label className="mb-1 block text-xs font-medium text-[rgb(var(--muted))]">
                    Tool Prefix Alias
                  </label>
                  <input
                    type="text"
                    value={alias}
                    onChange={(e) => setAlias(e.target.value)}
                    placeholder="brevo"
                    className="input w-full font-mono text-sm"
                  />
                </div>
                <div className="sm:col-span-2">
                  <label className="mb-1 block text-xs font-medium text-[rgb(var(--muted))]">
                    Logo / Icon (upload image, URL, or symbol)
                  </label>
                  <div className="flex flex-wrap items-center gap-2.5">
                    <div
                      className="flex h-11 w-11 shrink-0 items-center justify-center rounded-lg border border-[rgb(var(--border))] bg-[rgb(var(--surface-dim))] text-xl"
                      data-testid="private-server-logo-preview"
                    >
                      <ServerIcon
                        icon={icon.trim() || null}
                        className="h-8 w-8 rounded object-contain"
                      />
                    </div>
                    <input
                      type="text"
                      value={icon}
                      onChange={(e) => setIcon(e.target.value)}
                      placeholder="https://example.com/logo.png or upload"
                      className="input min-w-0 flex-1 text-sm"
                      data-testid="private-server-icon"
                    />
                    <label className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[rgb(var(--border))] px-3 py-2 text-xs font-medium hover:bg-[rgb(var(--surface-hover))]">
                      <Upload className="h-3.5 w-3.5" />
                      Upload
                      <input
                        type="file"
                        accept="image/png,image/jpeg,image/webp,image/svg+xml,image/x-icon,.ico"
                        className="hidden"
                        data-testid="private-server-logo-file"
                        onChange={async (e) => {
                          const file = e.target.files?.[0];
                          e.target.value = '';
                          if (!file) return;
                          setError(null);
                          try {
                            const dataUrl = await readLogoFileAsDataUrl(file);
                            setIcon(dataUrl);
                          } catch (err) {
                            setError(err instanceof Error ? err.message : String(err));
                          }
                        }}
                      />
                    </label>
                    {transportType === 'http' && deriveFaviconUrl(url) && (
                      <button
                        type="button"
                        onClick={() => {
                          const fav = deriveFaviconUrl(url);
                          if (fav) setIcon(fav);
                        }}
                        className="inline-flex items-center gap-1.5 rounded-lg border border-[rgb(var(--border))] px-3 py-2 text-xs font-medium hover:bg-[rgb(var(--surface-hover))]"
                        title="Use domain favicon from the server URL"
                      >
                        <Sparkles className="h-3.5 w-3.5" />
                        Favicon
                      </button>
                    )}
                    {icon.trim() && (
                      <button
                        type="button"
                        onClick={() => setIcon('')}
                        className="rounded-lg border border-[rgb(var(--border))] p-2 text-[rgb(var(--muted))] hover:bg-[rgb(var(--surface-hover))] hover:text-[rgb(var(--foreground))]"
                        title="Clear logo"
                        aria-label="Clear logo"
                      >
                        <X className="h-3.5 w-3.5" />
                      </button>
                    )}
                  </div>
                </div>
              </div>

              {/* Transport */}
              <div className="space-y-3 rounded-lg border border-[rgb(var(--border-subtle))] p-4">
                <div className="flex items-center justify-between">
                  <span className="text-sm font-semibold">Transport</span>
                  <div className="flex rounded-lg border border-[rgb(var(--border))] p-0.5 text-xs">
                    <button
                      type="button"
                      onClick={() => setTransportType('stdio')}
                      className={`flex items-center gap-1 rounded-md px-3 py-1 transition-colors ${
                        transportType === 'stdio'
                          ? 'bg-[rgb(var(--primary))] text-[rgb(var(--primary-foreground))]'
                          : 'text-[rgb(var(--muted))] hover:text-[rgb(var(--foreground))]'
                      }`}
                    >
                      <Terminal className="h-3.5 w-3.5" />
                      Stdio (Local)
                    </button>
                    <button
                      type="button"
                      onClick={() => setTransportType('http')}
                      className={`flex items-center gap-1 rounded-md px-3 py-1 transition-colors ${
                        transportType === 'http'
                          ? 'bg-[rgb(var(--primary))] text-[rgb(var(--primary-foreground))]'
                          : 'text-[rgb(var(--muted))] hover:text-[rgb(var(--foreground))]'
                      }`}
                    >
                      <Globe className="h-3.5 w-3.5" />
                      HTTP (Remote)
                    </button>
                  </div>
                </div>

                {transportType === 'stdio' ? (
                  <div className="space-y-3">
                    <div>
                      <label className="mb-1 block text-xs font-medium text-[rgb(var(--muted))]">
                        Command *
                      </label>
                      <input
                        type="text"
                        value={command}
                        onChange={(e) => setCommand(e.target.value)}
                        placeholder="npx"
                        className="input w-full font-mono text-sm"
                        data-testid="private-server-command"
                      />
                    </div>
                    <div>
                      <label className="mb-1 block text-xs font-medium text-[rgb(var(--muted))]">
                        Arguments (one per line)
                      </label>
                      <textarea
                        value={argsText}
                        onChange={(e) => setArgsText(e.target.value)}
                        rows={3}
                        placeholder={'-y\n@acme/brevo-mcp'}
                        className="input w-full font-mono text-sm"
                      />
                    </div>
                    <div>
                      <div className="mb-1 flex items-center justify-between">
                        <label className="text-xs font-medium text-[rgb(var(--muted))]">
                          Environment Variables (use {'${input:NAME}'} for per-Space credentials)
                        </label>
                        <button
                          type="button"
                          onClick={() => setEnvPairs([...envPairs, ['', '']])}
                          className="text-xs text-[rgb(var(--primary))] hover:underline"
                        >
                          + Add env
                        </button>
                      </div>
                      <div className="space-y-2">
                        {envPairs.map(([k, v], idx) => (
                          <div key={idx} className="flex gap-2">
                            <input
                              type="text"
                              value={k}
                              onChange={(e) => {
                                const next = [...envPairs];
                                next[idx] = [e.target.value, v];
                                setEnvPairs(next);
                              }}
                              placeholder="API_KEY"
                              className="input flex-1 font-mono text-xs"
                            />
                            <input
                              type="text"
                              value={v}
                              onChange={(e) => {
                                const next = [...envPairs];
                                next[idx] = [k, e.target.value];
                                setEnvPairs(next);
                              }}
                              placeholder="${input:API_KEY}"
                              className="input flex-1 font-mono text-xs"
                            />
                            <button
                              type="button"
                              onClick={() => setEnvPairs(envPairs.filter((_, i) => i !== idx))}
                              className="px-2 text-xs text-[rgb(var(--muted))] hover:text-[rgb(var(--error))]"
                            >
                              ✕
                            </button>
                          </div>
                        ))}
                      </div>
                    </div>
                  </div>
                ) : (
                  <div className="space-y-3">
                    <div>
                      <label className="mb-1 block text-xs font-medium text-[rgb(var(--muted))]">
                        HTTP Endpoint URL *
                      </label>
                      <input
                        type="url"
                        value={url}
                        onChange={(e) => setUrl(e.target.value)}
                        placeholder="https://mcp.internal.example.com/mcp"
                        className="input w-full font-mono text-sm"
                        data-testid="private-server-url"
                      />
                    </div>
                    <div>
                      <div className="mb-1 flex items-center justify-between">
                        <label className="text-xs font-medium text-[rgb(var(--muted))]">
                          HTTP Headers (use {'${input:NAME}'} for per-Space tokens)
                        </label>
                        <button
                          type="button"
                          onClick={() => setHeaderPairs([...headerPairs, ['', '']])}
                          className="text-xs text-[rgb(var(--primary))] hover:underline"
                        >
                          + Add header
                        </button>
                      </div>
                      <div className="space-y-2">
                        {headerPairs.map(([k, v], idx) => (
                          <div key={idx} className="flex gap-2">
                            <input
                              type="text"
                              value={k}
                              onChange={(e) => {
                                const next = [...headerPairs];
                                next[idx] = [e.target.value, v];
                                setHeaderPairs(next);
                              }}
                              placeholder="Authorization"
                              className="input flex-1 font-mono text-xs"
                            />
                            <input
                              type="text"
                              value={v}
                              onChange={(e) => {
                                const next = [...headerPairs];
                                next[idx] = [k, e.target.value];
                                setHeaderPairs(next);
                              }}
                              placeholder="Bearer ${input:API_TOKEN}"
                              className="input flex-1 font-mono text-xs"
                            />
                            <button
                              type="button"
                              onClick={() =>
                                setHeaderPairs(headerPairs.filter((_, i) => i !== idx))
                              }
                              className="px-2 text-xs text-[rgb(var(--muted))] hover:text-[rgb(var(--error))]"
                            >
                              ✕
                            </button>
                          </div>
                        ))}
                      </div>
                    </div>
                  </div>
                )}
              </div>

              {/* Auth */}
              <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                <div>
                  <label className="mb-1 block text-xs font-medium text-[rgb(var(--muted))]">
                    Authentication
                  </label>
                  <select
                    value={authType}
                    onChange={(e) => setAuthType(e.target.value as AuthType)}
                    className="input w-full"
                  >
                    <option value="none">No Authentication</option>
                    <option value="api_key">API Key Required</option>
                    <option value="optional_api_key">API Key (Optional)</option>
                    <option value="basic">Username & Password</option>
                    <option value="oauth">OAuth 2.1</option>
                  </select>
                </div>
                {authType !== 'none' && authType !== 'oauth' && (
                  <div>
                    <label className="mb-1 block text-xs font-medium text-[rgb(var(--muted))]">
                      Auth Instructions (optional)
                    </label>
                    <input
                      type="text"
                      value={authInstructions}
                      onChange={(e) => setAuthInstructions(e.target.value)}
                      placeholder="Paste your Brevo API key"
                      className="input w-full"
                    />
                  </div>
                )}
              </div>

              {/* Inputs */}
              <div className="space-y-3 rounded-lg border border-[rgb(var(--border-subtle))] p-4">
                <div className="flex items-center justify-between">
                  <div>
                    <span className="text-sm font-semibold">Per-Space Inputs</span>
                    <p className="text-xs text-[rgb(var(--muted))]">
                      Each Space fills these independently (stored encrypted per Space)
                    </p>
                  </div>
                  <button
                    type="button"
                    onClick={() => addInput()}
                    className="flex items-center gap-1 text-xs text-[rgb(var(--primary))] hover:underline"
                  >
                    <Plus className="h-3.5 w-3.5" />
                    Add Input
                  </button>
                </div>

                {undeclaredPlaceholders.length > 0 && (
                  <div className="flex flex-wrap items-center gap-2 rounded-md bg-purple-500/10 px-3 py-2 text-xs">
                    <span className="text-[rgb(var(--muted))]">
                      Detected {'${input:...}'} placeholders (auto-added on save):
                    </span>
                    {undeclaredPlaceholders.map((id) => (
                      <button
                        key={id}
                        type="button"
                        onClick={() => addInput(id)}
                        className="rounded bg-purple-500/20 px-2 py-0.5 font-mono text-purple-600 hover:bg-purple-500/30 dark:text-purple-300"
                        title="Click to customize label/secret/required"
                      >
                        + {id}
                      </button>
                    ))}
                  </div>
                )}

                {inputs.map((inp, idx) => (
                  <div
                    key={idx}
                    className="grid grid-cols-12 items-center gap-2 rounded-lg bg-[rgb(var(--surface-hover))] p-2.5"
                  >
                    <input
                      type="text"
                      value={inp.id}
                      onChange={(e) => {
                        const next = [...inputs];
                        next[idx] = { ...inp, id: e.target.value.toUpperCase() };
                        setInputs(next);
                      }}
                      placeholder="INPUT_ID"
                      className="input col-span-4 font-mono text-xs"
                    />
                    <input
                      type="text"
                      value={inp.label}
                      onChange={(e) => {
                        const next = [...inputs];
                        next[idx] = { ...inp, label: e.target.value };
                        setInputs(next);
                      }}
                      placeholder="Label"
                      className="input col-span-4 text-xs"
                    />
                    <label className="col-span-2 flex items-center gap-1 text-xs">
                      <input
                        type="checkbox"
                        checked={inp.secret ?? true}
                        onChange={(e) => {
                          const next = [...inputs];
                          next[idx] = { ...inp, secret: e.target.checked };
                          setInputs(next);
                        }}
                      />
                      Secret
                    </label>
                    <label className="col-span-1 flex items-center gap-1 text-xs">
                      <input
                        type="checkbox"
                        checked={inp.required ?? true}
                        onChange={(e) => {
                          const next = [...inputs];
                          next[idx] = { ...inp, required: e.target.checked };
                          setInputs(next);
                        }}
                      />
                      Req
                    </label>
                    <button
                      type="button"
                      onClick={() => setInputs(inputs.filter((_, i) => i !== idx))}
                      className="col-span-1 text-right text-xs text-[rgb(var(--muted))] hover:text-[rgb(var(--error))]"
                    >
                      ✕
                    </button>
                  </div>
                ))}
              </div>

              {/* Propagation banner when editing */}
              {isEditing && usageCount > 0 && (
                <label className="flex items-start gap-2.5 rounded-lg border border-purple-500/30 bg-purple-500/10 p-3 text-xs">
                  <input
                    type="checkbox"
                    checked={propagate}
                    onChange={(e) => setPropagate(e.target.checked)}
                    className="mt-0.5"
                  />
                  <span>
                    <strong className="block text-[rgb(var(--foreground))]">
                      Installed in {usageCount} space{usageCount === 1 ? '' : 's'}
                    </strong>
                    Apply definition updates to all {usageCount} installed space
                    {usageCount === 1 ? '' : 's'} (preserves each space&apos;s credentials and
                    overrides, and reconnects active servers).
                  </span>
                </label>
              )}
            </>
          )}
        </div>

        {/* Footer */}
        <div className="flex items-center justify-between border-t border-[rgb(var(--border))] px-6 py-4">
          <div>
            {isEditing && (
              <button
                type="button"
                onClick={handleDelete}
                disabled={isSaving}
                className="flex items-center gap-1.5 rounded-lg border border-[rgb(var(--error))]/30 px-3 py-2 text-xs text-[rgb(var(--error))] hover:bg-[rgb(var(--error))]/10 disabled:opacity-50"
                data-testid="private-server-delete-btn"
              >
                <Trash2 className="h-3.5 w-3.5" />
                {confirmDelete ? 'Confirm Delete from Library?' : 'Delete from Library'}
              </button>
            )}
          </div>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={onClose}
              className="rounded-lg border border-[rgb(var(--border))] px-4 py-2 text-sm hover:bg-[rgb(var(--surface-hover))]"
            >
              Cancel
            </button>
            <button
              type="button"
              onClick={handleSave}
              disabled={isSaving}
              className="rounded-lg bg-[rgb(var(--primary))] px-4 py-2 text-sm text-[rgb(var(--primary-foreground))] hover:bg-[rgb(var(--primary-hover))] disabled:opacity-50"
              data-testid="private-server-save-btn"
            >
              {isSaving ? 'Saving...' : isEditing ? 'Save Changes' : 'Save to Library'}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
