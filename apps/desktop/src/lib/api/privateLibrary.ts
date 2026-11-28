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
