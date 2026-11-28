import type { ServerDefinition } from '@/types/registry';

const SECRET_KEY_RE = /(?:key|token|secret|password|pass|auth|credential)/i;
const PLACEHOLDER_RE = /\$\{[^}]+\}/;

/**
 * Extract only the shareable template fields of a `ServerDefinition`, stripping
 * machine-local or per-Space state (`source`, `is_installed`, `input_values`, etc.).
 */
export function buildPrivateSharePayload(server: ServerDefinition): Record<string, unknown> {
  const payload: Record<string, unknown> = {
    id: server.id,
    name: server.name,
  };

  if (server.description) payload.description = server.description;
  if (server.alias) payload.alias = server.alias;
  if (server.icon) payload.icon = server.icon;
  if (server.auth) payload.auth = server.auth;
  if (server.hosting_type) payload.hosting_type = server.hosting_type;
  if (server.categories && server.categories.length > 0) {
    payload.categories = server.categories;
  }

  payload.transport = server.transport;
  return payload;
}

/**
 * Format a Private Library definition as clean pretty-printed JSON suitable for
 * copy-paste sharing with teammates.
 */
export function formatPrivateShareJson(server: ServerDefinition): string {
  return JSON.stringify(buildPrivateSharePayload(server), null, 2);
}

/**
 * Detect env variables or HTTP headers whose names look like credentials and
 * still contain a literal value instead of an `${input:...}` placeholder.
 */
export function findLiteralSecretWarnings(server: ServerDefinition): string[] {
  const entries =
    server.transport.type === 'stdio'
      ? Object.entries(server.transport.env ?? {})
      : Object.entries(server.transport.headers ?? {});

  return entries
    .filter(([k, v]) => {
      const trimmed = v.trim();
      return trimmed.length > 0 && SECRET_KEY_RE.test(k) && !PLACEHOLDER_RE.test(trimmed);
    })
    .map(([k]) => k);
}

export async function copyPrivateShareJson(
  server: ServerDefinition
): Promise<{ json: string; warnings: string[] }> {
  const json = formatPrivateShareJson(server);
  if (!navigator.clipboard?.writeText) {
    throw new Error('Clipboard API is unavailable in this environment');
  }
  await navigator.clipboard.writeText(json);
  return {
    json,
    warnings: findLiteralSecretWarnings(server),
  };
}
