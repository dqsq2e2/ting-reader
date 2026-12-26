// Player-specific platform helpers (browser / path detection)

export const isAppleMobileBrowser = (): boolean => {
  if (typeof navigator === 'undefined') return false;
  const ua = navigator.userAgent || '';
  const isiPhoneOrIPad = /iPad|iPhone|iPod/.test(ua);
  const isModernIPad = navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1;
  return isiPhoneOrIPad || isModernIPad;
};

export const isEmbeddedWebView = (): boolean => {
  if (typeof window !== 'undefined') {
    const win = window as Window & {
      flutter_inappwebview?: unknown;
      fnAppMessage?: unknown;
    };
    if (win.flutter_inappwebview || typeof win.fnAppMessage === 'function') {
      return true;
    }
  }
  if (typeof navigator === 'undefined') return false;
  const ua = navigator.userAgent || '';
  if (/\bwv\b|FNAppType\/|FNOS\//i.test(ua)) return true;
  if (isAppleMobileBrowser() && !/Safari\//i.test(ua)) return true;
  return false;
};

export const isStrmPath = (path?: string): boolean =>
  path?.toLowerCase().split('?')[0].endsWith('.strm') ?? false;

const hiddenMiniPlayerPathPrefixes = [
  '/admin',
  '/settings',
  '/plugin-pages',
  '/cache',
  '/backup',
  '/personalization',
  '/notifications',
  '/statistics',
  '/about',
];

export const isMiniPlayerHiddenPath = (pathname: string): boolean =>
  hiddenMiniPlayerPathPrefixes.some((path) => pathname.startsWith(path));
