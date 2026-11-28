/**
 * Private Library API functions for Tauri IPC.
 */

import { invoke } from '@tauri-apps/api/core';
import type { InstalledServerState, ServerDefinition } from '../../types/registry';

export interface PrivateServerUsage {
  count: number;
  space_ids: string[];
}

export interface SavePrivateServerResult {
  definition: ServerDefinition;
  propagated_spaces: string[];
}

export interface SpaceCustomServerCandidate {
  space_id: string;
  space_name: string;
  file_path: string;
  definition: ServerDefinition;
  already_in_library: boolean;
}

export interface ImportSpaceCustomServerResult {
  definition: ServerDefinition;
  linked_space_id: string | null;
  propagated_spaces: string[];
}

export async function listPrivateServers(): Promise<ServerDefinition[]> {
  return invoke<ServerDefinition[]>('list_private_servers');
}

export async function getPrivateServerUsage(serverId: string): Promise<PrivateServerUsage> {
  return invoke<PrivateServerUsage>('get_private_server_usage', { serverId });
}

export async function savePrivateServer(
  definition: ServerDefinition,
  propagate = true
): Promise<SavePrivateServerResult> {
  return invoke<SavePrivateServerResult>('save_private_server', { definition, propagate });
}

export async function deletePrivateServer(serverId: string): Promise<boolean> {
  return invoke<boolean>('delete_private_server', { serverId });
}

export async function exportPrivateLibrary(): Promise<string> {
  return invoke<string>('export_private_library');
}

export async function importPrivateLibrary(
  json: string,
  overwrite = false,
  propagate = true
): Promise<ServerDefinition[]> {
  return invoke<ServerDefinition[]>('import_private_library', { json, overwrite, propagate });
}

export async function detachServerToSpaceConfig(
  spaceId: string,
  serverId: string
): Promise<InstalledServerState> {
  return invoke<InstalledServerState>('detach_server_to_space_config', { spaceId, serverId });
}

export async function listSpaceCustomServers(): Promise<SpaceCustomServerCandidate[]> {
  return invoke<SpaceCustomServerCandidate[]>('list_space_custom_servers');
}

export async function importSpaceCustomServer(params: {
  spaceId: string;
  originalServerId?: string;
  definition: ServerDefinition;
  linkSpace: boolean;
}): Promise<ImportSpaceCustomServerResult> {
  return invoke<ImportSpaceCustomServerResult>('import_space_custom_server', params);
}
