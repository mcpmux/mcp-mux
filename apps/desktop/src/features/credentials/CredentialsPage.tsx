import { useState, useEffect, useCallback, useMemo, useRef } from 'react';
import {
  KeyRound,
  Plus,
  Trash2,
  Edit2,
  Eye,
  EyeOff,
  Copy,
  Check,
  Search,
  Lock,
  Unlock,
  Layers,
  ShieldCheck,
  Loader2,
  RefreshCw,
} from 'lucide-react';
import {
  Card,
  CardHeader,
  CardTitle,
  CardDescription,
  CardContent,
  Button,
  useToast,
  ToastContainer,
  useConfirm,
} from '@mcpmux/ui';
import {
  listCredentialProfiles,
  getCredentialProfile,
  updateCredentialProfile,
  deleteCredentialProfile,
  redactedKeys,
  REDACTED_SECRET,
  type CredentialProfileSummary,
  type CredentialProfile,
} from '@/lib/api/credentials';
import { CreateProfileModal } from './CreateProfileModal';
import { EditProfileModal } from './EditProfileModal';

export function CredentialsPage() {
  const { toasts, success, error: showError, info, dismiss } = useToast();
  const { confirm, ConfirmDialogElement } = useConfirm();

  const [profiles, setProfiles] = useState<CredentialProfileSummary[]>([]);
  const [loading, setLoading] = useState(true);
  const [searchQuery, setSearchQuery] = useState('');

  // Selected profile summary ID — plaintext values are NEVER fetched until the user
  // explicitly unlocks the profile to view or edit secrets.
  const [selectedProfileId, setSelectedProfileId] = useState<string | null>(null);
  const [unlockedProfile, setUnlockedProfile] = useState<CredentialProfile | null>(null);
  const [loadingSecrets, setLoadingSecrets] = useState(false);

  // Active profile edited keys & values (only populated when unlocked)
  const [activeKeyValues, setActiveKeyValues] = useState<
    Array<{ key: string; value: string; show?: boolean }>
  >([]);
  const [newKeyName, setNewKeyName] = useState('');
  const [newKeyValue, setNewKeyValue] = useState('');
  const [newKeyShow, setNewKeyShow] = useState(false);
  const [isSavingKeys, setIsSavingKeys] = useState(false);
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  // Modals
  const [isCreateOpen, setIsCreateOpen] = useState(false);
  const [editingProfileTarget, setEditingProfileTarget] = useState<CredentialProfileSummary | null>(
    null
  );

  useEffect(() => {
    return () => {
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    };
  }, []);

  const selectedSummary = useMemo(
    () => profiles.find((p) => p.id === selectedProfileId) ?? null,
    [profiles, selectedProfileId]
  );

  const lockSecrets = useCallback(() => {
    setUnlockedProfile(null);
    setActiveKeyValues([]);
    setNewKeyName('');
    setNewKeyValue('');
    setNewKeyShow(false);
    setCopiedKey(null);
  }, []);

  const fetchProfiles = useCallback(
    async (selectIdAfter?: string) => {
      try {
        setLoading(true);
        const list = await listCredentialProfiles();
        setProfiles(list);

        if (selectIdAfter) {
          setSelectedProfileId(selectIdAfter);
        } else {
          setSelectedProfileId((prev) => {
            if (list.length === 0) return null;
            if (prev && list.some((p) => p.id === prev)) return prev;
            return list[0].id;
          });
        }
      } catch (err) {
        showError('Failed to load profiles', String(err));
      } finally {
        setLoading(false);
      }
    },
    [showError]
  );

  useEffect(() => {
    fetchProfiles();
  }, [fetchProfiles]);

  // Clear any decrypted values from React memory whenever the selected profile changes
  // or disappears from the list.
  useEffect(() => {
    if (!selectedProfileId || (unlockedProfile && unlockedProfile.id !== selectedProfileId)) {
      lockSecrets();
    }
  }, [selectedProfileId, unlockedProfile, lockSecrets]);

  // Filter profiles based on search query
  const filteredProfiles = useMemo(() => {
    if (!searchQuery.trim()) return profiles;
    const q = searchQuery.toLowerCase();
    return profiles.filter(
      (p) =>
        p.name.toLowerCase().includes(q) ||
        p.server_id.toLowerCase().includes(q) ||
        (p.server_name && p.server_name.toLowerCase().includes(q)) ||
        p.input_keys.some((k) => k.toLowerCase().includes(q)) ||
        (p.usages ?? []).some((u) => u.space_name.toLowerCase().includes(q))
    );
  }, [profiles, searchQuery]);

  // Determine if the unlocked profile has unsaved changes (including an unadded draft key)
  const hasUnsavedChanges = useMemo(() => {
    if (!unlockedProfile) return false;
    if (newKeyName.trim().length > 0 || newKeyValue.length > 0) return true;
    const originalKeys = Object.keys(unlockedProfile.values);
    if (originalKeys.length !== activeKeyValues.length) return true;
    for (const item of activeKeyValues) {
      if (unlockedProfile.values[item.key] !== item.value) return true;
    }
    return false;
  }, [unlockedProfile, activeKeyValues, newKeyName, newKeyValue]);

  const handleSelectProfile = async (nextId: string) => {
    if (nextId === selectedProfileId) return;
    if (hasUnsavedChanges) {
      const discard = await confirm({
        title: 'Discard unsaved secret changes?',
        message:
          'You have unsaved edits in the currently unlocked profile. Switching profiles will discard them.',
        confirmLabel: 'Discard Changes',
        variant: 'danger',
      });
      if (!discard) return;
    }
    lockSecrets();
    setSelectedProfileId(nextId);
  };

  const handleUnlockSecrets = async () => {
    if (!selectedSummary) return;
    try {
      setLoadingSecrets(true);
      const full = await getCredentialProfile(selectedSummary.id);
      setUnlockedProfile(full);
      const kvs = Object.entries(full.values)
        .sort(([a], [b]) => a.localeCompare(b))
        .map(([k, v]) => ({
          key: k,
          value: v,
          show: false,
        }));
      setActiveKeyValues(kvs);
      setNewKeyName('');
      setNewKeyValue('');
      setNewKeyShow(false);
      // Attached to the mcpmuxd daemon, saved secrets stay there: they come
      // back masked. They can be replaced, not shown or copied.
      if (redactedKeys(full.values).length > 0) {
        info(
          'Saved values are hidden',
          'McpMux is attached to the mcpmuxd daemon, which keeps saved secrets to itself. Enter a new value to replace one.'
        );
      }
    } catch (err) {
      showError('Failed to unlock profile secrets', String(err));
    } finally {
      setLoadingSecrets(false);
    }
  };

  const handleCopyValue = async (key: string, value: string) => {
    if (value.includes(REDACTED_SECRET)) {
      showError(
        'Value not available',
        `The saved value for "${key}" stays in the mcpmuxd daemon and cannot be copied here.`
      );
      return;
    }
    try {
      await navigator.clipboard.writeText(value);
      setCopiedKey(key);
      success('Copied to clipboard', `Secret value for "${key}" copied.`);
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
      copyTimerRef.current = setTimeout(() => {
        setCopiedKey((curr) => (curr === key ? null : curr));
      }, 2000);
    } catch (err) {
      showError('Clipboard Error', `Could not copy "${key}": ${String(err)}`);
    }
  };

  const handleAddKeyRow = () => {
    const key = newKeyName.trim();
    if (!key) return;
    if (activeKeyValues.some((item) => item.key.trim() === key)) {
      showError('Duplicate Key', `The key "${key}" is already present in this profile.`);
      return;
    }
    setActiveKeyValues((prev) => [...prev, { key, value: newKeyValue, show: newKeyShow }]);
    setNewKeyName('');
    setNewKeyValue('');
    setNewKeyShow(false);
  };

  const handleRemoveKey = (keyToRemove: string) => {
    setActiveKeyValues((prev) => prev.filter((item) => item.key !== keyToRemove));
  };

  const handleSaveActiveKeys = async () => {
    if (!unlockedProfile || !selectedSummary) return;

    const values: Record<string, string> = {};
    for (const item of activeKeyValues) {
      const trimmedKey = item.key.trim();
      if (!trimmedKey) continue;
      if (Object.prototype.hasOwnProperty.call(values, trimmedKey)) {
        showError('Duplicate Key', `The key "${trimmedKey}" appears more than once.`);
        return;
      }
      values[trimmedKey] = item.value;
    }

    // Include any draft key typed into "Add New Secret Key" so clicking "Save Changes"
    // never silently drops an unsubmitted row.
    const draftKey = newKeyName.trim();
    if (draftKey) {
      if (Object.prototype.hasOwnProperty.call(values, draftKey)) {
        showError('Duplicate Key', `The key "${draftKey}" is already present in this profile.`);
        return;
      }
      values[draftKey] = newKeyValue;
    } else if (newKeyValue.trim()) {
      showError('Missing Key Name', 'Enter a key name for your new secret value before saving.');
      return;
    }

    try {
      setIsSavingKeys(true);
      const updatedSummary = await updateCredentialProfile(
        unlockedProfile.id,
        selectedSummary.name,
        values
      );
      // Resync local unlocked state to canonical trimmed keys so `hasUnsavedChanges` clears cleanly.
      const canonicalValues = { ...values };
      setUnlockedProfile((prev) =>
        prev
          ? {
              ...prev,
              name: updatedSummary.name,
              values: canonicalValues,
              updated_at: updatedSummary.updated_at,
            }
          : null
      );
      setActiveKeyValues(
        Object.entries(canonicalValues)
          .sort(([a], [b]) => a.localeCompare(b))
          .map(([k, v]) => ({ key: k, value: v, show: false }))
      );
      setNewKeyName('');
      setNewKeyValue('');
      setNewKeyShow(false);

      const spaceCount = updatedSummary.usage_count;
      success(
        'Secrets Updated',
        spaceCount > 0
          ? `Profile "${updatedSummary.name}" saved and ${spaceCount} linked server(s) refreshed.`
          : `Credential profile "${updatedSummary.name}" updated.`
      );
      await fetchProfiles(updatedSummary.id);
    } catch (err) {
      showError('Failed to save secrets', String(err));
    } finally {
      setIsSavingKeys(false);
    }
  };

  const handleDeleteProfile = async () => {
    if (!selectedSummary) return;
    const usages = selectedSummary.usages ?? [];
    const blastRadius =
      usages.length > 0
        ? ` Linked servers in ${usages
            .map((u) => `"${u.space_name}"`)
            .join(', ')} will be disconnected immediately and lose access to these secrets.`
        : ' No installed servers currently reference this profile.';

    const confirmed = await confirm({
      title: `Delete profile "${selectedSummary.name}"?`,
      message: `Are you sure you want to permanently delete this credential profile?${blastRadius}`,
      confirmLabel: 'Delete Profile',
      variant: 'danger',
    });
    if (!confirmed) return;

    try {
      await deleteCredentialProfile(selectedSummary.id);
      lockSecrets();
      success('Profile Deleted', `Profile "${selectedSummary.name}" has been deleted.`);
      await fetchProfiles();
    } catch (err) {
      showError('Failed to delete profile', String(err));
    }
  };

  const selectedUsages = selectedSummary?.usages ?? [];

  return (
    <>
      <ToastContainer toasts={toasts} onClose={dismiss} />
      {ConfirmDialogElement}

      <div className="flex h-full flex-col overflow-hidden" data-testid="credentials-page">
        {/* Top Header */}
        <header className="flex-shrink-0 border-b border-[rgb(var(--border-subtle))] p-6 sm:p-8">
          <div className="mx-auto flex max-w-[2000px] flex-col gap-4 sm:flex-row sm:items-center sm:justify-between">
            <div>
              <h1 className="flex items-center gap-3 text-2xl font-bold sm:text-3xl">
                <KeyRound className="h-7 w-7 text-[rgb(var(--primary))]" />
                Credential Profiles
              </h1>
              <p className="mt-1 text-sm text-[rgb(var(--muted))]">
                Reusable API keys, tokens, and server input variables shared across Spaces. Profiles
                survive server uninstalls, rotate live across linked servers, and are separate from
                per-Space OAuth sessions.
              </p>
            </div>
            <div className="flex items-center gap-2">
              <Button
                variant="secondary"
                size="sm"
                onClick={() => fetchProfiles(selectedProfileId ?? undefined)}
                disabled={loading}
                title="Refresh profiles"
              >
                <RefreshCw className={`h-4 w-4 ${loading ? 'animate-spin' : ''}`} />
              </Button>
              <Button
                variant="primary"
                size="sm"
                onClick={() => setIsCreateOpen(true)}
                className="flex items-center gap-1.5"
                data-testid="create-credential-profile-btn"
              >
                <Plus className="h-4 w-4" />
                New Profile
              </Button>
            </div>
          </div>
        </header>

        {/* Master-Detail Layout */}
        <div className="flex flex-1 overflow-hidden">
          {/* Left Sub-Sidebar: Profiles List */}
          <aside className="flex w-80 flex-shrink-0 flex-col border-r border-[rgb(var(--border-subtle))] bg-[rgb(var(--surface-subtle))]">
            {/* Search filter */}
            <div className="border-b border-[rgb(var(--border-subtle))] p-3">
              <div className="relative">
                <Search className="absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[rgb(var(--muted))]" />
                <input
                  type="text"
                  placeholder="Search profiles or Spaces..."
                  value={searchQuery}
                  onChange={(e) => setSearchQuery(e.target.value)}
                  className="w-full rounded-lg border border-[rgb(var(--border))] bg-[rgb(var(--surface))] py-1.5 pl-8 pr-3 text-xs text-[rgb(var(--foreground))] placeholder:text-[rgb(var(--muted))] focus:outline-none focus:ring-2 focus:ring-[rgb(var(--primary))]/40"
                  data-testid="credentials-search-input"
                />
              </div>
            </div>

            {/* Profiles items */}
            <div className="flex-1 space-y-2 overflow-y-auto p-3">
              {loading && profiles.length === 0 ? (
                <div className="py-8 text-center text-xs text-[rgb(var(--muted))]">
                  <Loader2 className="mx-auto mb-2 h-5 w-5 animate-spin" />
                  Loading profiles...
                </div>
              ) : filteredProfiles.length === 0 ? (
                <div className="px-2 py-8 text-center text-xs text-[rgb(var(--muted))]">
                  {searchQuery
                    ? 'No profiles match your search.'
                    : 'No credential profiles saved yet.'}
                </div>
              ) : (
                filteredProfiles.map((p) => {
                  const isSelected = p.id === selectedProfileId;
                  return (
                    <button
                      type="button"
                      key={p.id}
                      onClick={() => handleSelectProfile(p.id)}
                      className={`w-full rounded-xl border p-3 text-left transition-all ${
                        isSelected
                          ? 'border-[rgb(var(--primary))] bg-[rgb(var(--primary))]/10 shadow-sm'
                          : 'border-[rgb(var(--border))] bg-[rgb(var(--surface))] hover:border-[rgb(var(--border-hover))] hover:bg-[rgb(var(--surface-hover))]'
                      }`}
                      data-testid={`profile-sidebar-item-${p.id}`}
                    >
                      <div className="flex items-center justify-between gap-2">
                        <span className="truncate text-sm font-semibold text-[rgb(var(--foreground))]">
                          {p.name}
                        </span>
                        {p.usage_count > 0 ? (
                          <span className="inline-flex flex-shrink-0 items-center gap-1 rounded bg-emerald-500/10 px-1.5 py-0.5 text-[10px] font-medium text-emerald-600 dark:text-emerald-400">
                            <Layers className="h-2.5 w-2.5" />
                            {p.usage_count}
                          </span>
                        ) : null}
                      </div>

                      <div className="mt-1 flex items-center justify-between text-xs text-[rgb(var(--muted))]">
                        <span className="truncate font-mono text-[11px]">
                          {p.server_name || p.server_id}
                        </span>
                        <span className="flex-shrink-0 text-[10px]">
                          {p.input_keys.length} {p.input_keys.length === 1 ? 'key' : 'keys'}
                        </span>
                      </div>
                    </button>
                  );
                })
              )}
            </div>

            {/* Bottom count badge */}
            <div className="flex items-center justify-between border-t border-[rgb(var(--border-subtle))] p-3 text-[11px] text-[rgb(var(--muted))]">
              <span>{profiles.length} total profiles</span>
              <button
                type="button"
                onClick={() => setIsCreateOpen(true)}
                className="flex items-center gap-1 font-medium text-[rgb(var(--primary))] hover:underline"
              >
                <Plus className="h-3 w-3" />
                Add
              </button>
            </div>
          </aside>

          {/* Right Detail View */}
          <main className="flex-1 overflow-y-auto bg-[rgb(var(--background))] p-6 sm:p-8">
            <div className="mx-auto max-w-4xl space-y-6">
              {selectedSummary ? (
                <>
                  {/* Profile Header Card */}
                  <Card className="border-[rgb(var(--border))]">
                    <CardHeader className="pb-4">
                      <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
                        <div className="flex items-center gap-3">
                          <div className="flex h-10 w-10 items-center justify-center rounded-xl bg-[rgb(var(--primary))]/10 text-[rgb(var(--primary))]">
                            <KeyRound className="h-5 w-5" />
                          </div>
                          <div>
                            <CardTitle className="text-xl">{selectedSummary.name}</CardTitle>
                            <div className="mt-1 flex flex-wrap items-center gap-2">
                              <span className="rounded border border-[rgb(var(--border))] bg-[rgb(var(--surface-subtle))] px-2 py-0.5 font-mono text-xs text-[rgb(var(--foreground))]">
                                {selectedSummary.server_name || selectedSummary.server_id}
                              </span>
                              {selectedSummary.server_name && selectedSummary.server_id ? (
                                <span className="font-mono text-xs text-[rgb(var(--muted))]">
                                  ({selectedSummary.server_id})
                                </span>
                              ) : null}
                              <span className="inline-flex items-center gap-1 rounded bg-emerald-500/10 px-2 py-0.5 text-xs font-medium text-emerald-600 dark:text-emerald-400">
                                <ShieldCheck className="h-3.5 w-3.5" />
                                AES-256-GCM Encrypted
                              </span>
                            </div>
                          </div>
                        </div>

                        <div className="flex items-center gap-2 self-start sm:self-auto">
                          <Button
                            variant="secondary"
                            size="sm"
                            onClick={() => setEditingProfileTarget(selectedSummary)}
                            className="flex items-center gap-1.5"
                            data-testid="edit-profile-name-btn"
                          >
                            <Edit2 className="h-3.5 w-3.5" />
                            Rename
                          </Button>
                          <Button
                            variant="ghost"
                            size="sm"
                            onClick={handleDeleteProfile}
                            className="flex items-center gap-1.5 text-red-600 hover:bg-red-500/10 hover:text-red-700"
                            data-testid="delete-profile-btn"
                          >
                            <Trash2 className="h-3.5 w-3.5" />
                            Delete
                          </Button>
                        </div>
                      </div>
                    </CardHeader>
                  </Card>

                  {/* Secrets & Variables Card */}
                  <Card className="border-[rgb(var(--border))]">
                    <CardHeader>
                      <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
                        <div>
                          <CardTitle className="flex items-center gap-2 text-lg">
                            <Lock className="h-4 w-4 text-emerald-600 dark:text-emerald-400" />
                            Stored Secrets &amp; Input Variables
                          </CardTitle>
                          <CardDescription className="mt-1">
                            {unlockedProfile
                              ? 'Values are decrypted for editing. Saving rotates credentials live on all linked running servers.'
                              : 'Secret values stay encrypted in the vault until you unlock this profile.'}
                          </CardDescription>
                        </div>
                        <div className="flex items-center gap-2">
                          {unlockedProfile ? (
                            <>
                              {hasUnsavedChanges ? (
                                <Button
                                  variant="primary"
                                  size="sm"
                                  onClick={handleSaveActiveKeys}
                                  disabled={isSavingKeys}
                                  data-testid="save-profile-keys-btn"
                                >
                                  {isSavingKeys ? (
                                    <>
                                      <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />
                                      Saving...
                                    </>
                                  ) : (
                                    'Save Changes'
                                  )}
                                </Button>
                              ) : null}
                              <Button
                                variant="secondary"
                                size="sm"
                                onClick={async () => {
                                  if (hasUnsavedChanges) {
                                    const discard = await confirm({
                                      title: 'Discard unsaved changes?',
                                      message:
                                        'Locking this profile will discard your unsaved secret edits.',
                                      confirmLabel: 'Discard & Lock',
                                      variant: 'danger',
                                    });
                                    if (!discard) return;
                                  }
                                  lockSecrets();
                                }}
                                data-testid="lock-profile-secrets-btn"
                              >
                                <Lock className="mr-1.5 h-3.5 w-3.5" />
                                Lock
                              </Button>
                            </>
                          ) : (
                            <Button
                              variant="secondary"
                              size="sm"
                              onClick={handleUnlockSecrets}
                              disabled={loadingSecrets}
                              data-testid="unlock-profile-secrets-btn"
                            >
                              {loadingSecrets ? (
                                <>
                                  <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />
                                  Unlocking...
                                </>
                              ) : (
                                <>
                                  <Unlock className="mr-1.5 h-3.5 w-3.5" />
                                  View / Edit Secrets
                                </>
                              )}
                            </Button>
                          )}
                        </div>
                      </div>
                    </CardHeader>
                    <CardContent className="space-y-4">
                      {!unlockedProfile ? (
                        /* Locked view: displays only non-sensitive key names without fetching secrets */
                        selectedSummary.input_keys.length === 0 ? (
                          <div className="rounded-xl border border-dashed border-[rgb(var(--border))] py-8 text-center text-xs text-[rgb(var(--muted))]">
                            No keys stored in this profile yet. Click &ldquo;View / Edit
                            Secrets&rdquo; to add keys.
                          </div>
                        ) : (
                          <div className="space-y-2">
                            {selectedSummary.input_keys.map((keyName) => (
                              <div
                                key={keyName}
                                className="flex items-center justify-between gap-3 rounded-lg border border-[rgb(var(--border))] bg-[rgb(var(--surface))] p-3"
                                data-testid={`locked-secret-key-${keyName}`}
                              >
                                <span className="truncate font-mono text-xs font-semibold text-[rgb(var(--foreground))]">
                                  {keyName}
                                </span>
                                <span className="font-mono text-xs tracking-widest text-[rgb(var(--muted))]">
                                  ••••••••••••
                                </span>
                              </div>
                            ))}
                          </div>
                        )
                      ) : (
                        <>
                          {activeKeyValues.length === 0 ? (
                            <div className="rounded-xl border border-dashed border-[rgb(var(--border))] py-8 text-center text-xs text-[rgb(var(--muted))]">
                              No secret keys in this profile yet. Add your first key below.
                            </div>
                          ) : (
                            <div className="space-y-2.5">
                              {activeKeyValues.map((item, idx) => (
                                <div
                                  key={item.key}
                                  className="flex items-center justify-between gap-3 rounded-lg border border-[rgb(var(--border))] bg-[rgb(var(--surface))] p-3"
                                  data-testid={`secret-key-row-${item.key}`}
                                >
                                  <div className="w-1/3 min-w-0">
                                    <span className="block truncate font-mono text-xs font-semibold text-[rgb(var(--foreground))]">
                                      {item.key}
                                    </span>
                                  </div>

                                  <div className="flex flex-1 items-center gap-2">
                                    <div className="relative flex-1">
                                      <input
                                        type={item.show ? 'text' : 'password'}
                                        value={item.value}
                                        autoComplete="off"
                                        autoCorrect="off"
                                        autoCapitalize="off"
                                        spellCheck={false}
                                        onChange={(e) => {
                                          const newVal = e.target.value;
                                          setActiveKeyValues((prev) =>
                                            prev.map((k, i) =>
                                              i === idx ? { ...k, value: newVal } : k
                                            )
                                          );
                                        }}
                                        className="w-full rounded-md border border-[rgb(var(--border))] bg-[rgb(var(--background))] px-2.5 py-1.5 pr-8 font-mono text-xs text-[rgb(var(--foreground))] focus:outline-none focus:ring-1 focus:ring-[rgb(var(--primary))]"
                                        data-testid={`secret-value-input-${item.key}`}
                                      />
                                      <button
                                        type="button"
                                        onClick={() => {
                                          setActiveKeyValues((prev) =>
                                            prev.map((k, i) =>
                                              i === idx ? { ...k, show: !k.show } : k
                                            )
                                          );
                                        }}
                                        className="absolute right-2 top-1/2 -translate-y-1/2 text-[rgb(var(--muted))] hover:text-[rgb(var(--foreground))]"
                                        title={item.show ? 'Hide value' : 'Show value'}
                                      >
                                        {item.show ? (
                                          <EyeOff className="h-3.5 w-3.5" />
                                        ) : (
                                          <Eye className="h-3.5 w-3.5" />
                                        )}
                                      </button>
                                    </div>

                                    <Button
                                      variant="ghost"
                                      size="sm"
                                      onClick={() => handleCopyValue(item.key, item.value)}
                                      className="h-8 w-8 p-0"
                                      title="Copy secret"
                                      data-testid={`copy-secret-btn-${item.key}`}
                                    >
                                      {copiedKey === item.key ? (
                                        <Check className="h-3.5 w-3.5 text-emerald-500" />
                                      ) : (
                                        <Copy className="h-3.5 w-3.5" />
                                      )}
                                    </Button>

                                    <Button
                                      variant="ghost"
                                      size="sm"
                                      onClick={() => handleRemoveKey(item.key)}
                                      className="h-8 w-8 p-0 text-[rgb(var(--muted))] hover:text-red-500"
                                      title="Delete variable"
                                      data-testid={`remove-secret-btn-${item.key}`}
                                    >
                                      <Trash2 className="h-3.5 w-3.5" />
                                    </Button>
                                  </div>
                                </div>
                              ))}
                            </div>
                          )}

                          {/* Add new key row */}
                          <div className="space-y-3 rounded-xl border border-dashed border-[rgb(var(--border-subtle))] bg-[rgb(var(--surface-subtle))] p-3.5">
                            <span className="block text-xs font-semibold text-[rgb(var(--foreground))]">
                              Add New Secret Key
                            </span>
                            <div className="flex flex-col items-center gap-2 sm:flex-row">
                              <input
                                type="text"
                                placeholder="KEY_NAME (e.g. API_KEY)"
                                value={newKeyName}
                                onChange={(e) => setNewKeyName(e.target.value)}
                                autoComplete="off"
                                autoCorrect="off"
                                autoCapitalize="off"
                                spellCheck={false}
                                className="w-full rounded-lg border border-[rgb(var(--border))] bg-[rgb(var(--surface))] px-3 py-1.5 font-mono text-xs text-[rgb(var(--foreground))] focus:outline-none focus:ring-2 focus:ring-[rgb(var(--primary))]/40 sm:w-1/3"
                                data-testid="new-secret-key-input"
                              />
                              <div className="relative w-full sm:flex-1">
                                <input
                                  type={newKeyShow ? 'text' : 'password'}
                                  placeholder="Secret value"
                                  value={newKeyValue}
                                  onChange={(e) => setNewKeyValue(e.target.value)}
                                  autoComplete="off"
                                  autoCorrect="off"
                                  autoCapitalize="off"
                                  spellCheck={false}
                                  className="w-full rounded-lg border border-[rgb(var(--border))] bg-[rgb(var(--surface))] px-3 py-1.5 pr-8 font-mono text-xs text-[rgb(var(--foreground))] focus:outline-none focus:ring-2 focus:ring-[rgb(var(--primary))]/40"
                                  data-testid="new-secret-value-input"
                                />
                                <button
                                  type="button"
                                  onClick={() => setNewKeyShow(!newKeyShow)}
                                  className="absolute right-2 top-1/2 -translate-y-1/2 text-[rgb(var(--muted))] hover:text-[rgb(var(--foreground))]"
                                  aria-label={newKeyShow ? 'Hide value' : 'Show value'}
                                >
                                  {newKeyShow ? (
                                    <EyeOff className="h-3.5 w-3.5" />
                                  ) : (
                                    <Eye className="h-3.5 w-3.5" />
                                  )}
                                </button>
                              </div>
                              <Button
                                variant="secondary"
                                size="sm"
                                onClick={handleAddKeyRow}
                                disabled={!newKeyName.trim()}
                                className="w-full sm:w-auto"
                                data-testid="add-secret-key-btn"
                              >
                                <Plus className="mr-1.5 h-3.5 w-3.5" />
                                Add Key
                              </Button>
                            </div>
                          </div>
                        </>
                      )}
                    </CardContent>
                  </Card>

                  {/* Usage & Blast-Radius Card */}
                  <Card className="border-[rgb(var(--border))]">
                    <CardHeader>
                      <CardTitle className="flex items-center gap-2 text-base">
                        <Layers className="h-4 w-4 text-[rgb(var(--primary))]" />
                        Linked Spaces ({selectedSummary.usage_count})
                      </CardTitle>
                      <CardDescription className="text-xs">
                        {selectedUsages.length > 0
                          ? 'Rotating secrets reconnects enabled servers below immediately. Deleting this profile revokes access and disconnects linked servers.'
                          : 'No installed servers are linked to this profile yet. Link it from any Space under Servers → Configure.'}
                      </CardDescription>
                    </CardHeader>
                    {selectedUsages.length > 0 ? (
                      <CardContent className="space-y-2 pt-0">
                        {selectedUsages.map((usage) => (
                          <div
                            key={`${usage.space_id}:${usage.server_id}`}
                            className="flex items-center justify-between rounded-lg border border-[rgb(var(--border))] bg-[rgb(var(--surface))] px-3 py-2 text-xs"
                            data-testid={`profile-usage-${usage.space_id}`}
                          >
                            <div className="flex min-w-0 items-center gap-2">
                              <span className="truncate font-semibold text-[rgb(var(--foreground))]">
                                {usage.space_name}
                              </span>
                              <span className="truncate font-mono text-[11px] text-[rgb(var(--muted))]">
                                {usage.server_id}
                              </span>
                            </div>
                            <span
                              className={`flex-shrink-0 rounded px-2 py-0.5 text-[10px] font-medium ${
                                usage.enabled
                                  ? 'bg-emerald-500/10 text-emerald-600 dark:text-emerald-400'
                                  : 'bg-[rgb(var(--surface-hover))] text-[rgb(var(--muted))]'
                              }`}
                            >
                              {usage.enabled ? 'Enabled' : 'Disabled'}
                            </span>
                          </div>
                        ))}
                      </CardContent>
                    ) : null}
                  </Card>
                </>
              ) : (
                /* Empty state when no profile selected */
                <div className="py-20 text-center">
                  <div className="mx-auto mb-4 flex h-16 w-16 items-center justify-center rounded-2xl bg-[rgb(var(--primary))]/10 text-[rgb(var(--primary))]">
                    <KeyRound className="h-8 w-8" />
                  </div>
                  <h3 className="text-lg font-bold text-[rgb(var(--foreground))]">
                    Manage Credential Profiles
                  </h3>
                  <p className="mx-auto mt-2 max-w-md text-xs text-[rgb(var(--muted))]">
                    Select a profile from the left sidebar to inspect its linked Spaces or unlock
                    its secrets. Or create a new profile to share tokens across servers in multiple
                    Spaces.
                  </p>
                  <Button
                    variant="primary"
                    size="sm"
                    onClick={() => setIsCreateOpen(true)}
                    className="mt-6 inline-flex items-center gap-2"
                  >
                    <Plus className="h-4 w-4" />
                    Create Profile
                  </Button>
                </div>
              )}
            </div>
          </main>
        </div>
      </div>

      {/* Modals */}
      <CreateProfileModal
        open={isCreateOpen}
        onClose={() => setIsCreateOpen(false)}
        onCreated={(newProfile) => {
          success('Profile Created', `Credential profile "${newProfile.name}" created.`);
          fetchProfiles(newProfile.id);
        }}
      />

      <EditProfileModal
        profile={editingProfileTarget}
        open={Boolean(editingProfileTarget)}
        onClose={() => setEditingProfileTarget(null)}
        onUpdated={(updated) => {
          setUnlockedProfile((prev) =>
            prev && prev.id === updated.id
              ? { ...prev, name: updated.name, updated_at: updated.updated_at }
              : prev
          );
          fetchProfiles(updated.id);
          success('Profile Renamed', `Profile renamed to "${updated.name}".`);
        }}
      />
    </>
  );
}
