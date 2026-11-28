/**
 * Shared server icon component that handles image URLs (`https://`, `http://`,
 * `data:image/...`) and short text/emoji icons.
 */

import { useState } from 'react';

interface ServerIconProps {
  icon: string | null | undefined;
  /** CSS classes for the img element when rendering an image icon */
  className?: string;
  /** Fallback text/emoji when icon is missing or fails to load (default: '📦') */
  fallback?: string;
}

export function isImageIcon(icon: string | null | undefined): icon is string {
  return (
    !!icon &&
    (icon.startsWith('http://') || icon.startsWith('https://') || icon.startsWith('data:image/'))
  );
}

export function ServerIcon({
  icon,
  className = 'w-9 h-9 object-contain',
  fallback = '📦',
}: ServerIconProps) {
  const [failedIcon, setFailedIcon] = useState<string | null>(null);
  const failed = !!icon && failedIcon === icon;

  if (!icon || failed) {
    return <span data-testid="server-icon-fallback">{fallback}</span>;
  }

  if (isImageIcon(icon)) {
    return (
      <img
        src={icon}
        alt=""
        className={className}
        data-testid="server-icon-img"
        onError={() => setFailedIcon(icon)}
      />
    );
  }

  return <span data-testid="server-icon-emoji">{icon}</span>;
}
