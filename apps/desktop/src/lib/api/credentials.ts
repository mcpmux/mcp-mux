/**
 * Credential and Prior Input Reuse API for Tauri IPC (Issue #227).
 */

import { invoke } from '@tauri-apps/api/core';

export interface PriorCredentialSummary {
  source_space_id: string;
  source_space_name: string;
  server_id: string;
  available_keys: string[];
  updated_at?: string;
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
