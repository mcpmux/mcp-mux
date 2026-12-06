/**
 * Server card component for displaying a registry server.
 */

import { useEffect, useRef, useState } from 'react';
import { Check, Lock, Pencil, Share2 } from 'lucide-react';
import type { ServerViewModel } from '../../types/registry';
import { ServerIcon } from '../../components/ServerIcon';

interface ServerCardProps {
  server: ServerViewModel;
  onUninstall: (id: string) => void;
  onViewDetails: (server: ServerViewModel) => void;
  onEditPrivate?: (server: ServerViewModel) => void;
  onSharePrivate?: (server: ServerViewModel) => Promise<boolean> | boolean | void;
  isLoading?: boolean;
}

export function ServerCard({
  server,
  onUninstall,
  onViewDetails,
  onEditPrivate,
  onSharePrivate,
  isLoading,
}: ServerCardProps) {
  const isPrivate = server.source.type === 'PrivateLibrary';
  const [copiedShare, setCopiedShare] = useState(false);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    return () => {
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    };
  }, []);
  const getAuthBadge = () => {
    const authType = server.auth?.type || 'none';
    switch (authType) {
      case 'none':
        return (
          <span className="px-2 py-0.5 text-xs rounded-full bg-[rgb(var(--success))]/20 text-[rgb(var(--success))]">
            No Auth
          </span>
        );
      case 'api_key':
        return (
          <span className="px-2 py-0.5 text-xs rounded-full bg-[rgb(var(--warning))]/20 text-[rgb(var(--warning))]">
            API Key
          </span>
        );
      case 'optional_api_key':
        return (
          <span className="px-2 py-0.5 text-xs rounded-full bg-[rgb(var(--warning))]/30 text-[rgb(var(--warning))]">
            API Key (Optional)
          </span>
        );
      case 'basic':
        return (
          <span className="px-2 py-0.5 text-xs rounded-full bg-[rgb(var(--warning))]/20 text-[rgb(var(--warning))]">
            Username & Password
          </span>
        );
      case 'oauth':
        return (
          <span className="px-2 py-0.5 text-xs rounded-full bg-[rgb(var(--info))]/20 text-[rgb(var(--info))]">
            OAuth
          </span>
        );
    }
  };

  const getTransportBadge = () => {
    // Use hosting_type if available, otherwise infer from transport
    const hostingType = server.hosting_type || (server.transport.type === 'stdio' ? 'local' : 'remote');
    
    const config = {
      local: { icon: '💻', label: 'Local', bg: 'bg-purple-500/20', text: 'text-purple-600 dark:text-purple-400' },
      remote: { icon: '☁️', label: 'Cloud', bg: 'bg-blue-500/20', text: 'text-blue-600 dark:text-blue-400' },
      hybrid: { icon: '🔄', label: 'Hybrid', bg: 'bg-indigo-500/20', text: 'text-indigo-600 dark:text-indigo-400' },
    }[hostingType];

    return (
      <span className={`px-2 py-0.5 text-xs rounded-full ${config.bg} ${config.text}`}>
        {config.icon} {config.label}
      </span>
    );
  };

  const getBadges = () => {
    if (!server.badges || server.badges.length === 0) return null;
    
    const badgeConfig: Record<string, { label: string; bg: string; text: string }> = {
      official: { label: 'Official', bg: 'bg-blue-500/20', text: 'text-blue-600 dark:text-blue-400' },
      verified: { label: '✓ Verified', bg: 'bg-green-500/20', text: 'text-green-600 dark:text-green-400' },
      featured: { label: '⭐ Featured', bg: 'bg-amber-500/20', text: 'text-amber-600 dark:text-amber-400' },
      sponsored: { label: 'Sponsored', bg: 'bg-yellow-500/20', text: 'text-yellow-600 dark:text-yellow-400' },
      popular: { label: '🔥 Popular', bg: 'bg-red-500/20', text: 'text-red-600 dark:text-red-400' },
    };

    return (
      <>
        {server.badges.slice(0, 2).map((badge) => {
          const config = badgeConfig[badge];
          if (!config) return null;
          return (
            <span key={badge} className={`px-2 py-0.5 text-xs rounded-full ${config.bg} ${config.text}`}>
              {config.label}
            </span>
          );
        })}
      </>
    );
  };

  return (
    <div
      className="group relative bg-[rgb(var(--card))] border border-[rgb(var(--border-subtle))] rounded-xl p-5 
                 hover:border-[rgb(var(--primary))]/50 hover:shadow-lg
                 transition-all duration-200 cursor-pointer shadow-sm"
      onClick={() => onViewDetails(server)}
      data-testid={`server-card-${server.id}`}
    >
      {/* Header */}
      <div className="flex items-start gap-3 mb-3">
        <div className="text-3xl flex-shrink-0 flex items-center justify-center">
          <ServerIcon icon={server.icon} />
        </div>
        <div className="flex-1 min-w-0">
          <div className="flex items-center gap-1.5">
            <h3 className="font-semibold truncate" title={server.name} data-testid={`server-name-${server.id}`}>
              {server.name}
            </h3>
            {server.publisher?.verified && (
              <span className="text-[rgb(var(--info))] flex-shrink-0" title="Verified Publisher">
                ✓
              </span>
            )}
          </div>
          {server.publisher?.name && (
            <p className="text-xs text-[rgb(var(--muted))] truncate">
              by {server.publisher.name}
            </p>
          )}
        </div>
      </div>

      {/* Description */}
      <p className="text-sm text-[rgb(var(--muted))] line-clamp-2 mb-4">
        {server.description}
      </p>

      {/* Badges */}
      <div className="flex flex-wrap gap-2 mb-4">
        {isPrivate && (
          <span className="inline-flex items-center gap-1 px-2 py-0.5 text-xs rounded-full bg-purple-500/20 text-purple-600 dark:text-purple-400">
            <Lock className="h-3 w-3" />
            Private
          </span>
        )}
        {getBadges()}
        {getTransportBadge()}
        {getAuthBadge()}
        {server.capabilities?.read_only_mode && (
          <span className="px-2 py-0.5 text-xs rounded-full bg-green-500/20 text-green-600 dark:text-green-400">
            🛡️ Read-Only
          </span>
        )}
      </div>

      {/* Categories */}
      {server.categories.length > 0 && (
        <div className="flex flex-wrap gap-1 mb-4">
          {server.categories.slice(0, 3).map((cat) => (
            <span
              key={cat}
              className="px-2 py-0.5 text-xs rounded bg-[rgb(var(--surface-hover))] text-[rgb(var(--muted))]"
            >
              {cat}
            </span>
          ))}
          {server.categories.length > 3 && (
            <span className="px-2 py-0.5 text-xs text-[rgb(var(--muted))]">
              +{server.categories.length - 3}
            </span>
          )}
        </div>
      )}

      {/* Action Button */}
      <div className="flex justify-end gap-2">
        {isPrivate && onSharePrivate && (
          <button
            onClick={async (e) => {
              e.stopPropagation();
              const ok = await onSharePrivate(server);
              if (ok === false) return;
              setCopiedShare(true);
              if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
              copyTimerRef.current = setTimeout(() => setCopiedShare(false), 2000);
            }}
            disabled={isLoading}
            className="inline-flex items-center gap-1 px-3 py-1.5 text-sm rounded-lg border border-[rgb(var(--border))] text-[rgb(var(--muted))] hover:bg-[rgb(var(--surface-hover))] hover:text-[rgb(var(--foreground))] transition-colors disabled:opacity-50"
            title="Copy share JSON for teammates"
            data-testid={`share-private-btn-${server.id}`}
          >
            {copiedShare ? (
              <>
                <Check className="h-3.5 w-3.5 text-green-500" />
                Copied
              </>
            ) : (
              <>
                <Share2 className="h-3.5 w-3.5" />
                Share
              </>
            )}
          </button>
        )}
        {isPrivate && onEditPrivate && (
          <button
            onClick={(e) => {
              e.stopPropagation();
              onEditPrivate(server);
            }}
            disabled={isLoading}
            className="inline-flex items-center gap-1 px-3 py-1.5 text-sm rounded-lg border border-[rgb(var(--border))] text-[rgb(var(--muted))] hover:bg-[rgb(var(--surface-hover))] hover:text-[rgb(var(--foreground))] transition-colors disabled:opacity-50"
            title="Edit in Private Library"
            data-testid={`edit-private-btn-${server.id}`}
          >
            <Pencil className="h-3.5 w-3.5" />
            Edit
          </button>
        )}
        {server.is_installed ? (
          <button
            onClick={(e) => {
              e.stopPropagation();
              onUninstall(server.id);
            }}
            disabled={isLoading}
            className="px-4 py-1.5 text-sm rounded-lg border border-[rgb(var(--error))]/30 text-[rgb(var(--error))]
                       hover:bg-[rgb(var(--error))]/10 transition-colors disabled:opacity-50"
            data-testid={`uninstall-btn-${server.id}`}
          >
            Uninstall
          </button>
        ) : (
          <button
            onClick={(e) => {
              e.stopPropagation();
              // Install from the details, where what it runs is shown.
              onViewDetails(server);
            }}
            disabled={isLoading}
            className="px-4 py-1.5 text-sm rounded-lg bg-[rgb(var(--primary))] text-[rgb(var(--primary-foreground))]
                       hover:bg-[rgb(var(--primary-hover))] transition-colors disabled:opacity-50"
            data-testid={`install-btn-${server.id}`}
          >
            Install
          </button>
        )}
      </div>

    </div>
  );
}
