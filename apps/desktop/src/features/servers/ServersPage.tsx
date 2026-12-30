/**
 * Servers page for managing installed MCP servers and their connections.
 *
 * Uses event-driven ServerManager for:
 * - Real-time status updates via Tauri events
 * - Connect/Reconnect/Cancel button logic
 * - Auth progress display during OAuth
 */

import { useEffect, useState, useCallback, useMemo, useRef } from 'react';
import { open } from '@tauri-apps/plugin-dialog';
import {
  ChevronDown,
  ChevronRight,
  Wrench,
  MessageSquare,
  FileText,
  Loader2,
  Clock,
  FileJson,
  FolderOpen,
  Compass,
  ArrowRight,
  ArrowDownAZ,
  KeyRound,
  Key,
} from 'lucide-react';
import { PageHeader } from '@mcpmux/ui';
import { ServerActionMenu } from './ServerActionMenu';
import { readStoredToolsSort, sortServers, storeToolsSort, type ToolsSort } from './sortServers';
import type {
  ServerViewModel,
  ServerDefinition,
  InstalledServerState,
  InputDefinition,
} from '../../types/registry';
import type { ServerFeature } from '@/lib/api/serverFeatures';
import { listServerFeaturesByServer } from '@/lib/api/serverFeatures';
import { getGatewayStatus } from '@/lib/api/gateway';
import { discoverServers, listInstalledServers } from '@/lib/api/registry';
import {
  findPriorCredential,
  fillEmptyCredentialValues,
  filterNonEmptyProfileValues,
  getPriorCredentialValues,
  type PriorCredentialSummary,
  listCredentialProfiles,
  getCredentialProfilesForServer,
  createCredentialProfile,
  type CredentialProfileSummary,
} from '@/lib/api/credentials';
import type { ConnectionStatus, ServerStatusResponse } from '@/lib/api/serverManager';
import { getServerStatuses as fetchServerStatuses } from '@/lib/api/serverManager';
import { useViewSpace, useNavigateTo } from '@/stores';
import { useServerManager } from '@/hooks/useServerManager';
import { useGatewayControl } from '@/features/gateway/useGatewayControl';
import { useGatewayEvents, useDomainEvents } from '@/hooks/useDomainEvents';
import type { GatewayChangedPayload, ServerChangedPayload } from '@/hooks/useDomainEvents';
import type { FeaturesUpdatedEvent } from '@/lib/api/serverManager';
import { ServerLogViewer } from '@/components/ServerLogViewer';
import { ServerIcon } from '@/components/ServerIcon';
import { ConfigEditorModal } from '@/components/ConfigEditorModal';
import { ServerDefinitionModal } from '@/components/ServerDefinitionModal';
import { OAuthClientCredentialsModal } from '@/components/OAuthClientCredentialsModal';
import { SourceBadge } from '@/components/SourceBadge';
import {
  isDcrNotSupportedError,
  listSpaceOAuthClients,
  type ServerOAuthClientInfo,
} from '@/lib/api/oauthClient';

// Helper to merge definitions with states (same as registryStore)
function isInputSatisfied(
  input: InputDefinition,
  inputValues: Record<string, string>,
  profileKeys?: ReadonlySet<string>
): boolean {
  if (inputValues[input.id]?.trim()) return true;
  if (input.default !== undefined && input.default !== null && String(input.default).length > 0) {
    return true;
  }
  if (profileKeys?.has(input.id)) return true;
  return false;
}

function mergeDefinitionsWithStates(
  definitions: ServerDefinition[],
  states: InstalledServerState[],
  profileKeysById?: ReadonlyMap<string, ReadonlySet<string>>
): ServerViewModel[] {
  const stateMap = new Map(states.map((s) => [s.server_id, s]));

  return definitions.map((def) => {
    const state = stateMap.get(def.id);

    // Check if any required inputs are missing (accounting for per-Space inputs,
    // defaults, and keys provided by a linked central Credential Profile)
    const inputs = def.transport.metadata?.inputs ?? [];
    const inputValues = state?.input_values ?? {};
    const profileKeys = state?.credential_profile_id
      ? profileKeysById?.get(state.credential_profile_id)
      : undefined;
    const missing_required_inputs = inputs.some(
      (input: InputDefinition) =>
        input.required && !isInputSatisfied(input, inputValues, profileKeys)
    );

    // Runtime status is in-memory only and comes from ServerManager.
    // Do not infer `connecting` from persisted `enabled`; custom/offline servers can
    // otherwise stay stuck in a synthetic Connecting state forever.
    const connection_status = 'disconnected';

    return {
      ...def,
      is_installed: !!state,
      enabled: state?.enabled ?? false,
      oauth_connected: state?.oauth_connected ?? false,
      input_values: inputValues,
      credential_profile_id: state?.credential_profile_id,
      connection_status, // Initial status, will be overridden by runtime events
      missing_required_inputs,
      last_error: null, // Runtime-only, will be set by ServerManager events
      created_at: state?.created_at, // Include for sorting
      installation_source: state?.source, // Track how server was installed
      env_overrides: state?.env_overrides ?? {},
      args_append: state?.args_append ?? [],
      extra_headers: state?.extra_headers ?? {},
    } as ServerViewModel;
  });
}

// Helper to create ServerViewModel from installed state when registry is unavailable
// Uses cached_definition if available (proper offline support), otherwise falls back to minimal data
function createOfflineServerViewModel(
  state: InstalledServerState,
  profileKeysById?: ReadonlyMap<string, ReadonlySet<string>>
): ServerViewModel {
  // Try to use cached definition first (proper offline support)
  if (state.cached_definition) {
    try {
      const definition: ServerDefinition = JSON.parse(state.cached_definition);
      const inputValues = state.input_values;
      const profileKeys = state.credential_profile_id
        ? profileKeysById?.get(state.credential_profile_id)
        : undefined;
      const requiredInputs = definition.transport.metadata?.inputs?.filter((i) => i.required) || [];
      const missing_required_inputs = requiredInputs.some(
        (input) => !isInputSatisfied(input, inputValues, profileKeys)
      );
      const connection_status = 'disconnected';

      return {
        ...definition,
        is_installed: true,
        enabled: state.enabled,
        oauth_connected: state.oauth_connected,
        input_values: inputValues,
        credential_profile_id: state.credential_profile_id,
        connection_status,
        missing_required_inputs,
        last_error: null,
        created_at: state.created_at,
        installation_source: state.source,
        env_overrides: state.env_overrides ?? {},
        args_append: state.args_append ?? [],
        extra_headers: state.extra_headers ?? {},
      } as ServerViewModel;
    } catch (e) {
      console.warn('[ServersPage] Failed to parse cached_definition, using minimal fallback:', e);
    }
  }

  // Fallback: minimal view model when no cached definition available
  return {
    id: state.server_id,
    name: state.server_name || state.server_id.split('/').pop() || state.server_id,
    description: '(Server definition not cached)',
    alias: null,
    icon: null,
    categories: [],
    publisher: null,
    source: { type: 'Bundled' },
    auth: null,
    transport: {
      type: 'stdio',
      command: 'unknown',
      args: [],
      env: {},
      metadata: { inputs: [] },
    },
    is_installed: true,
    enabled: state.enabled,
    oauth_connected: state.oauth_connected,
    input_values: state.input_values,
    credential_profile_id: state.credential_profile_id,
    connection_status: 'disconnected',
    missing_required_inputs: false,
    last_error: null,
    created_at: state.created_at,
    installation_source: state.source,
    env_overrides: state.env_overrides ?? {},
    args_append: state.args_append ?? [],
    extra_headers: state.extra_headers ?? {},
  } as ServerViewModel;
}

interface ConfigModalState {
  open: boolean;
  server: ServerViewModel | null;
  inputValues: Record<string, string>;
  /** If true, saving will also enable the server (from Enable flow) */
  enableOnSave?: boolean;
  /** Additional environment variable overrides */
  envOverrides: Record<string, string>;
  /** Additional arguments to append (stdio only) */
  argsAppend: string[];
  /** Extra HTTP headers (http only) */
  extraHeaders: Record<string, string>;
  /** Linked central credential profile ID, if any */
  credentialProfileId?: string | null;
}

export function ServersPage() {
  const [installedServers, setInstalledServers] = useState<ServerViewModel[]>([]);
  const [toolsSort, setToolsSort] = useState<ToolsSort>(readStoredToolsSort);
  const [gatewayRunning, setGatewayRunning] = useState(false);
  const [gatewayUrl, setGatewayUrl] = useState<string | null>(null);
  const [isLoading, setIsLoading] = useState(true);
  const [actionLoading, setActionLoading] = useState<string | null>(null);
  const gatewayControl = useGatewayControl();
  // Bottom toast notifications
  const [toast, setToast] = useState<{
    message: string;
    type: 'success' | 'error' | 'info';
  } | null>(null);
  const [configModal, setConfigModal] = useState<ConfigModalState>({
    open: false,
    server: null,
    inputValues: {},
    envOverrides: {},
    argsAppend: [],
    extraHeaders: {},
    credentialProfileId: null,
  });
  const [priorCredential, setPriorCredential] = useState<PriorCredentialSummary | null>(null);

  // Central credential profiles for the currently configured server
  const [availableProfiles, setAvailableProfiles] = useState<CredentialProfileSummary[]>([]);
  const [saveAsNewProfile, setSaveAsNewProfile] = useState(false);
  const [newProfileName, setNewProfileName] = useState('');

  const selectedConfigProfile = useMemo(
    () => availableProfiles.find((p) => p.id === configModal.credentialProfileId) ?? null,
    [availableProfiles, configModal.credentialProfileId]
  );
  const profileManagedKeys = useMemo(
    () => new Set(selectedConfigProfile?.input_keys ?? []),
    [selectedConfigProfile]
  );

  // Features state
  const [serverFeatures, setServerFeatures] = useState<Record<string, ServerFeature[]>>({});
  const [expandedServers, setExpandedServers] = useState<Set<string>>(new Set());
  const [loadingFeatures, setLoadingFeatures] = useState<Set<string>>(new Set());

  // Log viewer state
  const [logViewerServer, setLogViewerServer] = useState<{ id: string; name: string } | null>(null);

  // Definition viewer state
  const [definitionServer, setDefinitionServer] = useState<{ id: string; name: string } | null>(
    null
  );

  // Config editor state
  const [editConfigSpace, setEditConfigSpace] = useState<{ id: string; name: string } | null>(null);

  // Pre-registered outbound OAuth client metadata (per server in current space)
  const [oauthClients, setOauthClients] = useState<Record<string, ServerOAuthClientInfo>>({});
  const [oauthClientModal, setOauthClientModal] = useState<{
    spaceId: string;
    server: ServerViewModel;
    dcrUnsupported?: boolean;
  } | null>(null);
  const loadDataSeqRef = useRef(0);

  const viewSpace = useViewSpace();
  const navigateTo = useNavigateTo();

  const sortedServers = useMemo(
    () => sortServers(installedServers, toolsSort),
    [installedServers, toolsSort]
  );

  const handleToolsSortChange = (sort: ToolsSort) => {
    setToolsSort(sort);
    storeToolsSort(sort);
  };

  // Event-driven server status management
  const {
    statuses: serverStatuses,
    authProgress,
    enable: enableServerV2,
    disable: disableServerV2,
    connect: startAuthV2,
    cancel: cancelAuthV2,
    retry: retryConnectionV2,
  } = useServerManager({
    spaceId: viewSpace?.id || '',
    onFeaturesChange: (event: FeaturesUpdatedEvent) => {
      // Update features when they change
      console.log('[ServersPage] Features updated:', event);

      // Flatten features from the event (tools, prompts, resources)
      const allFeatures = [
        ...event.features.tools,
        ...event.features.prompts,
        ...event.features.resources,
      ];

      // Update server features state directly from event
      setServerFeatures((prev) => ({
        ...prev,
        [event.server_id]: allFeatures,
      }));

      // Automatically expand server to show features
      setExpandedServers((prev) => new Set(prev).add(event.server_id));
    },
  });

  // Helper to get runtime status for a server (from ServerManager events)
  const getRuntimeStatus = useCallback(
    (serverId: string): ConnectionStatus | undefined => {
      return serverStatuses[serverId]?.status;
    },
    [serverStatuses]
  );

  // Helper to check if server has connected before
  const hasConnectedBefore = useCallback(
    (serverId: string): boolean => {
      return serverStatuses[serverId]?.has_connected_before ?? false;
    },
    [serverStatuses]
  );

  // Helper to get auth progress for a server
  const getAuthRemainingSeconds = useCallback(
    (serverId: string): number | undefined => {
      return authProgress[serverId];
    },
    [authProgress]
  );

  // Show toast notification
  const showToast = (message: string, type: 'success' | 'error' | 'info' = 'info') => {
    setToast({ message, type });
    setTimeout(() => setToast(null), 5000);
  };

  // Load data on mount only
  useEffect(() => {
    loadData();
  }, []);

  useEffect(() => {
    setServerFeatures({});
    setExpandedServers(new Set());
    setLoadingFeatures(new Set());
    setOauthClients({});
    setOauthClientModal(null);
    loadData();
  }, [viewSpace?.id]);

  // Load credential profiles when modal opens for a server
  useEffect(() => {
    if (!configModal.open || !configModal.server?.id) {
      setAvailableProfiles([]);
      setSaveAsNewProfile(false);
      setNewProfileName('');
      return;
    }

    let active = true;
    getCredentialProfilesForServer(configModal.server.id)
      .then((profiles) => {
        if (active) setAvailableProfiles(profiles);
      })
      .catch((err) => {
        console.error('Failed to load credential profiles for server:', err);
        if (active) setAvailableProfiles([]);
      });

    return () => {
      active = false;
    };
  }, [configModal.open, configModal.server?.id]);

  // Subscribe to gateway events for reactive updates (no polling!)
  useGatewayEvents((payload: GatewayChangedPayload) => {
    if (payload.action === 'started') {
      setGatewayRunning(true);
      setGatewayUrl(payload.url || null);
      // Status changes are handled via per-space events
    } else if (payload.action === 'stopped') {
      setGatewayRunning(false);
      setGatewayUrl(null);
    }
  });

  // Subscribe to server lifecycle events (install/uninstall)
  const { subscribe } = useDomainEvents();
  useEffect(() => {
    return subscribe('server-changed', (payload: ServerChangedPayload) => {
      if (!viewSpace || payload.space_id !== viewSpace.id) {
        return;
      }

      // Reload server list when a server is installed, uninstalled, or updated
      if (
        payload.action === 'installed' ||
        payload.action === 'uninstalled' ||
        payload.action === 'config_updated'
      ) {
        console.log('[ServersPage] Server lifecycle event:', payload.action, payload.server_id);
        loadData();
      }
    });
  }, [viewSpace?.id]);

  // Note: Server status changes are handled by useServerManager hook
  // which updates serverStatuses state via events. No need to re-fetch
  // server definitions on status changes - they don't change.

  const loadData = async () => {
    const requestSeq = ++loadDataSeqRef.current;
    const targetSpaceId = viewSpace?.id;

    try {
      setIsLoading(true);

      // Use allSettled so we can show installed servers even if registry is offline
      const [
        installedResult,
        gatewayResult,
        definitionsResult,
        statusesResult,
        profilesResult,
        oauthClientsResult,
      ] = await Promise.allSettled([
        listInstalledServers(targetSpaceId),
        getGatewayStatus(targetSpaceId),
        discoverServers(),
        targetSpaceId
          ? fetchServerStatuses(targetSpaceId)
          : Promise.resolve({} as Record<string, ServerStatusResponse>),
        listCredentialProfiles(),
        targetSpaceId
          ? listSpaceOAuthClients(targetSpaceId)
          : Promise.resolve({} as Record<string, ServerOAuthClientInfo>),
      ]);

      // Drop stale responses if the user switched Spaces or triggered a newer load.
      if (requestSeq !== loadDataSeqRef.current) {
        return;
      }

      // Extract values, using fallbacks for failures
      const installed = installedResult.status === 'fulfilled' ? installedResult.value : [];
      const gateway =
        gatewayResult.status === 'fulfilled' ? gatewayResult.value : { running: false, url: null };
      const definitions = definitionsResult.status === 'fulfilled' ? definitionsResult.value : [];
      const runtimeStatuses: Record<string, ServerStatusResponse> =
        statusesResult.status === 'fulfilled' ? statusesResult.value : {};
      const allProfiles: CredentialProfileSummary[] =
        profilesResult.status === 'fulfilled' ? profilesResult.value : [];
      const profileKeysById = new Map<string, ReadonlySet<string>>(
        allProfiles.map((p) => [p.id, new Set(p.input_keys)])
      );
      const hasFreshOAuthClients =
        !targetSpaceId || (oauthClientsResult.status === 'fulfilled' && Boolean(oauthClientsResult.value));
      const spaceOAuthClients: Record<string, ServerOAuthClientInfo> =
        targetSpaceId && oauthClientsResult.status === 'fulfilled' && oauthClientsResult.value
          ? oauthClientsResult.value
          : {};

      // Log if registry is offline but we have installed servers
      if (definitionsResult.status === 'rejected' && installed.length > 0) {
        console.warn(
          '[ServersPage] Registry offline, showing installed servers with cached/minimal info'
        );
        showToast('Registry offline - showing cached server info', 'info');
      }

      // Merge definitions with installed states
      // If definitions are missing, create minimal ServerViewModels from installed states
      let mergedServers: ServerViewModel[];

      if (definitions.length > 0) {
        // Space-local `user_config` servers own their own cached_definition and must
        // never be overwritten by global Registry/Private Library catalog entries.
        const spaceLocalInstalled = installed.filter((s) => s.source?.type === 'user_config');
        const catalogBackedInstalled = installed.filter((s) => s.source?.type !== 'user_config');

        const allMerged = mergeDefinitionsWithStates(
          definitions,
          catalogBackedInstalled,
          profileKeysById
        );
        mergedServers = allMerged.filter((s) => s.is_installed);

        // Handle catalog-backed installed servers not present in definitions
        // plus all Space-local user_config servers using their own cached definitions.
        const matchedServerIds = new Set(mergedServers.map((s) => s.id));
        const unmatchedInstalled = [
          ...catalogBackedInstalled.filter((s) => !matchedServerIds.has(s.server_id)),
          ...spaceLocalInstalled,
        ];
        if (unmatchedInstalled.length > 0) {
          const offlineViewModels = unmatchedInstalled.map((state) =>
            createOfflineServerViewModel(state, profileKeysById)
          );
          mergedServers = [...mergedServers, ...offlineViewModels];
        }
      } else {
        // Offline case: create minimal view models from installed states only
        mergedServers = installed.map((state) =>
          createOfflineServerViewModel(state, profileKeysById)
        );
      }

      // Apply runtime statuses from ServerManager to fix initial connection_status
      // (the view-model builders seed 'disconnected'; ServerManager owns the real
      // runtime status, which arrives via events)
      const mapStatus = (s: ConnectionStatus): ServerViewModel['connection_status'] => {
        if (s === 'refreshing' || s === 'authenticating') return 'connecting';
        return s;
      };
      for (const server of mergedServers) {
        const runtime = runtimeStatuses[server.id];
        if (runtime) {
          server.connection_status = mapStatus(runtime.status);
          server.last_error = runtime.message || null;
        }
      }

      setInstalledServers(mergedServers);
      if (hasFreshOAuthClients) {
        setOauthClients(spaceOAuthClients);
      }
      setGatewayRunning(gateway.running);
      setGatewayUrl(gateway.url);
    } catch (e) {
      console.error('Failed to load data:', e);
    } finally {
      if (requestSeq === loadDataSeqRef.current) {
        setIsLoading(false);
      }
    }
  };

  // Load features for a specific server
  const loadFeaturesForServer = async (serverId: string) => {
    if (!viewSpace) return;

    setLoadingFeatures((prev) => new Set(prev).add(serverId));
    try {
      const features = await listServerFeaturesByServer(viewSpace.id, serverId);
      setServerFeatures((prev) => ({
        ...prev,
        [serverId]: features,
      }));
    } catch (e) {
      console.warn(`Failed to load features for ${serverId}:`, e);
    } finally {
      setLoadingFeatures((prev) => {
        const next = new Set(prev);
        next.delete(serverId);
        return next;
      });
    }
  };

  // Toggle server expansion
  const toggleExpanded = (serverId: string) => {
    setExpandedServers((prev) => {
      const next = new Set(prev);
      if (next.has(serverId)) {
        next.delete(serverId);
      } else {
        next.add(serverId);
        // Load features if not already loaded
        if (!serverFeatures[serverId]) {
          loadFeaturesForServer(serverId);
        }
      }
      return next;
    });
  };

  /**
   * Determine what action button to show based on server state:
   * - 'enable': Server is installed but not enabled
   * - 'configure': Server is enabled but missing required inputs
   * - 'connecting': Server is connecting (show spinner)
   * - 'authenticating': OAuth flow in progress (show cancel button)
   * - 'auth_required': Server needs OAuth connection (show Connect/Reconnect button)
   * - 'running': Server is connected and running
   * - 'error': Server has an error
   * - 'connected_auto': Non-OAuth server that's connected (no action buttons needed)
   * - 'disconnected': Server is enabled but has no active runtime connection
   */
  const getServerAction = (
    server: ServerViewModel
  ):
    | 'enable'
    | 'configure'
    | 'connecting'
    | 'authenticating'
    | 'auth_required'
    | 'running'
    | 'error'
    | 'connected_auto'
    | 'disconnected' => {
    if (!server.enabled) {
      return 'enable';
    }

    // Check if missing required inputs
    if (server.missing_required_inputs) {
      return 'configure';
    }

    // Get runtime status from ServerManager (event-driven)
    const runtimeStatus = getRuntimeStatus(server.id);

    // Use runtime status if available (more accurate, event-driven)
    if (runtimeStatus) {
      switch (runtimeStatus) {
        case 'connected':
          return server.auth?.type === 'oauth' ? 'running' : 'connected_auto';
        case 'connecting':
        case 'refreshing':
          return 'connecting';
        case 'authenticating':
          return 'authenticating';
        case 'oauth_required':
          return 'auth_required';
        case 'error':
          return 'error';
        case 'disconnected':
          return server.auth?.type === 'oauth' ? 'auth_required' : 'disconnected';
      }
    }

    // Use connection_status from backend as fallback
    if (server.connection_status === 'connected') {
      return server.auth?.type === 'oauth' ? 'running' : 'connected_auto';
    }
    if (server.connection_status === 'connecting') {
      return 'connecting';
    }
    if (server.connection_status === 'error') {
      return 'error';
    }
    if (server.connection_status === 'oauth_required') {
      return 'auth_required';
    }

    // For OAuth servers: show Connect button
    // Check both static definition and runtime oauth_connected flag
    // (some servers like Sentry declare api_key but actually use OAuth at runtime)
    if (server.auth?.type === 'oauth' || server.oauth_connected) {
      return 'auth_required';
    }

    // Enabled but no runtime connection exists yet. Let the user start/retry it.
    return 'disconnected';
  };

  // Get display status for UI
  const getDisplayStatus = (server: ServerViewModel): string => {
    const action = getServerAction(server);
    const remainingSeconds = getAuthRemainingSeconds(server.id);

    switch (action) {
      case 'enable':
        return 'Disabled';
      case 'configure':
        return 'Needs Configuration';
      case 'connecting':
        return 'Connecting...';
      case 'authenticating':
        if (remainingSeconds !== undefined) {
          const minutes = Math.floor(remainingSeconds / 60);
          const seconds = remainingSeconds % 60;
          return `Authenticating... (${minutes}m ${seconds}s)`;
        }
        return 'Authenticating...';
      case 'auth_required':
        return hasConnectedBefore(server.id) ? 'Reconnect Required' : 'Connect Required';
      case 'running':
        return 'Connected';
      case 'connected_auto':
        return 'Connected';
      case 'disconnected':
        return 'Disconnected';
      case 'error':
        return 'Error';
    }
  };

  // Get feature counts for a server
  const getFeatureCounts = (serverId: string) => {
    const features = serverFeatures[serverId] || [];
    return {
      tools: features.filter((f) => f.feature_type === 'tool').length,
      prompts: features.filter((f) => f.feature_type === 'prompt').length,
      resources: features.filter((f) => f.feature_type === 'resource').length,
      total: features.length,
    };
  };

  // Handle Enable button click - uses new ServerManager v2
  const handleEnableClick = async (server: ServerViewModel) => {
    const serverInputs = server.transport.metadata?.inputs ?? [];
    // If server has required inputs that are missing, show config modal
    if (serverInputs.some((i: InputDefinition) => i.required) && server.missing_required_inputs) {
      // Initialize with existing values
      const initialValues: Record<string, string> = {};
      serverInputs.forEach((input: InputDefinition) => {
        initialValues[input.id] = server.input_values[input.id] || '';
      });
      setConfigModal({
        open: true,
        server,
        inputValues: initialValues,
        enableOnSave: true, // This is from Enable flow
        envOverrides: { ...(server.env_overrides ?? {}) },
        argsAppend: [...(server.args_append ?? [])],
        extraHeaders: { ...(server.extra_headers ?? {}) },
        credentialProfileId: server.credential_profile_id ?? null,
      });
      return;
    }

    setActionLoading(`enable-${server.id}`);
    // Optimistically mark as enabled so runtime status events (Connecting/Error)
    // are reflected in the UI immediately instead of showing stale "Enable" button
    setInstalledServers((prev) =>
      prev.map((s) => (s.id === server.id ? { ...s, enabled: true } : s))
    );
    try {
      // Use new ServerManager v2 - handles connection + OAuth in backend
      await enableServerV2(server.id);

      // Expand server to show features after connection
      setTimeout(() => {
        setExpandedServers((prev) => new Set(prev).add(server.id));
        loadFeaturesForServer(server.id);
      }, 1000);
    } catch (e) {
      const msg = String(e);
      if (server.transport.type === 'http' && isDcrNotSupportedError(msg) && viewSpace) {
        setOauthClientModal({ spaceId: viewSpace.id, server, dcrUnsupported: true });
      } else {
        showToast(msg, 'error');
      }
    } finally {
      // Always refresh server list - the backend sets enabled=true in DB before
      // attempting connection, so we need to reflect that even on connection failure
      await loadData();
      setActionLoading(null);
    }
  };

  // Handle Disable button click - uses new ServerManager v2
  const handleDisableClick = async (server: ServerViewModel) => {
    setActionLoading(`disable-${server.id}`);
    try {
      // Use new ServerManager v2 - handles disconnect + disable in backend
      await disableServerV2(server.id);

      // Collapse and clear features
      setExpandedServers((prev) => {
        const next = new Set(prev);
        next.delete(server.id);
        return next;
      });
      setServerFeatures((prev) => {
        const next = { ...prev };
        delete next[server.id];
        return next;
      });

      await loadData();
    } catch (e) {
      const msg = String(e);
      if (server.transport.type === 'http' && isDcrNotSupportedError(msg) && viewSpace) {
        setOauthClientModal({ spaceId: viewSpace.id, server, dcrUnsupported: true });
      } else {
        showToast(msg, 'error');
      }
    } finally {
      setActionLoading(null);
    }
  };

  // Handle Configure button click (from overflow menu or pending_config state)
  const handleConfigureClick = (server: ServerViewModel) => {
    const serverInputs = server.transport.metadata?.inputs ?? [];
    const initialValues: Record<string, string> = {};
    serverInputs.forEach((input: InputDefinition) => {
      initialValues[input.id] = server.input_values[input.id] || '';
    });
    setConfigModal({
      open: true,
      server,
      inputValues: initialValues,
      enableOnSave: false, // Just configure, don't enable
      envOverrides: { ...(server.env_overrides ?? {}) },
      argsAppend: [...(server.args_append ?? [])],
      extraHeaders: { ...(server.extra_headers ?? {}) },
      credentialProfileId: server.credential_profile_id ?? null,
    });
  };

  const handleSaveConfig = async () => {
    if (!configModal.server) return;

    const server = configModal.server;
    const serverId = server.id;
    const shouldEnable = configModal.enableOnSave ?? false;

    setActionLoading(`config-${serverId}`);
    try {
      const { saveServerInputs } = await import('@/lib/api/registry');

      let profileIdToSave = configModal.credentialProfileId ?? null;
      let inputValuesToSave = { ...configModal.inputValues };

      // If user chose to save current manual inputs as a reusable credential profile,
      // only store non-empty values so blank optional fields never overwrite other servers.
      if (!profileIdToSave && saveAsNewProfile && newProfileName.trim()) {
        const nonEmptyValues = filterNonEmptyProfileValues(configModal.inputValues);
        if (Object.keys(nonEmptyValues).length === 0) {
          showToast('Enter at least one non-empty value before saving a profile', 'error');
          setActionLoading(null);
          return;
        }
        try {
          const newProfile = await createCredentialProfile(
            newProfileName.trim(),
            serverId,
            server.name,
            nonEmptyValues
          );
          profileIdToSave = newProfile.id;
          // Secrets now live in the central profile — do not duplicate them into per-install inputs.
          for (const key of newProfile.input_keys) {
            delete inputValuesToSave[key];
          }
        } catch (profileErr) {
          console.error('Failed to save reusable credential profile:', profileErr);
          showToast(`Failed to save credential profile (${profileErr})`, 'error');
          setActionLoading(null);
          return;
        }
      } else if (profileIdToSave) {
        const linked = availableProfiles.find((p) => p.id === profileIdToSave);
        if (linked) {
          for (const key of linked.input_keys) {
            delete inputValuesToSave[key];
          }
        }
      }

      // Strip empty strings from per-Space inputs so blank optional fields stay unset.
      inputValuesToSave = filterNonEmptyProfileValues(inputValuesToSave);

      // Save input values with env overrides, args, headers, and credential_profile_id.
      // Always send the values (even if empty) so that clearing them works.
      // Backend treats None as "keep existing", so we must send Some({}/[])
      // to actually clear fields the user removed.
      await saveServerInputs(
        serverId,
        inputValuesToSave,
        viewSpace?.id ?? '',
        configModal.envOverrides,
        configModal.argsAppend,
        configModal.extraHeaders,
        profileIdToSave
      );

      setConfigModal({
        open: false,
        server: null,
        inputValues: {},
        envOverrides: {},
        argsAppend: [],
        extraHeaders: {},
        credentialProfileId: null,
      });
      setPriorCredential(null);
      setSaveAsNewProfile(false);
      setNewProfileName('');

      // Only enable if requested (from Enable flow)
      if (shouldEnable && !server.enabled) {
        // Optimistically mark as enabled so runtime status events are reflected
        setInstalledServers((prev) =>
          prev.map((s) =>
            s.id === serverId ? { ...s, enabled: true, missing_required_inputs: false } : s
          )
        );
        // Use new ServerManager v2 to enable and connect
        await enableServerV2(serverId);

        setTimeout(() => {
          setExpandedServers((prev) => new Set(prev).add(serverId));
          loadFeaturesForServer(serverId);
        }, 1000);
      } else if (server.enabled) {
        // If already enabled, trigger reconnect with new config
        await retryConnectionV2(serverId);
      }

      showToast('Configuration saved', 'success');
    } catch (e) {
      const msg = String(e);
      if (server.transport.type === 'http' && isDcrNotSupportedError(msg) && viewSpace) {
        setOauthClientModal({ spaceId: viewSpace.id, server, dcrUnsupported: true });
      } else {
        showToast(msg, 'error');
      }
    } finally {
      // Always refresh server list to reflect DB state (enabled, config changes)
      // even if connection failed
      await loadData();
      setActionLoading(null);
    }
  };

  // Handle cancel on config modal - if from Enable flow, mark as pending_config
  const handleCancelConfig = async () => {
    if (configModal.enableOnSave && configModal.server && !configModal.server.enabled) {
      // User cancelled during Enable flow with missing inputs
      // Set the server to pending_config state by enabling but not connecting
      // Actually, we just close the modal - the UI already shows Configure button for missing inputs
    }
    setConfigModal({
      open: false,
      server: null,
      inputValues: {},
      envOverrides: {},
      argsAppend: [],
      extraHeaders: {},
      credentialProfileId: null,
    });
    setPriorCredential(null);
    setSaveAsNewProfile(false);
    setNewProfileName('');
  };

  // Check for reusable credentials from other spaces when config modal opens (Issue #227)
  useEffect(() => {
    if (!configModal.open || !configModal.server || !viewSpace?.id) {
      setPriorCredential(null);
      return;
    }

    const server = configModal.server;
    const serverInputs = server.transport.metadata?.inputs ?? [];
    if (serverInputs.length === 0) {
      setPriorCredential(null);
      return;
    }

    // Only look for prior credentials covering input fields that are currently empty
    const emptyInputIds = serverInputs
      .filter((input: InputDefinition) => !configModal.inputValues[input.id]?.trim())
      .map((input: InputDefinition) => input.id);

    if (emptyInputIds.length === 0) {
      setPriorCredential(null);
      return;
    }

    let active = true;
    findPriorCredential(viewSpace.id, server.id, emptyInputIds)
      .then((summary) => {
        if (!active) return;
        const hasOverlap =
          summary !== null && summary.available_keys.some((key) => emptyInputIds.includes(key));
        setPriorCredential(hasOverlap ? summary : null);
      })
      .catch((err) => {
        console.warn('[ServersPage] Failed to look for prior credentials:', err);
      });

    return () => {
      active = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [configModal.open, configModal.server?.id, viewSpace?.id]);

  // Handle clicking "Use" on prior credential nudge
  const handleUsePriorCredential = async () => {
    if (!priorCredential || !configModal.server) return;
    const serverInputs = configModal.server.transport.metadata?.inputs ?? [];
    const declaredInputIds = serverInputs.map((input: InputDefinition) => input.id);
    const emptyInputIds = declaredInputIds.filter((id) => !configModal.inputValues[id]?.trim());
    if (emptyInputIds.length === 0) {
      setPriorCredential(null);
      return;
    }

    try {
      const priorValues = await getPriorCredentialValues(
        priorCredential.source_space_id,
        configModal.server.id,
        emptyInputIds
      );
      const nextValues = fillEmptyCredentialValues(
        configModal.inputValues,
        priorValues,
        declaredInputIds
      );
      const filledCount = emptyInputIds.filter((id) => Boolean(nextValues[id]?.trim())).length;

      setConfigModal((prev) => ({
        ...prev,
        inputValues: fillEmptyCredentialValues(prev.inputValues, priorValues, declaredInputIds),
      }));
      setPriorCredential(null);

      if (filledCount > 0) {
        showToast(
          `Applied credentials from Space "${priorCredential.source_space_name}"`,
          'success'
        );
      }
    } catch (err) {
      showToast(`Failed to reuse credential: ${err}`, 'error');
    }
  };

  // Cancel OAuth flow - uses new ServerManager v2
  const handleCancelOAuth = async (serverId: string) => {
    try {
      await cancelAuthV2(serverId);
    } catch (e) {
      console.warn('[ServersPage] Cancel OAuth failed:', e);
    }
  };

  // Start OAuth flow (Connect button) - uses new ServerManager v2
  const handleConnect = async (server: ServerViewModel) => {
    setActionLoading(`connect-${server.id}`);
    try {
      await startAuthV2(server.id);
    } catch (e) {
      const msg = String(e);
      if (server.transport.type === 'http' && isDcrNotSupportedError(msg) && viewSpace) {
        setOauthClientModal({ spaceId: viewSpace.id, server, dcrUnsupported: true });
      } else {
        showToast(msg, 'error');
      }
    } finally {
      setActionLoading(null);
    }
  };

  // Retry connection - uses new ServerManager v2
  const handleRetry = async (server: ServerViewModel) => {
    setActionLoading(`retry-${server.id}`);
    try {
      await retryConnectionV2(server.id);
    } catch (e) {
      const msg = String(e);
      if (server.transport.type === 'http' && isDcrNotSupportedError(msg) && viewSpace) {
        setOauthClientModal({ spaceId: viewSpace.id, server, dcrUnsupported: true });
      } else {
        showToast(msg, 'error');
      }
    } finally {
      setActionLoading(null);
    }
  };

  const handleUninstall = async (server: ServerViewModel) => {
    const { getUninstallLabel } = await import('@/components/SourceBadge');
    const actionLabel = getUninstallLabel(server.installation_source);

    setActionLoading(`uninstall-${server.id}`);
    try {
      const { uninstallServer } = await import('@/lib/api/registry');
      const { disconnectServer } = await import('@/lib/api/gateway');

      if (gatewayRunning && server.enabled && viewSpace) {
        try {
          await disconnectServer(server.id, viewSpace.id);
        } catch (e) {
          console.warn(`[ServersPage] Failed to disconnect server from gateway:`, e);
        }
      }

      // ServerAppService handles source-aware cleanup automatically:
      // - UserConfig: removes from JSON file + DB
      // - Registry/ManualEntry: just removes from DB
      await uninstallServer(server.id, viewSpace?.id ?? '');
      await loadData();
      showToast(`${server.name} ${actionLabel.toLowerCase()}ed`, 'success');
    } catch (e) {
      const msg = String(e);
      if (server.transport.type === 'http' && isDcrNotSupportedError(msg) && viewSpace) {
        setOauthClientModal({ spaceId: viewSpace.id, server, dcrUnsupported: true });
      } else {
        showToast(msg, 'error');
      }
    } finally {
      setActionLoading(null);
    }
  };

  const handleCustomizeForSpace = async (server: ServerViewModel) => {
    if (!viewSpace) return;
    setActionLoading(`customize-${server.id}`);
    try {
      const { detachServerToSpaceConfig } = await import('@/lib/api/privateLibrary');
      await detachServerToSpaceConfig(viewSpace.id, server.id);
      await loadData();
      showToast(
        `${server.name} detached to this Space's config file (future library updates will not overwrite it)`,
        'info'
      );
    } catch (e) {
      const msg = String(e);
      if (server.transport.type === 'http' && isDcrNotSupportedError(msg) && viewSpace) {
        setOauthClientModal({ spaceId: viewSpace.id, server, dcrUnsupported: true });
      } else {
        showToast(msg, 'error');
      }
    } finally {
      setActionLoading(null);
    }
  };

  const handlePromoteToLibrary = async (server: ServerViewModel) => {
    if (!viewSpace) return;
    setActionLoading(`promote-${server.id}`);
    try {
      const { importSpaceCustomServer } = await import('@/lib/api/privateLibrary');
      const definition: ServerDefinition = {
        id: server.id,
        name: server.name,
        description: server.description,
        alias: server.alias,
        auth: server.auth,
        icon: server.icon,
        transport: server.transport,
        categories: server.categories?.length ? server.categories : ['private'],
        publisher: server.publisher,
        source: { type: 'PrivateLibrary' },
        hosting_type: server.hosting_type,
      };
      await importSpaceCustomServer({
        spaceId: viewSpace.id,
        originalServerId: server.id,
        definition,
        linkSpace: true,
        propagate: false,
      });
      await loadData();
      showToast(`${server.name} saved to My Library and linked to this Space`, 'success');
    } catch (e) {
      const msg = String(e);
      if (server.transport.type === 'http' && isDcrNotSupportedError(msg) && viewSpace) {
        setOauthClientModal({ spaceId: viewSpace.id, server, dcrUnsupported: true });
      } else {
        showToast(msg, 'error');
      }
    } finally {
      setActionLoading(null);
    }
  };

  const handleStartGateway = async () => {
    try {
      const outcome = await gatewayControl.start();
      if (outcome.status === 'cancelled') return;
      setGatewayRunning(true);
      setGatewayUrl(outcome.url);
      if (outcome.fellBackToDynamic) {
        showToast(
          `Preferred port was in use — gateway is now on :${outcome.port}. Update IDE configs.`,
          'info'
        );
      }

      // Auto-connect all enabled servers
      try {
        const { connectAllEnabledServers } = await import('@/lib/api/gateway');
        await connectAllEnabledServers();
      } catch (e) {
        console.warn('[ServersPage] Failed to auto-connect servers:', e);
      }

      await loadData();
    } catch (e) {
      showToast(String(e), 'error');
    }
  };

  // Disconnect a server (with optional logout) - old gateway method
  const handleDisconnect = async (server: ServerViewModel, logout: boolean = false) => {
    if (!viewSpace) return;

    setActionLoading(`disconnect-${server.id}`);
    try {
      const { disconnectServer } = await import('@/lib/api/gateway');
      await disconnectServer(server.id, viewSpace.id, logout);
      await loadData();
      // Clear features when disconnecting
      setServerFeatures((prev) => {
        const next = { ...prev };
        delete next[server.id];
        return next;
      });
      if (logout) {
        showToast(`${server.name} disconnected and logged out`, 'info');
      }
    } catch (e) {
      const msg = String(e);
      if (server.transport.type === 'http' && isDcrNotSupportedError(msg) && viewSpace) {
        setOauthClientModal({ spaceId: viewSpace.id, server, dcrUnsupported: true });
      } else {
        showToast(msg, 'error');
      }
    } finally {
      setActionLoading(null);
    }
  };

  // Refresh server - Quick reconnect with EXISTING credentials
  // If succeeds → connected, if fails → shows Connect button
  const handleRefresh = async (server: ServerViewModel) => {
    setActionLoading(`refresh-${server.id}`);
    try {
      await retryConnectionV2(server.id);
      await loadData();
    } catch (e) {
      const msg = String(e);
      if (server.transport.type === 'http' && isDcrNotSupportedError(msg) && viewSpace) {
        setOauthClientModal({ spaceId: viewSpace.id, server, dcrUnsupported: true });
      } else {
        showToast(msg, 'error');
      }
    } finally {
      setActionLoading(null);
    }
  };

  // Reconnect server - Logout + auto-start OAuth (for OAuth servers)
  // For non-OAuth servers, just does a fresh connection
  const handleReconnect = async (server: ServerViewModel) => {
    setActionLoading(`reconnect-${server.id}`);
    try {
      // OAuth is detected at runtime - check if server has oauth_connected or auth type
      const isOAuthServer = server.auth?.type === 'oauth' || server.oauth_connected;

      if (isOAuthServer) {
        // Clear tokens first
        const { logoutServer } = await import('@/lib/api/serverManager');
        await logoutServer(viewSpace?.id ?? '', server.id);
        await loadData();
        // Auto-start OAuth flow (opens browser)
        await startAuthV2(server.id);
      } else {
        // Non-OAuth: just retry
        await retryConnectionV2(server.id);
        await loadData();
      }
    } catch (e) {
      const msg = String(e);
      if (server.transport.type === 'http' && isDcrNotSupportedError(msg) && viewSpace) {
        setOauthClientModal({ spaceId: viewSpace.id, server, dcrUnsupported: true });
      } else {
        showToast(msg, 'error');
      }
    } finally {
      setActionLoading(null);
    }
  };

  if (isLoading && installedServers.length === 0) {
    return (
      <div className="flex h-64 items-center justify-center">
        <div className="h-8 w-8 animate-spin rounded-full border-2 border-[rgb(var(--primary))] border-t-transparent" />
      </div>
    );
  }

  return (
    <div className="space-y-6" data-testid="servers-page">
      {gatewayControl.ConfirmDialogElement}
      <PageHeader
        title="Tools"
        titleTestId="servers-title"
        subtitle="MCP servers installed in this Space — each one provides tools your AI apps can use through the gateway."
        actions={
          viewSpace && (
            <button
              onClick={() => setEditConfigSpace({ id: viewSpace.id, name: viewSpace.name })}
              className="flex items-center gap-2 rounded-lg border border-[rgb(var(--border))] bg-[rgb(var(--surface-elevated))] px-4 py-2.5 text-sm font-medium shadow-sm transition-all hover:border-[rgb(var(--border-subtle))] hover:bg-[rgb(var(--surface-hover))] hover:shadow"
            >
              <FileJson className="h-4 w-4 text-[rgb(var(--primary))]" />
              Add Custom Server
            </button>
          )
        }
      />

      {/* Gateway status — compact strip; the full surface lives on Home. */}
      <div
        className={`relative flex flex-wrap items-center justify-between gap-2 overflow-hidden rounded-lg border px-3 py-2 ${
          gatewayRunning
            ? 'border-[rgb(var(--border-subtle))] bg-[rgb(var(--surface))]'
            : 'border-[rgb(var(--warning))]/30 bg-[rgb(var(--warning))]/10'
        }`}
      >
        <span
          aria-hidden
          className={`absolute inset-y-0 left-0 w-1 ${
            gatewayRunning ? 'bg-emerald-500' : 'bg-amber-500'
          }`}
        />
        <div className="flex min-w-0 flex-wrap items-center gap-2.5 pl-2 text-sm">
          <span
            className={`h-2 w-2 flex-shrink-0 rounded-full ${
              gatewayRunning ? 'animate-pulse bg-[rgb(var(--success))]' : 'bg-[rgb(var(--warning))]'
            }`}
          />
          <span className="font-medium">
            {gatewayRunning ? 'Gateway running' : 'Gateway stopped'}
          </span>
          {gatewayRunning && (
            <code className="truncate rounded bg-[rgb(var(--surface-dim))] px-2 py-0.5 text-xs text-[rgb(var(--primary))]">
              {gatewayUrl}
            </code>
          )}
        </div>
        {!gatewayRunning && (
          <button
            onClick={handleStartGateway}
            className="rounded-lg bg-[rgb(var(--primary))] px-3 py-1.5 text-sm text-[rgb(var(--primary-foreground))] transition-colors hover:bg-[rgb(var(--primary-hover))]"
          >
            Start Gateway
          </button>
        )}
      </div>

      {/* Server List */}
      {installedServers.length === 0 ? (
        <div className="flex flex-col items-center rounded-xl border border-dashed border-[rgb(var(--border))] bg-[rgb(var(--surface))] px-6 py-12 text-center">
          <span className="flex h-12 w-12 items-center justify-center rounded-xl bg-[rgb(var(--primary))]/10 text-[rgb(var(--primary))]">
            <Compass className="h-6 w-6" />
          </span>
          <p className="mt-4 text-base font-semibold">No tools in this Space yet</p>
          <p className="mt-1 max-w-sm text-sm text-[rgb(var(--muted))]">
            Install an MCP server from the registry and its tools become available to every
            connected AI app.
          </p>
          <button
            onClick={() => navigateTo('registry')}
            className="mt-5 inline-flex items-center gap-2 rounded-lg bg-[rgb(var(--primary))] px-5 py-2.5 text-sm font-medium text-[rgb(var(--primary-foreground))] shadow-sm transition-all hover:bg-[rgb(var(--primary-hover))] hover:shadow"
            data-testid="discover-servers-btn"
          >
            Browse Discover
            <ArrowRight className="h-4 w-4" />
          </button>
        </div>
      ) : (
        <div className="space-y-3">
          <div className="flex items-center justify-end gap-2">
            <label
              htmlFor="tools-sort"
              className="flex items-center gap-2 text-sm text-[rgb(var(--muted))]"
            >
              <ArrowDownAZ className="h-4 w-4" />
              Sort
            </label>
            <select
              id="tools-sort"
              value={toolsSort}
              onChange={(event) => handleToolsSortChange(event.target.value as ToolsSort)}
              className="rounded-lg border border-[rgb(var(--border-subtle))] bg-[rgb(var(--surface-hover))] px-3 py-1.5 text-sm focus:outline-none focus:ring-2 focus:ring-[rgb(var(--primary))]/50"
              data-testid="tools-sort"
            >
              <option value="recent">Recently added</option>
              <option value="name">Name (A–Z)</option>
              <option value="active-first">Active first</option>
              <option value="inactive-first">Inactive first</option>
            </select>
          </div>
          {sortedServers.map((server) => {
            const serverAction = getServerAction(server);
            const displayStatus = getDisplayStatus(server);
            const enableLoading = actionLoading === `enable-${server.id}`;
            const disableLoading = actionLoading === `disable-${server.id}`;
            const configLoading = actionLoading === `config-${server.id}`;
            const connectLoading = actionLoading === `connect-${server.id}`;
            const retryLoading = actionLoading === `retry-${server.id}`;
            const isExpanded = expandedServers.has(server.id);
            const isLoadingServerFeatures = loadingFeatures.has(server.id);
            const features = serverFeatures[server.id] || [];
            const counts = getFeatureCounts(server.id);
            const isConnected = serverAction === 'running' || serverAction === 'connected_auto';
            const isAuthenticating = serverAction === 'authenticating';
            const runtimeMessage = serverStatuses[server.id]?.message;
            const effectiveErrorMessage =
              server.id in serverStatuses ? runtimeMessage : server.last_error;
            const customOAuthClient = oauthClients?.[server.id]?.userConfigured
              ? oauthClients[server.id]
              : null;
            const dcrUnsupported =
              server.transport.type === 'http' && isDcrNotSupportedError(effectiveErrorMessage);

            return (
              <div
                key={server.id}
                className="rounded-xl border border-[rgb(var(--border-subtle))] bg-[rgb(var(--card))] shadow-sm transition-all"
                data-testid={`installed-server-${server.id}`}
              >
                {/* Server Header */}
                <div className="p-4">
                  <div className="flex items-center justify-between">
                    <div
                      className={`flex items-center gap-4 ${!server.enabled ? 'opacity-60' : ''}`}
                    >
                      {/* Expand/Collapse button for connected servers */}
                      {isConnected && (
                        <button
                          onClick={() => toggleExpanded(server.id)}
                          className="rounded p-1 transition-colors hover:bg-[rgb(var(--surface-hover))]"
                          data-testid={`expand-server-${server.id}`}
                        >
                          {isExpanded ? (
                            <ChevronDown className="h-5 w-5 text-[rgb(var(--muted))]" />
                          ) : (
                            <ChevronRight className="h-5 w-5 text-[rgb(var(--muted))]" />
                          )}
                        </button>
                      )}

                      <div className="flex items-center justify-center text-3xl">
                        <ServerIcon icon={server.icon} className="h-8 w-8 object-contain" />
                      </div>
                      <div>
                        <div className="font-medium">{server.name}</div>
                        <div className="max-w-md truncate text-sm text-[rgb(var(--muted))]">
                          {server.description}
                        </div>
                        <div className="mt-2 flex flex-wrap items-center gap-2">
                          {/* State Badge */}
                          <span
                            className={`inline-flex items-center gap-1.5 rounded-md px-2 py-0.5 text-xs font-medium ${
                              serverAction === 'running' || serverAction === 'connected_auto'
                                ? 'bg-[rgb(var(--success))]/15 text-[rgb(var(--success))]'
                                : serverAction === 'error'
                                  ? 'bg-[rgb(var(--error))]/15 text-[rgb(var(--error))]'
                                  : serverAction === 'configure' || serverAction === 'auth_required'
                                    ? 'bg-[rgb(var(--warning))]/15 text-[rgb(var(--warning))]'
                                    : serverAction === 'connecting' ||
                                        serverAction === 'authenticating'
                                      ? 'bg-blue-500/15 text-blue-600 dark:text-blue-400'
                                      : 'bg-[rgb(var(--muted))]/10 text-[rgb(var(--muted))]'
                            }`}
                          >
                            {serverAction === 'connecting' || serverAction === 'authenticating' ? (
                              <Loader2 className="h-3 w-3 animate-spin" />
                            ) : (
                              <span
                                className={`h-1.5 w-1.5 rounded-full ${
                                  serverAction === 'running' || serverAction === 'connected_auto'
                                    ? 'bg-[rgb(var(--success))]'
                                    : serverAction === 'error'
                                      ? 'bg-[rgb(var(--error))]'
                                      : serverAction === 'configure' ||
                                          serverAction === 'auth_required'
                                        ? 'bg-[rgb(var(--warning))]'
                                        : 'bg-[rgb(var(--muted))]'
                                }`}
                              />
                            )}
                            {displayStatus}
                          </span>

                          {/* Feature counts for connected servers */}
                          {isConnected && counts.total > 0 && (
                            <>
                              {counts.tools > 0 && (
                                <span className="inline-flex items-center gap-1 rounded-md bg-purple-500/15 px-2 py-0.5 text-xs text-purple-600 dark:text-purple-400">
                                  <Wrench className="h-3 w-3" />
                                  {counts.tools} tools
                                </span>
                              )}
                              {counts.prompts > 0 && (
                                <span className="inline-flex items-center gap-1 rounded-md bg-blue-500/15 px-2 py-0.5 text-xs text-blue-600 dark:text-blue-400">
                                  <MessageSquare className="h-3 w-3" />
                                  {counts.prompts} prompts
                                </span>
                              )}
                              {counts.resources > 0 && (
                                <span className="inline-flex items-center gap-1 rounded-md bg-green-500/15 px-2 py-0.5 text-xs text-green-600 dark:text-green-400">
                                  <FileText className="h-3 w-3" />
                                  {counts.resources} resources
                                </span>
                              )}
                            </>
                          )}

                          {/* Auth Type Badge */}
                          {server.auth && server.auth.type !== 'none' && (
                            <span className="rounded-md bg-[rgb(var(--surface-hover))] px-2 py-0.5 text-xs text-[rgb(var(--muted))]">
                              {server.auth.type === 'oauth'
                                ? '🔐 OAuth'
                                : server.auth.type === 'api_key'
                                  ? '🔑 API Key'
                                  : server.auth.type === 'optional_api_key'
                                    ? '🔑 API Key (Optional)'
                                    : server.auth.type === 'basic'
                                      ? '🔑 Username & Password'
                                      : 'Auth Required'}
                            </span>
                          )}

                          {/* Pre-registered OAuth client indicator */}
                          {customOAuthClient && viewSpace && (
                            <button
                              type="button"
                              onClick={() =>
                                setOauthClientModal({ spaceId: viewSpace.id, server })
                              }
                              className="inline-flex items-center gap-1 rounded-md bg-[rgb(var(--primary))]/15 px-2 py-0.5 text-xs font-medium text-[rgb(var(--primary))] transition-colors hover:bg-[rgb(var(--primary))]/25"
                              title="Edit pre-registered OAuth client credentials"
                              data-testid={`custom-oauth-badge-${server.id}`}
                            >
                              <KeyRound className="h-3 w-3" />
                              Custom OAuth
                            </button>
                          )}

                          <span className="text-xs text-[rgb(var(--muted))]">
                            {server.transport.type}
                          </span>

                          {/* Installation Source Badge */}
                          <SourceBadge source={server.installation_source} />
                        </div>

                        {/* Show runtime message inline (from ServerManager events) */}
                        {isAuthenticating && (
                          <div className="mt-2 flex items-center gap-2 rounded-lg bg-blue-500/10 px-3 py-2 text-xs text-blue-600 dark:text-blue-400">
                            <Clock className="h-3 w-3" />
                            <span>{runtimeMessage || 'Waiting for browser authorization...'}</span>
                          </div>
                        )}

                        {/* Surface rejected OAuth credentials / auth_required runtime errors */}
                        {serverAction === 'auth_required' && effectiveErrorMessage && (
                          <div
                            className="mt-2 flex flex-wrap items-center gap-2 rounded-lg bg-[rgb(var(--warning))]/10 px-3 py-2 text-xs text-[rgb(var(--warning))]"
                            data-testid={`auth-required-error-${server.id}`}
                          >
                            <span className="font-medium">{effectiveErrorMessage}</span>
                            {server.transport.type === 'http' && viewSpace && (
                              <>
                                <span className="text-[rgb(var(--muted))]">·</span>
                                <button
                                  type="button"
                                  onClick={() =>
                                    setOauthClientModal({
                                      spaceId: viewSpace.id,
                                      server,
                                      dcrUnsupported,
                                    })
                                  }
                                  className="inline-flex cursor-pointer items-center gap-1 rounded bg-[rgb(var(--primary))] px-2 py-0.5 font-medium text-[rgb(var(--primary-foreground))] transition-colors hover:bg-[rgb(var(--primary-hover))]"
                                  data-testid={`auth-required-oauth-client-btn-${server.id}`}
                                >
                                  <KeyRound className="h-3 w-3" />
                                  OAuth Client
                                </button>
                              </>
                            )}
                          </div>
                        )}

                        {/* Show error indicator if in error state */}
                        {serverAction === 'error' && (
                          <div className="mt-2 flex flex-wrap items-center gap-2 rounded-lg bg-[rgb(var(--error))]/10 px-3 py-2 text-xs text-[rgb(var(--error))]">
                            <span className="font-medium">
                              {dcrUnsupported
                                ? 'Requires pre-registered OAuth client'
                                : 'Connection error'}
                            </span>
                            {dcrUnsupported && viewSpace && (
                              <>
                                <span className="text-[rgb(var(--muted))]">·</span>
                                <button
                                  type="button"
                                  onClick={() =>
                                    setOauthClientModal({
                                      spaceId: viewSpace.id,
                                      server,
                                      dcrUnsupported: true,
                                    })
                                  }
                                  className="inline-flex cursor-pointer items-center gap-1 rounded bg-[rgb(var(--primary))] px-2 py-0.5 font-medium text-[rgb(var(--primary-foreground))] transition-colors hover:bg-[rgb(var(--primary-hover))]"
                                  data-testid={`configure-oauth-client-btn-${server.id}`}
                                >
                                  <KeyRound className="h-3 w-3" />
                                  Configure OAuth Client
                                </button>
                              </>
                            )}
                            <span className="text-[rgb(var(--muted))]">·</span>
                            <button
                              onClick={() =>
                                setLogViewerServer({ id: server.id, name: server.name })
                              }
                              className="cursor-pointer text-[rgb(var(--muted))] underline transition-colors hover:text-[rgb(var(--foreground))]"
                            >
                              View logs for details
                            </button>
                          </div>
                        )}
                      </div>
                    </div>

                    {/* Actions - horizontal row with primary and secondary actions */}
                    <div className="flex items-center gap-2">
                      {/* Primary action button */}
                      {serverAction === 'enable' && (
                        <button
                          onClick={() => handleEnableClick(server)}
                          disabled={enableLoading}
                          className="rounded-lg bg-[rgb(var(--success))] px-4 py-2 text-sm font-medium text-white shadow-sm transition-colors hover:bg-[rgb(var(--success))]/80 disabled:opacity-50"
                          data-testid={`enable-server-${server.id}`}
                        >
                          {enableLoading ? 'Enabling...' : 'Enable'}
                        </button>
                      )}

                      {serverAction === 'configure' && (
                        <button
                          onClick={() => handleConfigureClick(server)}
                          disabled={configLoading}
                          className="rounded-lg bg-[rgb(var(--warning))] px-4 py-2 text-sm font-medium text-white shadow-sm transition-colors hover:bg-[rgb(var(--warning))]/80 disabled:opacity-50"
                        >
                          {configLoading ? 'Saving...' : 'Configure'}
                        </button>
                      )}

                      {/* Connecting state - show spinner */}
                      {serverAction === 'connecting' && (
                        <button
                          disabled
                          className="flex cursor-not-allowed items-center gap-2 rounded-lg bg-[rgb(var(--surface-elevated))] px-4 py-2 text-sm text-[rgb(var(--muted))]"
                        >
                          <Loader2 className="h-4 w-4 animate-spin" />
                          Connecting...
                        </button>
                      )}

                      {/* Authenticating state - show cancel button */}
                      {serverAction === 'authenticating' && (
                        <>
                          <button
                            disabled
                            className="flex cursor-not-allowed items-center gap-2 rounded-lg bg-[rgb(var(--warning))] px-4 py-2 text-sm text-white"
                          >
                            <Loader2 className="h-4 w-4 animate-spin" />
                            Authenticating...
                          </button>
                          <button
                            onClick={() => handleCancelOAuth(server.id)}
                            className="rounded-lg border border-[rgb(var(--border))] px-4 py-2 text-sm text-[rgb(var(--muted))] transition-colors hover:bg-[rgb(var(--surface-hover))]"
                          >
                            Cancel
                          </button>
                        </>
                      )}

                      {/* Auth Required state - show Connect/Reconnect button */}
                      {serverAction === 'auth_required' && gatewayRunning && (
                        <button
                          onClick={() => handleConnect(server)}
                          disabled={connectLoading}
                          className="rounded-lg bg-[rgb(var(--success))] px-4 py-2 text-sm font-medium text-white shadow-sm transition-colors hover:bg-[rgb(var(--success))]/80 disabled:opacity-50"
                        >
                          {connectLoading
                            ? 'Connecting...'
                            : hasConnectedBefore(server.id)
                              ? 'Reconnect'
                              : 'Connect'}
                        </button>
                      )}

                      {/* Running state - show Disconnect button */}
                      {serverAction === 'running' && (
                        <button
                          onClick={() => handleDisconnect(server, false)}
                          disabled={actionLoading === `disconnect-${server.id}`}
                          className="rounded-lg border border-[rgb(var(--border))] px-4 py-2 text-sm text-[rgb(var(--muted))] transition-colors hover:bg-[rgb(var(--surface-hover))] disabled:opacity-50"
                          title="Disconnect (keep credentials)"
                        >
                          {actionLoading === `disconnect-${server.id}` ? '...' : 'Disconnect'}
                        </button>
                      )}

                      {serverAction === 'disconnected' && gatewayRunning && (
                        <button
                          onClick={() => handleRetry(server)}
                          disabled={retryLoading}
                          className="rounded-lg bg-[rgb(var(--success))] px-4 py-2 text-sm font-medium text-white shadow-sm transition-colors hover:bg-[rgb(var(--success))]/80 disabled:opacity-50"
                        >
                          {retryLoading ? 'Connecting...' : 'Connect'}
                        </button>
                      )}

                      {serverAction === 'error' && gatewayRunning && (
                        <button
                          onClick={() => handleRetry(server)}
                          disabled={retryLoading}
                          className="rounded-lg bg-[rgb(var(--error))] px-4 py-2 text-sm font-medium text-white shadow-sm transition-colors hover:bg-[rgb(var(--error))]/80 disabled:opacity-50"
                        >
                          {retryLoading
                            ? 'Retrying...'
                            : hasConnectedBefore(server.id)
                              ? 'Reconnect'
                              : 'Retry'}
                        </button>
                      )}

                      {/* Disable button - shown when an enabled server is connected,
                          running, or sitting disconnected (so it can still be turned off
                          without first reconnecting) */}
                      {server.enabled &&
                        (serverAction === 'running' ||
                          serverAction === 'connected_auto' ||
                          serverAction === 'disconnected') && (
                          <button
                            onClick={() => handleDisableClick(server)}
                            disabled={disableLoading}
                            className="rounded-lg border border-[rgb(var(--border))] px-4 py-2 text-sm text-[rgb(var(--muted))] transition-colors hover:bg-[rgb(var(--surface-hover))] disabled:opacity-50"
                            data-testid={`disable-server-${server.id}`}
                          >
                            {disableLoading ? '...' : 'Disable'}
                          </button>
                        )}

                      {/* Overflow menu with secondary actions */}
                      <ServerActionMenu
                        serverId={server.id}
                        serverName={server.name}
                        hasInputs={(server.transport.metadata?.inputs ?? []).length > 0}
                        isHttp={server.transport.type === 'http'}
                        isOAuth={
                          // OAuth is detected at runtime, not always in definition
                          server.auth?.type === 'oauth' ||
                          server.oauth_connected ||
                          serverAction === 'auth_required' ||
                          Boolean(customOAuthClient)
                        }
                        isEnabled={server.enabled}
                        isConnected={
                          serverAction === 'running' || serverAction === 'connected_auto'
                        }
                        onConfigure={() => handleConfigureClick(server)}
                        onConfigureOAuthClient={
                          viewSpace
                            ? () => setOauthClientModal({ spaceId: viewSpace.id, server })
                            : undefined
                        }
                        onRefresh={() => handleRefresh(server)}
                        onReconnect={() => handleReconnect(server)}
                        onViewLogs={() => setLogViewerServer({ id: server.id, name: server.name })}
                        onViewDefinition={() =>
                          setDefinitionServer({ id: server.id, name: server.name })
                        }
                        onCustomizeForSpace={
                          server.installation_source?.type === 'private_library' ||
                          server.installation_source?.type === 'registry'
                            ? () => handleCustomizeForSpace(server)
                            : undefined
                        }
                        onPromoteToLibrary={
                          server.installation_source?.type === 'user_config'
                            ? () => handlePromoteToLibrary(server)
                            : undefined
                        }
                        onUninstall={() => handleUninstall(server)}
                      />
                    </div>
                  </div>
                </div>

                {/* Expanded Features Section */}
                {isExpanded && isConnected && (
                  <div className="border-t border-[rgb(var(--border-subtle))] bg-[rgb(var(--surface-dim))]">
                    {isLoadingServerFeatures ? (
                      <div className="flex items-center justify-center py-8">
                        <Loader2 className="h-6 w-6 animate-spin text-[rgb(var(--primary))]" />
                        <span className="ml-2 text-sm text-[rgb(var(--muted))]">
                          Loading features...
                        </span>
                      </div>
                    ) : features.length === 0 ? (
                      <div className="py-8 text-center text-[rgb(var(--muted))]">
                        <p className="text-sm">No features discovered yet</p>
                        <p className="mt-1 text-xs">
                          Features will appear after the server initializes
                        </p>
                        <button
                          onClick={() => loadFeaturesForServer(server.id)}
                          className="mt-3 rounded bg-[rgb(var(--surface-hover))] px-3 py-1 text-xs transition-colors hover:bg-[rgb(var(--surface-active))]"
                        >
                          Refresh
                        </button>
                      </div>
                    ) : (
                      <div className="space-y-4 p-4">
                        {/* Tools */}
                        {features.filter((f) => f.feature_type === 'tool').length > 0 && (
                          <div>
                            <h4 className="mb-2 flex items-center gap-2 text-sm font-medium">
                              <Wrench className="h-4 w-4 text-purple-500" />
                              Tools ({features.filter((f) => f.feature_type === 'tool').length})
                            </h4>
                            <div className="grid grid-cols-1 gap-2 md:grid-cols-2 lg:grid-cols-3">
                              {features
                                .filter((f) => f.feature_type === 'tool')
                                .map((feature) => (
                                  <div
                                    key={feature.id}
                                    className="rounded-lg border border-[rgb(var(--border-subtle))] bg-[rgb(var(--card))] p-3"
                                  >
                                    <div className="text-sm font-medium">
                                      {feature.display_name || feature.feature_name}
                                    </div>
                                    {feature.description && (
                                      <p className="mt-1 line-clamp-2 text-xs text-[rgb(var(--muted))]">
                                        {feature.description}
                                      </p>
                                    )}
                                  </div>
                                ))}
                            </div>
                          </div>
                        )}

                        {/* Prompts */}
                        {features.filter((f) => f.feature_type === 'prompt').length > 0 && (
                          <div>
                            <h4 className="mb-2 flex items-center gap-2 text-sm font-medium">
                              <MessageSquare className="h-4 w-4 text-blue-500" />
                              Prompts ({features.filter((f) => f.feature_type === 'prompt').length})
                            </h4>
                            <div className="grid grid-cols-1 gap-2 md:grid-cols-2 lg:grid-cols-3">
                              {features
                                .filter((f) => f.feature_type === 'prompt')
                                .map((feature) => (
                                  <div
                                    key={feature.id}
                                    className="rounded-lg border border-[rgb(var(--border-subtle))] bg-[rgb(var(--card))] p-3"
                                  >
                                    <div className="text-sm font-medium">
                                      {feature.display_name || feature.feature_name}
                                    </div>
                                    {feature.description && (
                                      <p className="mt-1 line-clamp-2 text-xs text-[rgb(var(--muted))]">
                                        {feature.description}
                                      </p>
                                    )}
                                  </div>
                                ))}
                            </div>
                          </div>
                        )}

                        {/* Resources */}
                        {features.filter((f) => f.feature_type === 'resource').length > 0 && (
                          <div>
                            <h4 className="mb-2 flex items-center gap-2 text-sm font-medium">
                              <FileText className="h-4 w-4 text-green-500" />
                              Resources (
                              {features.filter((f) => f.feature_type === 'resource').length})
                            </h4>
                            <div className="grid grid-cols-1 gap-2 md:grid-cols-2 lg:grid-cols-3">
                              {features
                                .filter((f) => f.feature_type === 'resource')
                                .map((feature) => (
                                  <div
                                    key={feature.id}
                                    className="rounded-lg border border-[rgb(var(--border-subtle))] bg-[rgb(var(--card))] p-3"
                                  >
                                    <div className="text-sm font-medium">
                                      {feature.display_name || feature.feature_name}
                                    </div>
                                    {feature.description && (
                                      <p className="mt-1 line-clamp-2 text-xs text-[rgb(var(--muted))]">
                                        {feature.description}
                                      </p>
                                    )}
                                  </div>
                                ))}
                            </div>
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}

      {/* Configuration Modal */}
      {configModal.open && configModal.server && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4 backdrop-blur-sm"
          data-testid="config-modal-overlay"
        >
          <div
            className="dropdown-menu animate-in fade-in scale-in flex max-h-[85vh] w-full max-w-md flex-col overflow-hidden duration-150"
            data-testid="config-modal"
          >
            <div className="px-6 pb-4 pt-6">
              <h3
                className="mb-2 text-lg font-semibold text-[rgb(var(--foreground))]"
                data-testid="config-modal-title"
              >
                Configure {configModal.server.name}
              </h3>
              <p className="text-sm text-[rgb(var(--muted))]">
                {(configModal.server.auth && 'instructions' in configModal.server.auth
                  ? configModal.server.auth.instructions
                  : null) || 'Enter the required configuration to enable this server.'}
              </p>
            </div>

            {/* Scrollable body — the footer below stays pinned (#163) */}
            <div className="flex-1 space-y-4 overflow-y-auto px-6 pb-4">
              {/* Prior Credential Reuse Nudge (Issue #227) */}
              {priorCredential &&
                priorCredential.available_keys.some(
                  (key) => !profileManagedKeys.has(key) && !configModal.inputValues[key]?.trim()
                ) && (
                  <div
                    className="flex items-center justify-between gap-3 rounded-lg border border-[rgb(var(--primary))]/30 bg-[rgb(var(--primary))]/10 p-3 text-sm text-[rgb(var(--foreground))]"
                    data-testid="prior-credential-nudge"
                  >
                    <div className="flex min-w-0 items-center gap-2.5">
                      <Key className="h-4 w-4 shrink-0 text-[rgb(var(--primary))]" />
                      <span className="truncate">
                        You have credentials in{' '}
                        <strong>Space "{priorCredential.source_space_name}"</strong>. Use the same?
                      </span>
                    </div>
                    <div className="flex shrink-0 items-center gap-2">
                      <button
                        type="button"
                        onClick={handleUsePriorCredential}
                        className="btn btn-sm btn-primary"
                        data-testid="prior-credential-use-btn"
                      >
                        Use
                      </button>
                      <button
                        type="button"
                        onClick={() => setPriorCredential(null)}
                        className="btn btn-sm btn-ghost text-[rgb(var(--muted))]"
                        data-testid="prior-credential-dismiss-btn"
                      >
                        Not now
                      </button>
                    </div>
                  </div>
                )}

              {/* Central Credential Profile Selection */}
              {availableProfiles.length > 0 && (
                <div className="rounded-lg border border-[rgb(var(--border))] bg-[rgb(var(--surface-hover))] p-3">
                  <div className="mb-1.5 flex items-center gap-2">
                    <Key className="h-4 w-4 text-[rgb(var(--primary))]" />
                    <label className="text-xs font-semibold uppercase tracking-wider text-[rgb(var(--foreground))]">
                      Credential Profile
                    </label>
                  </div>
                  <p className="mb-2 text-xs text-[rgb(var(--muted))]">
                    Link a profile from your Central Credential Store to resolve secrets at runtime
                    without copying them into this Space.
                  </p>
                  <select
                    value={configModal.credentialProfileId || ''}
                    onChange={(e) => {
                      const selectedId = e.target.value || null;
                      setConfigModal((prev) => ({
                        ...prev,
                        credentialProfileId: selectedId,
                      }));
                      if (selectedId) {
                        setSaveAsNewProfile(false);
                        setNewProfileName('');
                      }
                    }}
                    className="input w-full text-sm"
                    data-testid="config-credential-profile-select"
                  >
                    <option value="">Manual / Unlinked</option>
                    {availableProfiles.map((p) => (
                      <option key={p.id} value={p.id}>
                        {p.name} ({p.input_keys.length} {p.input_keys.length === 1 ? 'key' : 'keys'}
                        )
                      </option>
                    ))}
                  </select>
                </div>
              )}
              {(configModal.server.transport.metadata?.inputs ?? []).map(
                (input: InputDefinition) => {
                  const obtainUrl = input.obtain_url || input.obtain?.url;
                  const obtainInstructions =
                    input.obtain_instructions || input.obtain?.instructions;
                  const inputType = input.type || 'text';
                  const currentValue = configModal.inputValues[input.id] ?? '';
                  const isManagedByProfile = profileManagedKeys.has(input.id);

                  const handleChange = (value: string) => {
                    setConfigModal((prev) => ({
                      ...prev,
                      inputValues: { ...prev.inputValues, [input.id]: value },
                    }));
                  };

                  const renderInput = () => {
                    if (isManagedByProfile && selectedConfigProfile) {
                      return (
                        <div
                          className="flex items-center justify-between gap-2 rounded-lg border border-emerald-500/30 bg-emerald-500/5 px-3 py-2 text-xs text-[rgb(var(--foreground))]"
                          data-testid={`config-input-managed-${input.id}`}
                        >
                          <span className="truncate">
                            Provided by profile{' '}
                            <strong>&ldquo;{selectedConfigProfile.name}&rdquo;</strong>
                          </span>
                          <span className="shrink-0 font-mono text-[11px] text-[rgb(var(--muted))]">
                            ••••••••
                          </span>
                        </div>
                      );
                    }
                    switch (inputType) {
                      case 'boolean':
                        return (
                          <label className="flex cursor-pointer items-center gap-2">
                            <input
                              type="checkbox"
                              checked={currentValue === 'true'}
                              onChange={(e) => handleChange(e.target.checked ? 'true' : 'false')}
                              className="h-4 w-4 rounded border-[rgb(var(--border))] text-[rgb(var(--primary))] focus:ring-[rgb(var(--primary))]"
                            />
                            <span className="text-sm text-[rgb(var(--muted))]">
                              {input.placeholder || 'Enable'}
                            </span>
                          </label>
                        );
                      case 'number':
                        return (
                          <input
                            type="number"
                            value={currentValue}
                            onChange={(e) => handleChange(e.target.value)}
                            placeholder={input.placeholder || '0'}
                            className="input w-full"
                          />
                        );
                      case 'url':
                        return (
                          <input
                            type="url"
                            value={currentValue}
                            onChange={(e) => handleChange(e.target.value)}
                            placeholder={input.placeholder || 'https://...'}
                            className="input w-full"
                          />
                        );
                      case 'select':
                        return (
                          <select
                            value={currentValue}
                            onChange={(e) => handleChange(e.target.value)}
                            className="input w-full"
                            data-testid={`config-input-${input.id}`}
                          >
                            <option value="">
                              {input.placeholder || `Select ${input.label.toLowerCase()}...`}
                            </option>
                            {(input.options ?? []).map((opt) => (
                              <option key={opt.value} value={opt.value}>
                                {opt.label}
                              </option>
                            ))}
                          </select>
                        );
                      case 'file_path':
                        return (
                          <div className="flex gap-2">
                            <input
                              type="text"
                              value={currentValue}
                              onChange={(e) => handleChange(e.target.value)}
                              placeholder={input.placeholder || 'Select a file...'}
                              className="input w-full"
                              data-testid={`config-input-${input.id}`}
                            />
                            <button
                              type="button"
                              className="btn btn-secondary shrink-0 px-2"
                              onClick={async () => {
                                const selected = await open({ multiple: false });
                                if (selected) handleChange(selected);
                              }}
                            >
                              <FolderOpen className="h-4 w-4" />
                            </button>
                          </div>
                        );
                      case 'directory_path':
                        return (
                          <div className="flex gap-2">
                            <input
                              type="text"
                              value={currentValue}
                              onChange={(e) => handleChange(e.target.value)}
                              placeholder={input.placeholder || 'Select a directory...'}
                              className="input w-full"
                              data-testid={`config-input-${input.id}`}
                            />
                            <button
                              type="button"
                              className="btn btn-secondary shrink-0 px-2"
                              onClick={async () => {
                                const selected = await open({ directory: true });
                                if (selected) handleChange(selected);
                              }}
                            >
                              <FolderOpen className="h-4 w-4" />
                            </button>
                          </div>
                        );
                      case 'text':
                      default:
                        return (
                          <input
                            type={input.secret ? 'password' : 'text'}
                            value={currentValue}
                            onChange={(e) => handleChange(e.target.value)}
                            placeholder={
                              input.placeholder || `Enter ${input.label.toLowerCase()}...`
                            }
                            autoComplete={input.secret ? 'off' : undefined}
                            spellCheck={input.secret ? false : undefined}
                            className="input w-full"
                            data-testid={`config-input-${input.id}`}
                          />
                        );
                    }
                  };

                  return (
                    <div key={input.id}>
                      <label className="mb-1 block text-sm font-medium text-[rgb(var(--foreground))]">
                        {input.label}
                        {input.required && <span className="ml-1 text-[rgb(var(--error))]">*</span>}
                      </label>
                      {input.description && (
                        <p className="mb-2 text-xs text-[rgb(var(--muted))]">{input.description}</p>
                      )}
                      {renderInput()}
                      {obtainUrl && (
                        <a
                          href={obtainUrl}
                          target="_blank"
                          rel="noopener noreferrer"
                          className="mt-1 inline-block text-xs text-[rgb(var(--primary))] hover:underline"
                        >
                          {obtainInstructions || 'Get your key here →'}
                        </a>
                      )}
                    </div>
                  );
                }
              )}

              {/* Option to save current manual inputs as a reusable Credential Profile */}
              {!configModal.credentialProfileId &&
                (configModal.server.transport.metadata?.inputs ?? []).length > 0 && (
                <div className="rounded-lg border border-dashed border-[rgb(var(--border))] p-3">
                  <label className="flex cursor-pointer items-center gap-2 text-xs font-medium text-[rgb(var(--foreground))]">
                    <input
                      type="checkbox"
                      checked={saveAsNewProfile}
                      onChange={(e) => setSaveAsNewProfile(e.target.checked)}
                      className="h-4 w-4 rounded border-[rgb(var(--border))] text-[rgb(var(--primary))] focus:ring-[rgb(var(--primary))]"
                      data-testid="config-save-as-profile-check"
                    />
                    <span>Save credentials as reusable profile across Spaces</span>
                  </label>
                  {saveAsNewProfile && (
                    <div className="mt-2 pl-6">
                      <input
                        type="text"
                        value={newProfileName}
                        onChange={(e) => setNewProfileName(e.target.value)}
                        placeholder="Profile name (e.g., Work Account, Personal)"
                        className="input w-full text-sm"
                        data-testid="config-new-profile-name"
                      />
                      <p className="mt-1 text-[11px] text-[rgb(var(--muted))]">
                        Secrets are encrypted with AES-256-GCM and available when configuring this
                        server in any Space.
                      </p>
                    </div>
                  )}
                </div>
              )}

              {/* Additional Arguments (stdio only) */}
              {configModal.server.transport.type === 'stdio' && (
                <div>
                  <label className="mb-1 block text-sm font-medium text-[rgb(var(--foreground))]">
                    Additional Arguments
                  </label>
                  <p className="mb-2 text-xs text-[rgb(var(--muted))]">
                    Extra command-line arguments (one per line)
                  </p>
                  <textarea
                    value={configModal.argsAppend.join('\n')}
                    onChange={(e) => {
                      const lines = e.target.value.split('\n');
                      setConfigModal({
                        ...configModal,
                        argsAppend: lines.filter(
                          (l) => l.length > 0 || e.target.value.endsWith('\n')
                        ),
                      });
                    }}
                    onBlur={(e) => {
                      // Clean up empty lines on blur
                      setConfigModal({
                        ...configModal,
                        argsAppend: e.target.value.split('\n').filter((l) => l.trim().length > 0),
                      });
                    }}
                    placeholder="--flag&#10;value"
                    rows={3}
                    className="input w-full resize-y font-mono text-sm"
                    data-testid="config-args-append"
                  />
                </div>
              )}

              {/* Environment Variable Overrides */}
              <div>
                <label className="mb-1 block text-sm font-medium text-[rgb(var(--foreground))]">
                  Environment Variables
                </label>
                <p className="mb-2 text-xs text-[rgb(var(--muted))]">
                  {configModal.server.transport.type === 'stdio'
                    ? 'Additional environment variables for the server process'
                    : 'Additional environment variables'}
                </p>
                <div className="space-y-2">
                  {Object.entries(configModal.envOverrides).map(([key, value], idx) => (
                    <div key={idx} className="flex gap-2">
                      <input
                        type="text"
                        value={key}
                        onChange={(e) => {
                          const entries = Object.entries(configModal.envOverrides);
                          entries[idx] = [e.target.value, value];
                          setConfigModal({
                            ...configModal,
                            envOverrides: Object.fromEntries(entries),
                          });
                        }}
                        placeholder="KEY"
                        className="input flex-1 font-mono text-sm"
                      />
                      <input
                        type="text"
                        value={value}
                        onChange={(e) => {
                          setConfigModal({
                            ...configModal,
                            envOverrides: { ...configModal.envOverrides, [key]: e.target.value },
                          });
                        }}
                        placeholder="value"
                        className="input flex-1 font-mono text-sm"
                      />
                      <button
                        onClick={() => {
                          // eslint-disable-next-line @typescript-eslint/no-unused-vars
                          const { [key]: _, ...rest } = configModal.envOverrides;
                          setConfigModal({ ...configModal, envOverrides: rest });
                        }}
                        className="px-2 py-1 text-sm text-[rgb(var(--muted))] transition-colors hover:text-[rgb(var(--error))]"
                        title="Remove"
                      >
                        ✕
                      </button>
                    </div>
                  ))}
                  <button
                    onClick={() => {
                      setConfigModal({
                        ...configModal,
                        envOverrides: { ...configModal.envOverrides, '': '' },
                      });
                    }}
                    className="text-xs text-[rgb(var(--primary))] hover:underline"
                    data-testid="config-add-env"
                  >
                    + Add variable
                  </button>
                </div>
              </div>

              {/* Extra HTTP Headers (http only) */}
              {configModal.server.transport.type === 'http' && (
                <div>
                  <label className="mb-1 block text-sm font-medium text-[rgb(var(--foreground))]">
                    HTTP Headers
                  </label>
                  <p className="mb-2 text-xs text-[rgb(var(--muted))]">
                    Custom HTTP headers sent with each request
                  </p>
                  <div className="space-y-2">
                    {Object.entries(configModal.extraHeaders).map(([key, value], idx) => (
                      <div key={idx} className="flex gap-2">
                        <input
                          type="text"
                          value={key}
                          onChange={(e) => {
                            const entries = Object.entries(configModal.extraHeaders);
                            entries[idx] = [e.target.value, value];
                            setConfigModal({
                              ...configModal,
                              extraHeaders: Object.fromEntries(entries),
                            });
                          }}
                          placeholder="Header-Name"
                          className="input flex-1 font-mono text-sm"
                        />
                        <input
                          type="text"
                          value={value}
                          onChange={(e) => {
                            setConfigModal({
                              ...configModal,
                              extraHeaders: { ...configModal.extraHeaders, [key]: e.target.value },
                            });
                          }}
                          placeholder="value"
                          className="input flex-1 font-mono text-sm"
                        />
                        <button
                          onClick={() => {
                            // eslint-disable-next-line @typescript-eslint/no-unused-vars
                            const { [key]: _, ...rest } = configModal.extraHeaders;
                            setConfigModal({ ...configModal, extraHeaders: rest });
                          }}
                          className="px-2 py-1 text-sm text-[rgb(var(--muted))] transition-colors hover:text-[rgb(var(--error))]"
                          title="Remove"
                        >
                          ✕
                        </button>
                      </div>
                    ))}
                    <button
                      onClick={() => {
                        setConfigModal({
                          ...configModal,
                          extraHeaders: { ...configModal.extraHeaders, '': '' },
                        });
                      }}
                      className="text-xs text-[rgb(var(--primary))] hover:underline"
                      data-testid="config-add-header"
                    >
                      + Add header
                    </button>
                  </div>
                </div>
              )}
            </div>

            {/* Pinned footer — always visible regardless of form length (#163) */}
            <div className="flex justify-end gap-2 border-t border-[rgb(var(--border))] px-6 py-4">
              <button
                onClick={handleCancelConfig}
                className="rounded-lg border border-[rgb(var(--border))] px-4 py-2 text-sm text-[rgb(var(--muted))] transition-colors hover:bg-[rgb(var(--surface-hover))]"
                data-testid="config-cancel-btn"
              >
                Cancel
              </button>
              <button
                onClick={handleSaveConfig}
                disabled={
                  (configModal.server.transport.metadata?.inputs ?? []).some(
                    (i: InputDefinition) =>
                      i.required &&
                      !isInputSatisfied(i, configModal.inputValues, profileManagedKeys)
                  ) ||
                  (!configModal.credentialProfileId && saveAsNewProfile && !newProfileName.trim())
                }
                className="rounded-lg bg-[rgb(var(--primary))] px-4 py-2 text-sm text-[rgb(var(--primary-foreground))] transition-colors hover:bg-[rgb(var(--primary-hover))] disabled:opacity-50"
                data-testid="config-save-btn"
              >
                {configModal.enableOnSave && !configModal.server.enabled
                  ? 'Save & Enable'
                  : configModal.server.enabled
                    ? 'Save & Reconnect'
                    : 'Save'}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Bottom Toast Notification */}
      {toast && (
        <div className="animate-in slide-in-from-bottom-2 fixed bottom-6 left-1/2 z-50 -translate-x-1/2 duration-200">
          <div
            className={`flex items-center gap-3 rounded-lg border px-4 py-3 shadow-lg backdrop-blur-sm ${
              toast.type === 'success'
                ? 'border-[rgb(var(--success))] bg-[rgb(var(--success))]/90 text-white'
                : toast.type === 'error'
                  ? 'border-[rgb(var(--error))] bg-[rgb(var(--error))]/90 text-white'
                  : 'border-[rgb(var(--primary))] bg-[rgb(var(--primary))]/90 text-white'
            }`}
          >
            {toast.type === 'success' && <span className="text-lg">✓</span>}
            {toast.type === 'error' && <span className="text-lg">✕</span>}
            {toast.type === 'info' && <span className="text-lg">ℹ</span>}
            <span className="text-sm font-medium">{toast.message}</span>
            <button
              onClick={() => setToast(null)}
              className="ml-2 transition-opacity hover:opacity-70"
            >
              ✕
            </button>
          </div>
        </div>
      )}

      {/* Log Viewer Modal */}
      {logViewerServer && viewSpace && (
        <ServerLogViewer
          serverId={logViewerServer.id}
          serverName={logViewerServer.name}
          spaceId={viewSpace.id}
          onClose={() => setLogViewerServer(null)}
        />
      )}

      {/* Definition Viewer Modal */}
      {definitionServer &&
        (() => {
          const server = installedServers.find((s) => s.id === definitionServer.id);
          return server ? (
            <ServerDefinitionModal server={server} onClose={() => setDefinitionServer(null)} />
          ) : null;
        })()}

      {/* Config Editor Modal */}
      {editConfigSpace && (
        <ConfigEditorModal
          spaceId={editConfigSpace.id}
          spaceName={editConfigSpace.name}
          insertNewServer
          onClose={() => setEditConfigSpace(null)}
          onSaved={() => {
            loadData(); // Reload servers after config save
          }}
        />
      )}

      {/* Pre-registered OAuth Client Credentials Modal */}
      {oauthClientModal && (
        <OAuthClientCredentialsModal
          spaceId={oauthClientModal.spaceId}
          serverId={oauthClientModal.server.id}
          serverName={oauthClientModal.server.name}
          authInstructions={
            oauthClientModal.server.auth && 'instructions' in oauthClientModal.server.auth
              ? oauthClientModal.server.auth.instructions
              : null
          }
          dcrUnsupported={oauthClientModal.dcrUnsupported}
          canConnect={
            oauthClientModal.server.enabled &&
            gatewayRunning &&
            !oauthClientModal.server.missing_required_inputs
          }
          onClose={() => setOauthClientModal(null)}
          onSaved={async (info, shouldConnect) => {
            const targetServer = oauthClientModal.server;
            setOauthClientModal(null);
            setOauthClients((prev) => ({ ...prev, [targetServer.id]: info }));
            setServerFeatures((prev) => {
              if (!(targetServer.id in prev)) return prev;
              const next = { ...prev };
              delete next[targetServer.id];
              return next;
            });
            setExpandedServers((prev) => {
              if (!prev.has(targetServer.id)) return prev;
              const next = new Set(prev);
              next.delete(targetServer.id);
              return next;
            });
            showToast('OAuth client credentials saved', 'success');
            void loadData();
            if (shouldConnect && gatewayRunning && !targetServer.missing_required_inputs) {
              await handleConnect(targetServer);
            }
          }}
          onCleared={() => {
            const targetServer = oauthClientModal.server;
            setOauthClientModal(null);
            setOauthClients((prev) => {
              const next = { ...prev };
              delete next[targetServer.id];
              return next;
            });
            setServerFeatures((prev) => {
              if (!(targetServer.id in prev)) return prev;
              const next = { ...prev };
              delete next[targetServer.id];
              return next;
            });
            setExpandedServers((prev) => {
              if (!prev.has(targetServer.id)) return prev;
              const next = new Set(prev);
              next.delete(targetServer.id);
              return next;
            });
            showToast('Custom OAuth client cleared — reverted to automatic discovery', 'info');
            void loadData();
          }}
        />
      )}
    </div>
  );
}
