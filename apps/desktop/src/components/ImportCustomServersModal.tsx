import { useEffect, useState } from 'react';
import { X, Download, AlertCircle, Check, Lock, Loader2, FolderInput } from 'lucide-react';
import { ServerIcon } from '@/components/ServerIcon';
import {
  importSpaceCustomServer,
  listSpaceCustomServers,
  type SpaceCustomServerCandidate,
} from '@/lib/api/privateLibrary';

interface ImportCustomServersModalProps {
  onClose: () => void;
  onImported: (message: string) => void;
}

function candidateKey(c: SpaceCustomServerCandidate): string {
  return `${c.space_id}:${c.definition.id}`;
}

export function ImportCustomServersModal({ onClose, onImported }: ImportCustomServersModalProps) {
  const [candidates, setCandidates] = useState<SpaceCustomServerCandidate[]>([]);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [linkSpaces, setLinkSpaces] = useState(true);
  const [isLoading, setIsLoading] = useState(true);
  const [isImporting, setIsImporting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    listSpaceCustomServers()
      .then((list) => {
        if (cancelled) return;
        setCandidates(list);
        const defaults = new Set(
          list.filter((c) => !c.already_in_library).map((c) => candidateKey(c))
        );
        setSelected(defaults);
      })
      .catch((e) => {
        if (!cancelled) setError(e instanceof Error ? e.message : String(e));
      })
      .finally(() => {
        if (!cancelled) setIsLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [onClose]);

  const toggleKey = (key: string) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  const toggleAll = () => {
    if (selected.size === candidates.length) {
      setSelected(new Set());
    } else {
      setSelected(new Set(candidates.map(candidateKey)));
    }
  };

  const handleImport = async () => {
    const chosen = candidates.filter((c) => selected.has(candidateKey(c)));
    if (chosen.length === 0) return;

    // Prevent silent overwrite when two selected Spaces share the same server ID.
    const seenIds = new Set<string>();
    const duplicateIds = new Set<string>();
    for (const item of chosen) {
      if (seenIds.has(item.definition.id)) {
        duplicateIds.add(item.definition.id);
      }
      seenIds.add(item.definition.id);
    }
    if (duplicateIds.size > 0) {
      setError(
        `Multiple Spaces are selected for server ID(s): ${Array.from(duplicateIds).join(', ')}. Select only one Space per server ID to avoid overwriting.`
      );
      return;
    }

    setIsImporting(true);
    setError(null);
    let importedCount = 0;
    let linkedCount = 0;

    try {
      for (const item of chosen) {
        const targetDefinition = linkSpaces
          ? { ...item.definition, source: { type: 'PrivateLibrary' } as const }
          : {
              ...item.definition,
              id: `${item.definition.id}-library`,
              source: { type: 'PrivateLibrary' } as const,
            };

        const res = await importSpaceCustomServer({
          spaceId: item.space_id,
          originalServerId: item.definition.id,
          definition: targetDefinition,
          linkSpace: linkSpaces,
          propagate: false,
        });
        importedCount += 1;
        if (res.linked_space_id) linkedCount += 1;
      }

      const summary =
        linkedCount > 0
          ? `Imported ${importedCount} server(s) to My Library and linked ${linkedCount} Space installation(s)`
          : `Imported ${importedCount} server(s) to My Library`;
      onImported(summary);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setIsImporting(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center p-4">
      <div className="absolute inset-0 bg-black/60 backdrop-blur-sm" onClick={onClose} />

      <div
        className="relative flex max-h-[85vh] w-full max-w-2xl flex-col overflow-hidden rounded-xl border border-[rgb(var(--border))] bg-[rgb(var(--surface))] shadow-2xl"
        data-testid="import-custom-servers-modal"
      >
        <div className="flex items-center justify-between border-b border-[rgb(var(--border))] px-6 py-4">
          <div>
            <div className="flex items-center gap-2">
              <FolderInput className="h-4 w-4 text-purple-500" />
              <h2 className="text-lg font-semibold">Import Custom Servers from Spaces</h2>
            </div>
            <p className="text-xs text-[rgb(var(--muted))]">
              Promote custom servers already configured in your Spaces into My Library
            </p>
          </div>
          <button
            type="button"
            onClick={onClose}
            className="rounded-lg p-1.5 text-[rgb(var(--muted))] hover:bg-[rgb(var(--surface-hover))]"
          >
            <X className="h-5 w-5" />
          </button>
        </div>

        <div className="flex-1 space-y-4 overflow-y-auto p-6">
          {error && (
            <div className="flex items-center gap-2 rounded-lg border border-[rgb(var(--error))]/30 bg-[rgb(var(--error))]/10 p-3 text-sm text-[rgb(var(--error))]">
              <AlertCircle className="h-4 w-4 shrink-0" />
              <span>{error}</span>
            </div>
          )}

          {isLoading ? (
            <div className="flex items-center justify-center py-12 text-sm text-[rgb(var(--muted))]">
              <Loader2 className="mr-2 h-5 w-5 animate-spin" />
              Scanning Space configs...
            </div>
          ) : candidates.length === 0 ? (
            <div className="rounded-lg border border-dashed border-[rgb(var(--border))] p-8 text-center text-sm text-[rgb(var(--muted))]">
              No custom servers found in any Space config files.
            </div>
          ) : (
            <>
              <label className="flex items-start gap-2.5 rounded-lg border border-purple-500/30 bg-purple-500/10 p-3 text-xs">
                <input
                  type="checkbox"
                  checked={linkSpaces}
                  onChange={(e) => setLinkSpaces(e.target.checked)}
                  className="mt-0.5 rounded"
                  data-testid="import-link-spaces-checkbox"
                />
                <span>
                  <strong className="text-[rgb(var(--foreground))]">
                    Link existing Space installations to My Library (recommended)
                  </strong>
                  <span className="mt-0.5 block text-[rgb(var(--muted))]">
                    {linkSpaces
                      ? 'Moves definitions out of per-Space JSON files while preserving each Space’s encrypted credentials, inputs, and overrides.'
                      : 'Creates separate "-library" copies in My Library and leaves your current Space JSON configs untouched.'}
                  </span>
                </span>
              </label>

              <div className="flex items-center justify-between text-xs text-[rgb(var(--muted))]">
                <button
                  type="button"
                  onClick={toggleAll}
                  className="font-medium text-[rgb(var(--primary))] hover:underline"
                >
                  {selected.size === candidates.length ? 'Clear selection' : 'Select all'}
                </button>
                <span>
                  {selected.size} of {candidates.length} selected
                </span>
              </div>

              <div className="space-y-2">
                {candidates.map((item) => {
                  const key = candidateKey(item);
                  const isChecked = selected.has(key);
                  const targetSummary =
                    item.definition.transport.type === 'http'
                      ? item.definition.transport.url
                      : `${item.definition.transport.command} ${item.definition.transport.args.join(' ')}`.trim();

                  return (
                    <label
                      key={key}
                      className={`flex cursor-pointer items-center gap-3 rounded-lg border p-3 transition-colors ${
                        isChecked
                          ? 'border-[rgb(var(--primary))]/60 bg-[rgb(var(--primary))]/5'
                          : 'border-[rgb(var(--border-subtle))] hover:bg-[rgb(var(--surface-hover))]'
                      }`}
                      data-testid={`import-candidate-${item.space_id}-${item.definition.id}`}
                    >
                      <input
                        type="checkbox"
                        checked={isChecked}
                        onChange={() => toggleKey(key)}
                        className="rounded"
                      />
                      <div className="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg bg-[rgb(var(--surface-dim))] text-lg">
                        <ServerIcon
                          icon={item.definition.icon}
                          className="h-7 w-7 rounded object-contain"
                        />
                      </div>
                      <div className="min-w-0 flex-1">
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="font-medium">{item.definition.name}</span>
                          <code className="rounded bg-[rgb(var(--surface-dim))] px-1.5 py-0.5 text-[11px] text-[rgb(var(--muted))]">
                            {item.definition.id}
                          </code>
                          <span className="rounded-full bg-amber-500/15 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                            {item.space_name}
                          </span>
                          {item.already_in_library && (
                            <span className="inline-flex items-center gap-1 rounded-full bg-purple-500/15 px-2 py-0.5 text-[11px] font-medium text-purple-600 dark:text-purple-400">
                              <Lock className="h-3 w-3" />
                              In My Library
                            </span>
                          )}
                        </div>
                        <p className="mt-0.5 truncate font-mono text-xs text-[rgb(var(--muted))]">
                          {targetSummary}
                        </p>
                      </div>
                      {isChecked && (
                        <Check className="h-4 w-4 shrink-0 text-[rgb(var(--primary))]" />
                      )}
                    </label>
                  );
                })}
              </div>
            </>
          )}
        </div>

        <div className="flex items-center justify-end gap-2 border-t border-[rgb(var(--border))] px-6 py-4">
          <button
            type="button"
            onClick={onClose}
            disabled={isImporting}
            className="rounded-lg border border-[rgb(var(--border))] px-4 py-2 text-sm hover:bg-[rgb(var(--surface-hover))]"
          >
            Cancel
          </button>
          <button
            type="button"
            onClick={handleImport}
            disabled={isImporting || selected.size === 0}
            className="inline-flex items-center gap-1.5 rounded-lg bg-[rgb(var(--primary))] px-4 py-2 text-sm font-medium text-[rgb(var(--primary-foreground))] hover:bg-[rgb(var(--primary-hover))] disabled:opacity-50"
            data-testid="confirm-import-custom-servers"
          >
            {isImporting ? (
              <>
                <Loader2 className="h-4 w-4 animate-spin" />
                Importing...
              </>
            ) : (
              <>
                <Download className="h-4 w-4" />
                Import Selected ({selected.size})
              </>
            )}
          </button>
        </div>
      </div>
    </div>
  );
}
