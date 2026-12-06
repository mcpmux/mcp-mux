/**
 * Shared server icon component that handles HTTPS image URLs, base64 raster
 * `data:image/...` URIs, and short text/emoji icons.
 */

import { useState } from 'react';

interface ServerIconProps {
  icon: string | null | undefined;
  /** CSS classes for the img element when rendering an image icon */
  className?: string;
  /** Fallback text/emoji when icon is missing or fails to load (default: '📦') */
  fallback?: string;
}

const MAX_ICON_DATA_LEN = 128 * 1024;
const MAX_TEXT_ICON_LEN = 16;
const RASTER_DATA_IMAGE_RE =
  /^data:image\/(?:png|jpeg|jpg|webp|gif|x-icon|vnd\.microsoft\.icon);base64,[A-Za-z0-9+/=\r\n]+$/i;
const UNSAFE_OR_URL_PREFIX_RE = /^(?:[a-z][a-z0-9+.-]*:|\/\/)/i;

function isSafeImageIcon(icon: string | null | undefined): icon is string {
  if (!icon || icon.length > MAX_ICON_DATA_LEN) {
    return false;
  }
  const trimmed = icon.trim();
  if (trimmed.startsWith('https://')) {
    return true;
  }
  return RASTER_DATA_IMAGE_RE.test(trimmed);
}

function isSafeTextIcon(icon: string): boolean {
  const trimmed = icon.trim();
  if (!trimmed || UNSAFE_OR_URL_PREFIX_RE.test(trimmed)) {
    return false;
  }
  return Array.from(trimmed).length <= MAX_TEXT_ICON_LEN;
}

export function ServerIcon({
  icon,
  className = 'w-9 h-9 object-contain',
  fallback = '📦',
}: ServerIconProps) {
  const [failedIcon, setFailedIcon] = useState<string | null>(null);
  const trimmed = icon?.trim() || '';
  const failed = !!trimmed && failedIcon === trimmed;

  if (!trimmed || failed) {
    return <span data-testid="server-icon-fallback">{fallback}</span>;
  }

  if (isSafeImageIcon(trimmed)) {
    return (
      <img
        src={trimmed}
        alt=""
        className={className}
        data-testid="server-icon-img"
        onError={() => setFailedIcon(trimmed)}
      />
    );
  }

  if (!isSafeTextIcon(trimmed)) {
    return <span data-testid="server-icon-fallback">{fallback}</span>;
  }

  return <span data-testid="server-icon-emoji">{trimmed}</span>;
}
