const SW_RETIRED_RELOAD_KEY = 'ting_reader_gateway_sw_retired';

const normalizePrefix = (prefix: string) => prefix.replace(/\/+$/, '');

export function isGatewayRegistrationMatch(
  gatewayBasePath: string,
  scopeUrl: string,
  scriptUrls: Array<string | undefined | null> = [],
): boolean {
  const normalizedPrefix = normalizePrefix(gatewayBasePath);
  if (!normalizedPrefix) return false;
  const matchesPath = (rawUrl: string) => {
    try {
      const pathname = new URL(rawUrl, 'http://localhost').pathname.replace(/\/+$/, '');
      return pathname === normalizedPrefix || pathname.startsWith(`${normalizedPrefix}/`);
    } catch {
      return false;
    }
  };
  if (matchesPath(scopeUrl)) return true;
  return scriptUrls.some((url) => typeof url === 'string' && matchesPath(url));
}

export function isGatewayWorkboxCacheMatch(
  gatewayBasePath: string,
  cacheName: string,
): boolean {
  const normalizedPrefix = normalizePrefix(gatewayBasePath);
  if (!normalizedPrefix || !cacheName.startsWith('workbox-')) return false;
  return (
    cacheName.includes(`${normalizedPrefix}/`)
    || cacheName.endsWith(normalizedPrefix)
    || cacheName.includes(encodeURIComponent(normalizedPrefix))
  );
}

/**
 * Actively unregisters legacy Service Workers and deletes Workbox precaches
 * left behind under an fnOS gateway prefix (e.g. /app/ting-reader) so embedded
 * WebViews cannot stay trapped on stale cached bundles or login code.
 */
export async function retireGatewayServiceWorkers(gatewayBasePath: string): Promise<boolean> {
  const normalizedPrefix = normalizePrefix(gatewayBasePath);
  if (!normalizedPrefix || typeof window === 'undefined' || typeof navigator === 'undefined') {
    return false;
  }

  let retired = false;
  let controllerMatched = false;

  try {
    if ('serviceWorker' in navigator) {
      const controllerScriptUrl = navigator.serviceWorker.controller?.scriptURL ?? null;
      const registrations = await navigator.serviceWorker.getRegistrations();
      const matching = registrations.filter((reg) =>
        isGatewayRegistrationMatch(normalizedPrefix, reg.scope, [
          reg.active?.scriptURL,
          reg.waiting?.scriptURL,
          reg.installing?.scriptURL,
        ]),
      );

      for (const reg of matching) {
        if (
          controllerScriptUrl
          && (
            reg.active?.scriptURL === controllerScriptUrl
            || isGatewayRegistrationMatch(normalizedPrefix, reg.scope, [controllerScriptUrl])
          )
        ) {
          controllerMatched = true;
        }
        try {
          if (await reg.unregister()) {
            retired = true;
          }
        } catch {
          // Best-effort cleanup inside restricted WebViews.
        }
      }
    }
  } catch {
    // Ignore Service Worker API failures in restricted WebViews.
  }

  try {
    if ('caches' in window) {
      const keys = await window.caches.keys();
      for (const key of keys) {
        if (isGatewayWorkboxCacheMatch(normalizedPrefix, key)) {
          try {
            if (await window.caches.delete(key)) {
              retired = true;
            }
          } catch {
            // Best-effort cache cleanup.
          }
        }
      }
    }
  } catch {
    // Ignore Cache Storage API failures in restricted WebViews.
  }

  if (retired && controllerMatched) {
    try {
      if (window.sessionStorage.getItem(SW_RETIRED_RELOAD_KEY) !== normalizedPrefix) {
        window.sessionStorage.setItem(SW_RETIRED_RELOAD_KEY, normalizedPrefix);
        window.location.reload();
      }
    } catch {
      // If sessionStorage is blocked, avoid an infinite reload loop.
    }
  }

  return retired;
}
