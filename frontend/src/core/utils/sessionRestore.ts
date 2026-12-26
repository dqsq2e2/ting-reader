import { getGatewayBasePath } from './runtimeUrl.ts';

const SESSION_ID_KEY = 'ting_reader_browser_session_id';
const RESTORE_LOG_PREFIX = 'ting_reader_session_restore_logged:';
const TOKEN_COOKIE = 'ting_reader_token';

function sessionStorageOrNull() {
  try { return typeof window === 'undefined' ? null : window.sessionStorage; }
  catch { return null; }
}

function sessionValue(key: string) {
  try { return sessionStorageOrNull()?.getItem(key); } catch { return null; }
}

function storeSessionValue(key: string, value: string) {
  try { sessionStorageOrNull()?.setItem(key, value); } catch { /* Optional audit marker. */ }
}

export function getBrowserSessionId(): string {
  if (!sessionStorageOrNull()) {
    return '';
  }

  let sessionId = sessionValue(SESSION_ID_KEY);
  if (!sessionId) {
    sessionId = typeof crypto !== 'undefined' && 'randomUUID' in crypto
      ? crypto.randomUUID()
      : `${Date.now()}-${Math.random().toString(36).slice(2)}`;
    storeSessionValue(SESSION_ID_KEY, sessionId);
  }
  return sessionId;
}

function restoreLogKey(token: string): string {
  return `${RESTORE_LOG_PREFIX}${token.slice(-24)}`;
}

export function hasSessionRestoreLogged(token: string | null): boolean {
  if (!token || !sessionStorageOrNull()) {
    return false;
  }
  return sessionValue(restoreLogKey(token)) === getBrowserSessionId();
}

export function markSessionRestoreLogged(token: string | null): void {
  if (!token || !sessionStorageOrNull()) {
    return;
  }
  storeSessionValue(restoreLogKey(token), getBrowserSessionId());
}

export function clearSessionRestoreMarkers(): void {
  if (!sessionStorageOrNull()) {
    return;
  }

  try {
    const storage = sessionStorageOrNull();
    if (!storage) return;
    for (let i = storage.length - 1; i >= 0; i -= 1) {
      const key = storage.key(i);
      if (key?.startsWith(RESTORE_LOG_PREFIX)) storage.removeItem(key);
    }
  } catch { /* Storage can be disabled by an embedded browser. */ }
}

function writeAuthCookie(token: string, age: number, path = '/'): void {
  if (typeof document === 'undefined') return;
  try {
    document.cookie = `${TOKEN_COOKIE}=${encodeURIComponent(token)}; path=${path}; max-age=${age}; SameSite=Lax`;
  } catch { /* Authenticated API calls carry their own token. */ }
}

export function persistAuthCookie(token: string): void {
  writeAuthCookie(token, 2592000, '/');
}

export function clearAuthCookie(): void {
  const gatewayBasePath = getGatewayBasePath();
  if (gatewayBasePath) {
    writeAuthCookie('', 0, gatewayBasePath);
    writeAuthCookie('', 0, `${gatewayBasePath}/`);
  }
  writeAuthCookie('', 0, '/');
}
