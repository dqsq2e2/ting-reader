import TrimApp, { type AppAuthResult } from '@trimjs/web-app';
import { getRuntimePath } from './runtimeUrl';

export const FNOS_AUTH_MESSAGE_TYPE = 'ting-reader:fnos-auth-result';
export const FNOS_AUTH_STATE_KEY = 'ting_reader_fnos_auth_state';

export type FnosAuthOutcome =
  | { status: 'success'; paths: string[] }
  | { status: 'opened'; state: string }
  | { status: 'cancel' }
  | { status: 'error'; message?: string };

const SHARED_SIDEBAR_GROUPS = [
  'myFiles',
  'otherShare',
  'external',
  'favorites',
  'storage',
] as const;

let sdkCache: { appName: string; instance: TrimApp } | null = null;

async function getReadySdk(appName: string): Promise<TrimApp> {
  if (!sdkCache || sdkCache.appName !== appName) {
    sdkCache = { appName, instance: new TrimApp({ appName }) };
  }
  await sdkCache.instance.ready();
  return sdkCache.instance;
}

function createAuthState(): string {
  const state = typeof crypto !== 'undefined' && 'randomUUID' in crypto
    ? crypto.randomUUID()
    : `${Date.now()}-${Math.random().toString(36).slice(2)}`;
  try {
    window.sessionStorage.setItem(FNOS_AUTH_STATE_KEY, state);
  } catch {
    // Embedded browsers may disable sessionStorage; postMessage still verifies origin.
  }
  return state;
}

export function readPendingFnosAuthState(): string | null {
  try {
    return window.sessionStorage.getItem(FNOS_AUTH_STATE_KEY);
  } catch {
    return null;
  }
}

export function clearPendingFnosAuthState(): void {
  try {
    window.sessionStorage.removeItem(FNOS_AUTH_STATE_KEY);
  } catch {
    // Ignore storage errors.
  }
}

export function parseFnosAuthCallback(input?: string): AppAuthResult {
  const sdk = new TrimApp();
  return sdk.parseAppAuthCallback(input ?? window.location.href);
}

export async function pickFnosSharedFolder(
  appName: string,
  options?: { title?: string; okText?: string },
): Promise<FnosAuthOutcome> {
  try {
    const sdk = await getReadySdk(appName);
    if (sdk.isStandaloneWeb) {
      const state = createAuthState();
      await sdk.openAppAuth(
        'pickSharedFile',
        {
          appName,
          sidebarGroup: [...SHARED_SIDEBAR_GROUPS],
          redirectUri: getRuntimePath('/fnos-auth-callback'),
          state,
        },
        {
          target: '_blank',
          features: 'width=750,height=630',
        },
      );
      return { status: 'opened', state };
    }

    const result = await sdk.pickSharedFile({
      title: options?.title,
      okText: options?.okText,
      sidebarGroup: [...SHARED_SIDEBAR_GROUPS],
    });
    if (!result) return { status: 'cancel' };
    if (result.code === 0) {
      const paths = Array.isArray(result.data)
        ? result.data.filter((item): item is string => typeof item === 'string')
        : [];
      return paths.length > 0 ? { status: 'success', paths } : { status: 'cancel' };
    }
    return { status: 'error', message: result.msg || undefined };
  } catch (error) {
    return {
      status: 'error',
      message: error instanceof Error ? error.message : undefined,
    };
  }
}

export async function authorizeFnosSharedFolder(
  appName: string,
  path: string,
): Promise<FnosAuthOutcome> {
  try {
    const sdk = await getReadySdk(appName);
    if (sdk.isStandaloneWeb) {
      const state = createAuthState();
      await sdk.openAppAuth(
        'authorizeSharedFile',
        {
          appName,
          path,
          redirectUri: getRuntimePath('/fnos-auth-callback'),
          state,
        },
        {
          target: '_blank',
          features: 'width=750,height=630',
        },
      );
      return { status: 'opened', state };
    }

    const result = await sdk.authorizeSharedFile(path);
    if (!result) return { status: 'cancel' };
    if (result.code === 0) {
      const data = result.data as unknown;
      if (Array.isArray(data)) {
        const paths = data.filter((item): item is string => typeof item === 'string');
        return paths.length > 0 ? { status: 'success', paths } : { status: 'cancel' };
      }
      if (data === true) {
        return { status: 'success', paths: [path] };
      }
      return { status: 'cancel' };
    }
    return { status: 'error', message: result.msg || undefined };
  } catch (error) {
    return {
      status: 'error',
      message: error instanceof Error ? error.message : undefined,
    };
  }
}
