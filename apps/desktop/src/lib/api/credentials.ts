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

export interface CredentialProfileUsage {
  space_id: string;
  space_name: string;
  server_id: string;
  enabled: boolean;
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
  usages: CredentialProfileUsage[];
  created_at: string;
  updated_at: string;
}

/**
 * What the mcpmuxd daemon shows in place of a stored secret while the app is
 * attached to it (`REDACTED_SECRET` in mcpmux-control). Sent back for the same
 * server or profile it keeps the stored value, but it cannot seed a new one.
 */
export const REDACTED_SECRET = '\u2022'.repeat(8);

/** The keys whose value is, or contains, the redaction placeholder. */
export function redactedKeys(values: Record<string, string>): string[] {
  return Object.entries(values)
    .filter(([, v]) => v.includes(REDACTED_SECRET))
    .map(([k]) => k);
}

/**
 * Strip empty/whitespace-only values before saving inputs as a reusable credential
 * profile so blank optional fields do not overwrite values on other servers.
 */
export function filterNonEmptyProfileValues(
  values: Record<string, string>
): Record<string, string> {
  return Object.fromEntries(
    Object.entries(values)
      .map(([k, v]) => [k.trim(), v] as const)
      .filter(([k, v]) => k.length > 0 && v.trim().length > 0)
  );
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
 * Create a new credential profile and return its non-sensitive summary.
 */
export async function createCredentialProfile(
  name: string,
  serverId: string,
  serverName: string | null,
  values: Record<string, string>
): Promise<CredentialProfileSummary> {
  return invoke('create_credential_profile', {
    name,
    serverId,
    serverName,
    values,
  });
}

/**
 * Rename an existing credential profile without touching its secrets or linked servers.
 */
export async function renameCredentialProfile(
  id: string,
  name: string
): Promise<CredentialProfileSummary> {
  return invoke('rename_credential_profile', {
    id,
    name,
  });
}

/**
 * Update an existing credential profile's name and secret values, immediately
 * reconnecting all linked running servers to pick up rotated credentials.
 */
export async function updateCredentialProfile(
  id: string,
  name: string,
  values: Record<string, string>
): Promise<CredentialProfileSummary> {
  return invoke('update_credential_profile', {
    id,
    name,
    values,
  });
}

/**
 * Delete a credential profile by ID and immediately revoke access on linked servers.
 */
export async function deleteCredentialProfile(id: string): Promise<void> {
  return invoke('delete_credential_profile', { id });
}
