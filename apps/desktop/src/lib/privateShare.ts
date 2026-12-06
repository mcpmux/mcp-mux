import type { ServerDefinition, TransportConfig } from '@/types/registry';

const SECRET_KEY_RE =
  /(?:key|token|secret|password|pass|auth|credential|cookie|session|pat|bearer|jwt|dsn|webhook|private|signing)/i;
const SECRET_VALUE_PREFIX_RE =
  /(?:^|\s|=|:)(?:sk-[A-Za-z0-9_-]{8,}|gh[pousr]_[A-Za-z0-9_]{8,}|github_pat_[A-Za-z0-9_]{8,}|AKIA[0-9A-Z]{16}|xox[bpas]-[A-Za-z0-9-]+|glpat-[A-Za-z0-9_-]{8,}|eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,})/;
const INPUT_TOKEN_RE = /\$\{input:[A-Z_][A-Z0-9_]*\}/g;

function inputIdForName(name: string): string {
  const normalized = name.replace(/[^A-Za-z0-9]/g, '_').toUpperCase();
  if (!normalized || /^[0-9]/.test(normalized)) {
    return `_${normalized}`;
  }
  return normalized;
}

/**
 * Strip `${input:...}` placeholders and trivial auth scheme prefixes (`Bearer `,
 * `Basic `, `Token `) and check if non-empty literal content remains.
 */
function hasLiteralRemainder(raw: string): boolean {
  const withoutPlaceholders = raw.replace(INPUT_TOKEN_RE, '').trim();
  if (!withoutPlaceholders) return false;
  const withoutScheme = withoutPlaceholders.replace(/^(?:Bearer|Basic|Token)\s*$/i, '').trim();
  return withoutScheme.length > 0;
}

function isLikelyLiteralSecret(key: string, value: string): boolean {
  const trimmed = value.trim();
  if (!trimmed || !hasLiteralRemainder(trimmed)) {
    return false;
  }
  return SECRET_KEY_RE.test(key) || SECRET_VALUE_PREFIX_RE.test(trimmed);
}

function scrubSecretValue(key: string, value: string): string {
  const id = inputIdForName(key);
  const schemeMatch = /^(Bearer|Basic|Token)\s+/i.exec(value.trim());
  if (schemeMatch) {
    return `${schemeMatch[1]} \${input:${id}}`;
  }
  return `\${input:${id}}`;
}

function inspectAndScrubTransport(
  transport: TransportConfig,
  scrub: boolean
): { transport: TransportConfig; scrubbed: string[]; warnings: string[] } {
  const scrubbed: string[] = [];
  const warnings: string[] = [];

  const inputs = (transport.metadata?.inputs ?? []).map((inp) => {
    if (
      inp.default &&
      inp.default.trim().length > 0 &&
      (inp.secret || isLikelyLiteralSecret(inp.id, inp.default))
    ) {
      warnings.push(`input:${inp.id}.default`);
      if (scrub) {
        scrubbed.push(`input:${inp.id}.default`);
        return { ...inp, default: undefined };
      }
    }
    return inp;
  });

  if (transport.type === 'stdio') {
    const nextEnv: Record<string, string> = {};
    for (const [k, v] of Object.entries(transport.env ?? {})) {
      if (isLikelyLiteralSecret(k, v)) {
        warnings.push(k);
        if (scrub) {
          scrubbed.push(k);
          nextEnv[k] = scrubSecretValue(k, v);
          continue;
        }
      }
      nextEnv[k] = v;
    }

    const nextArgs = [...(transport.args ?? [])];
    for (let i = 0; i < nextArgs.length; i += 1) {
      const arg = nextArgs[i];
      const eqIdx = arg.indexOf('=');
      if (arg.startsWith('-') && eqIdx > 0) {
        const flag = arg.slice(0, eqIdx);
        const val = arg.slice(eqIdx + 1);
        if (isLikelyLiteralSecret(flag, val)) {
          warnings.push(`args:${flag}`);
          if (scrub) {
            scrubbed.push(`args:${flag}`);
            nextArgs[i] = `${flag}=\${input:${inputIdForName(flag.replace(/^-+/, ''))}}`;
          }
        }
      } else if (arg.startsWith('-') && SECRET_KEY_RE.test(arg) && i + 1 < nextArgs.length) {
        const nextVal = nextArgs[i + 1];
        if (!nextVal.startsWith('-') && hasLiteralRemainder(nextVal)) {
          warnings.push(`args:${arg}`);
          if (scrub) {
            scrubbed.push(`args:${arg}`);
            nextArgs[i + 1] = `\${input:${inputIdForName(arg.replace(/^-+/, ''))}}`;
          }
          i += 1;
        }
      } else if (SECRET_VALUE_PREFIX_RE.test(arg) && hasLiteralRemainder(arg)) {
        warnings.push(`args[${i}]`);
        if (scrub) {
          scrubbed.push(`args[${i}]`);
          nextArgs[i] = '${input:SECRET_ARG}';
        }
      }
    }

    return {
      transport: {
        ...transport,
        args: nextArgs,
        env: nextEnv,
        metadata: { ...transport.metadata, inputs },
      },
      scrubbed,
      warnings,
    };
  }

  const nextHeaders: Record<string, string> = {};
  for (const [k, v] of Object.entries(transport.headers ?? {})) {
    if (isLikelyLiteralSecret(k, v)) {
      warnings.push(k);
      if (scrub) {
        scrubbed.push(k);
        nextHeaders[k] = scrubSecretValue(k, v);
        continue;
      }
    }
    nextHeaders[k] = v;
  }

  let nextUrl = transport.url;
  try {
    const probe = transport.url.replace(INPUT_TOKEN_RE, 'placeholder');
    const parsed = new URL(probe);
    if (parsed.password && hasLiteralRemainder(parsed.password)) {
      warnings.push('url:password');
      if (scrub) {
        scrubbed.push('url:password');
        nextUrl = nextUrl.replace(parsed.password, '${input:URL_PASSWORD}');
      }
    }
    for (const [paramKey, paramVal] of parsed.searchParams.entries()) {
      if (paramVal !== 'placeholder' && isLikelyLiteralSecret(paramKey, paramVal)) {
        warnings.push(`url:${paramKey}`);
        if (scrub) {
          scrubbed.push(`url:${paramKey}`);
          nextUrl = nextUrl.replace(
            paramVal,
            `\${input:${inputIdForName(paramKey)}}`
          );
        }
      }
    }
  } catch {
    // Non-standard URL template; already validated on save.
  }

  return {
    transport: {
      ...transport,
      url: nextUrl,
      headers: nextHeaders,
      metadata: { ...transport.metadata, inputs },
    },
    scrubbed,
    warnings,
  };
}

/**
 * Extract only the shareable template fields of a `ServerDefinition`, stripping
 * machine-local or per-Space state (`source`, `is_installed`, `input_values`, etc.)
 * and scrubbing literal secrets into `${input:...}` placeholders by default.
 */
export function buildPrivateSharePayload(
  server: ServerDefinition,
  options: { scrubSecrets?: boolean } = {}
): Record<string, unknown> {
  const scrub = options.scrubSecrets ?? true;
  const { transport } = inspectAndScrubTransport(server.transport, scrub);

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

  payload.transport = transport;
  return payload;
}

/**
 * Format a Private Library definition as clean pretty-printed JSON suitable for
 * copy-paste sharing with teammates. Literal secrets are replaced with
 * `${input:...}` placeholders before formatting.
 */
export function formatPrivateShareJson(server: ServerDefinition): string {
  return JSON.stringify(buildPrivateSharePayload(server, { scrubSecrets: true }), null, 2);
}

/**
 * Detect env variables, HTTP headers, CLI args, URL credentials/query params,
 * or input defaults that look like literal secrets instead of `${input:...}`
 * placeholders.
 */
export function findLiteralSecretWarnings(server: ServerDefinition): string[] {
  return inspectAndScrubTransport(server.transport, false).warnings;
}

export async function copyPrivateShareJson(
  server: ServerDefinition
): Promise<{ json: string; warnings: string[]; scrubbed: string[] }> {
  const { scrubbed, warnings } = inspectAndScrubTransport(server.transport, true);
  const json = formatPrivateShareJson(server);
  if (!navigator.clipboard?.writeText) {
    throw new Error('Clipboard API is unavailable in this environment');
  }
  await navigator.clipboard.writeText(json);
  return {
    json,
    warnings,
    scrubbed,
  };
}
