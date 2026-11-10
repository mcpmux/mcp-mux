/**
 * Credential Reuse & Central Credential Profiles API for Tauri IPC.
 */

import { invoke } from '@tauri-apps/api/core';

export interface PriorCredentialSummary {
  source_space_id: string;
  source_space_name: string;
  server_id: string;
  available_keys: string[];
  updated_at?: string;
}

export interface CredentialProfile {
  id: string;
  name: string;
  server_id: string;
  server_name: string | null;
  values: Record<string, string>;
  created_at: string;
  updated_at: string;
}

export interface CredentialProfileSummary {
  id: string;
  name: string;
  server_id: string;
  server_name: string | null;
  input_keys: string[];
  usage_count: number;
  created_at: string;
  updated_at: string;
}

/**
 * Check if the same server has been configured with inputs in another Space.
 * Returns a summary without secret values.
 */
export async function findPriorCredential(
  spaceId: string,
  serverId: string,
  inputIds?: string[]
): Promise<PriorCredentialSummary | null> {
  return invoke<PriorCredentialSummary | null>('find_prior_credential', {
    spaceId,
    serverId,
    inputIds,
  });
}

/**
 * Fetch decrypted input values for a server from the source Space,
 * restricted strictly to the requested `inputIds`.
 * Only called when the user explicitly clicks "[ Use ]".
 */
export async function getPriorCredentialValues(
  sourceSpaceId: string,
  serverId: string,
  inputIds: string[]
): Promise<Record<string, string>> {
  return invoke<Record<string, string>>('get_prior_credential_values', {
    sourceSpaceId,
    serverId,
    inputIds,
  });
}

/**
 * Fill only blank configuration fields from a prior installation.
 * Values the user has already entered always take precedence.
 * When `allowedKeys` is provided, keys outside the server's declared inputs are ignored.
 */
export function fillEmptyCredentialValues(
  currentValues: Record<string, string>,
  priorValues: Record<string, string>,
  allowedKeys?: readonly string[]
): Record<string, string> {
  const allowedSet = allowedKeys ? new Set(allowedKeys) : null;
  return {
    ...currentValues,
    ...Object.fromEntries(
      Object.entries(priorValues).filter(
        ([key, value]) =>
          (!allowedSet || allowedSet.has(key)) &&
          Boolean(value?.trim()) &&
          !currentValues[key]?.trim()
      )
    ),
  };
}

/**
 * List all credential profile summaries.
 */
export async function listCredentialProfiles(): Promise<CredentialProfileSummary[]> {
  return invoke('list_credential_profiles');
}

/**
 * List credential profile summaries for a specific server definition ID.
 */
export async function getCredentialProfilesForServer(
  serverId: string
): Promise<CredentialProfileSummary[]> {
  return invoke('get_credential_profiles_for_server', { serverId });
}

/**
 * Get a full credential profile by ID (including decrypted values).
 */
export async function getCredentialProfile(id: string): Promise<CredentialProfile> {
  return invoke('get_credential_profile', { id });
}

/**
 * Create a new credential profile.
 */
export async function createCredentialProfile(
  name: string,
  serverId: string,
  serverName: string | null,
  values: Record<string, string>
): Promise<CredentialProfile> {
  return invoke('create_credential_profile', {
    name,
    serverId,
    serverName,
    values,
  });
}

/**
 * Update an existing credential profile.
 */
export async function updateCredentialProfile(
  id: string,
  name: string,
  values: Record<string, string>
): Promise<CredentialProfile> {
  return invoke('update_credential_profile', {
    id,
    name,
    values,
  });
}

/**
 * Delete a credential profile by ID.
 */
export async function deleteCredentialProfile(id: string): Promise<void> {
  return invoke('delete_credential_profile', { id });
}
