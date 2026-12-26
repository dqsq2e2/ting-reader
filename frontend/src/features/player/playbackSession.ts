import { readApiError } from '../../core/api/errors.ts';

export interface HlsPlaybackInfo {
  session_id: string;
  playlist_url: string;
  start_offset?: number;
  playback_time?: number;
}

export type SourceAudioResolution =
  | { kind: 'direct'; url: string }
  | { kind: 'proxy' }
  | { kind: 'legacy' }
  | { kind: 'failed'; message?: string };

export function canTranscodeAfterMediaFailure(online: boolean, code?: number): boolean {
  // An online media element can report either 2 or 4 after an HTTP failure.
  // Only code 3 confirms that it received media and failed to decode it.
  return !online || code === 3;
}

/**
 * Embedded WebViews (fnOS Android/iOS APP) and Safari tie play() to user
 * activation and can suspend background async fetch/render cycles between
 * chapters. Keep audio flowing directly on the single <audio> element there.
 */
export function shouldSkipAsyncSourceResolver(options: {
  isAppleMobile: boolean;
  isAppleVendor: boolean;
  isEmbeddedWebView: boolean;
  isElectron: boolean;
}): boolean {
  return (
    options.isAppleMobile
    || options.isAppleVendor
    || options.isEmbeddedWebView
    || options.isElectron
  );
}

/**
 * Only server-side transcode streams (FFmpeg MP3) honor the `seek` query
 * parameter; native HTTP Range streams ignore it, and appending it causes
 * unnecessary URL churn and <audio> reloads.
 */
export function shouldAppendStreamSeekParam(options: {
  forPreload: boolean;
  shouldTranscode: boolean;
  shouldUseHls: boolean;
  seekOffset: number;
}): boolean {
  return (
    !options.forPreload
    && options.shouldTranscode
    && !options.shouldUseHls
    && Number.isFinite(options.seekOffset)
    && options.seekOffset > 0
  );
}

export type ChapterHandoverPlan =
  | { mode: 'direct'; url: string; resumeAbsoluteSec: number }
  | { mode: 'defer' };

export function planSynchronousChapterHandover(options: {
  stopAfterThis: boolean;
  canDirectHandover: boolean;
  nextUrl: string;
  nextChapterStartSec?: number;
  nextChapterDurationSec?: number;
  nextChapterProgressSec?: number;
  skipIntroSec?: number;
  skipOutroSec?: number;
}): ChapterHandoverPlan {
  if (options.stopAfterThis || !options.canDirectHandover || !options.nextUrl) {
    return { mode: 'defer' };
  }
  const duration = options.nextChapterDurationSec ?? 0;
  const rawProgress = options.nextChapterProgressSec ?? 0;
  const isFinished = rawProgress > 0 && duration > 0 && rawProgress / duration >= 0.95;
  const storedPos = isFinished ? 0 : Math.max(0, rawProgress);
  const resumeRelative = chapterResumePosition(
    storedPos,
    duration,
    options.skipIntroSec ?? 0,
    options.skipOutroSec ?? 0,
  );
  const startSec = Math.max(0, options.nextChapterStartSec ?? 0);
  return {
    mode: 'direct',
    url: options.nextUrl,
    resumeAbsoluteSec: startSec + resumeRelative,
  };
}

export async function resolveSourceAudio(
  request: string,
  signal: AbortSignal,
  send: typeof fetch = fetch,
): Promise<SourceAudioResolution> {
  const response = await send(request, {
    signal,
    redirect: 'manual',
    credentials: 'same-origin',
    headers: { Accept: 'application/json' },
  });
  const marked = response.headers.get('x-ting-source-resolve') === '1';
  const isJson = response.headers.get('content-type')?.split(';')[0].trim() === 'application/json';
  if (!isJson) {
    void response.body?.cancel().catch(() => {});
    // Old servers can return the media or a redirect. An HTTP failure is
    // terminal for this attempt even when a gateway omits the resolver header.
    const redirect = response.type === 'opaqueredirect'
      || (response.status >= 300 && response.status < 400);
    return !marked && (redirect || (response.ok && response.status !== 204))
      ? { kind: 'legacy' }
      : { kind: 'failed' };
  }
  const result: unknown = await response.json();
  if (!response.ok) return { kind: 'failed', message: readApiError(result)?.message };
  if (!result || typeof result !== 'object' || !('url' in result)) return { kind: 'failed' };
  if (result.url === null) return { kind: 'proxy' };
  if (typeof result.url === 'string' && /^https?:\/\//i.test(result.url)) {
    return { kind: 'direct', url: result.url };
  }
  return { kind: 'failed' };
}

export const chapterIntroPosition = (intro: number, outro: number, duration: number) => {
  const safeIntro = Number.isFinite(intro) ? Math.max(0, intro) : 0;
  const safeOutro = Number.isFinite(outro) ? Math.max(0, outro) : 0;
  return duration > 0 && duration <= safeIntro + safeOutro ? 0 : safeIntro;
};

export const isChapterOutro = (position: number, duration: number, intro: number, outro: number) =>
  Number.isFinite(position) && Number.isFinite(duration) && outro > 0
  && duration > Math.max(0, intro) + outro && position >= duration - outro;

export const chapterResumePosition = (position: number, duration: number, intro: number, outro: number) => {
  const start = chapterIntroPosition(intro, outro, duration);
  const resume = Number.isFinite(position) ? Math.max(start, position) : start;
  return duration > 0 && (duration - resume < 2 || resume / duration > 0.99) ? start : resume;
};

/** A native seek may be ignored until decoding is ready. Keep the requested
 * position until a later media event confirms it, never restoring an old source. */
export class PendingMediaSeek {
  private target: { source: string; time: number } | null = null;

  request(source: string, time: number) {
    this.target = Number.isFinite(time) && time >= 0 ? { source, time } : null;
  }

  cancel() { this.target = null; }

  apply(source: string, media: Pick<HTMLMediaElement, 'currentTime' | 'readyState' | 'seeking'>) {
    const target = this.target;
    if (!target) return true;
    if (target.source !== source) { this.cancel(); return true; }
    if (media.readyState < 1 || media.seeking) return false;
    if (Math.abs(media.currentTime - target.time) <= 0.5) {
      if (media.readyState < 3) return false;
      this.cancel();
      return true;
    }
    try { media.currentTime = target.time; } catch { /* Retry on readiness. */ }
    return false;
  }
}

/** WebKit can dispatch pause before ended. Recheck after the media events
 * settle, and ignore a pause from a resource that has already been replaced. */
export function settledPauseAction(
  media: Pick<HTMLMediaElement, 'paused' | 'ended'>,
  switching: boolean, playing: boolean, expected: number, current: number,
) {
  if (switching || !playing || expected !== current || !media.paused) return 'ignore';
  return media.ended ? 'advance' : 'pause';
}

/** The same chapter can emit both a segment boundary and a native ended event. */
export class ChapterAdvance {
  private claimedRevision = -1;

  claim(expectedRevision: number, currentRevision: number, playing: boolean) {
    if (!playing || expectedRevision !== currentRevision || this.claimedRevision === currentRevision) return false;
    this.claimedRevision = currentRevision;
    return true;
  }
}

/** Minute and episode limits are mutually exclusive. Absolute deadlines
 * survive throttled browser timers, while paused time never consumes minutes. */
export class PlaybackSleep {
  private deadline: number | null = null;
  private pausedAt: number | null = null;
  private remainingEpisodes: number | null = null;

  startSeconds(seconds: number, playing: boolean, now = Date.now()) {
    if (!Number.isFinite(seconds) || seconds <= 0) return;
    this.cancel();
    this.deadline = now + seconds * 1000;
    this.pausedAt = playing ? null : now;
  }

  startEpisodes(episodes: number) {
    if (!Number.isInteger(episodes) || episodes <= 0) return;
    this.cancel();
    this.remainingEpisodes = episodes;
  }

  setPlaying(playing: boolean, now = Date.now()) {
    if (this.deadline === null) return;
    if (!playing && this.pausedAt === null) this.pausedAt = now;
    else if (playing && this.pausedAt !== null) {
      this.deadline += now - this.pausedAt;
      this.pausedAt = null;
    }
  }

  snapshot(now = Date.now()) {
    return { seconds: this.deadline === null ? null
      : Math.max(0, Math.ceil((this.deadline - (this.pausedAt ?? now)) / 1000)),
      episodes: this.remainingEpisodes };
  }

  expired(now = Date.now()) {
    if (this.pausedAt !== null || this.snapshot(now).seconds !== 0) return false;
    this.cancel();
    return true;
  }

  chapterEnded() {
    if (this.remainingEpisodes === null) return false;
    if (--this.remainingEpisodes > 0) return false;
    this.cancel();
    return true;
  }

  cancel() {
    this.deadline = null;
    this.pausedAt = null;
    this.remainingEpisodes = null;
  }
}

export interface HlsTransport {
  create(): Promise<HlsPlaybackInfo>;
  seek(session: string, position: number): Promise<HlsPlaybackInfo>;
  touch(session: string): Promise<unknown>;
  release(session: string, pageClosing: boolean): Promise<unknown>;
}

const validateInfo = (info: HlsPlaybackInfo, requireSession: boolean) => {
  if (!info || typeof info.playlist_url !== 'string' || !info.playlist_url
    || requireSession && (typeof info.session_id !== 'string' || !info.session_id)
    || [info.start_offset, info.playback_time].some(
      (value) => value !== undefined && (!Number.isFinite(value) || value < 0),
    )) {
    throw new Error('Invalid HLS playback response');
  }
  return info;
};

/** Owns one chapter's server session, heartbeat and serialized seeks.
 * Disposed owners release late creation responses and never publish late seeks.
 */
export class HlsPlaybackSession {
  private disposed = false;
  private session: string | null = null;
  private heartbeat: ReturnType<typeof setInterval> | undefined;
  private seekRevision = 0;
  private seekQueue: Promise<void> = Promise.resolve();
  private released = false;
  private opening: Promise<HlsPlaybackInfo | null> | null = null;
  private heartbeatPending = false;
  private pageClosing = false;
  private readonly transport: HlsTransport;
  private readonly onHeartbeatFailure: (error: unknown) => void;
  private readonly heartbeatMs: number;

  constructor(
    transport: HlsTransport,
    onHeartbeatFailure: (error: unknown) => void,
    heartbeatMs = 30_000,
  ) {
    this.transport = transport;
    this.onHeartbeatFailure = onHeartbeatFailure;
    this.heartbeatMs = heartbeatMs;
  }

  open(): Promise<HlsPlaybackInfo | null> {
    if (this.disposed) return Promise.resolve(null);
    this.opening ??= this.create();
    return this.opening;
  }

  private async create(): Promise<HlsPlaybackInfo | null> {
    const info = await this.transport.create();
    // A malformed response can still own server resources.
    if (typeof info?.session_id === 'string' && info.session_id) {
      this.session = info.session_id;
    }
    if (this.disposed) {
      this.release(this.pageClosing);
      return null;
    }
    try {
      validateInfo(info, true);
    } catch (error) {
      this.release(false);
      throw error;
    }
    this.heartbeat = setInterval(() => {
      if (!this.disposed && this.session && !this.heartbeatPending) {
        this.heartbeatPending = true;
        void this.transport.touch(this.session).catch((error: unknown) => {
          if (!this.disposed) this.onHeartbeatFailure(error);
        }).finally(() => {
          this.heartbeatPending = false;
        });
      }
    }, this.heartbeatMs);
    return info;
  }

  cancelSeek() {
    this.seekRevision++;
  }

  seek(position: number): Promise<HlsPlaybackInfo | null> {
    if (!Number.isFinite(position) || position < 0) {
      return Promise.reject(new Error('Invalid seek position'));
    }
    const revision = ++this.seekRevision;
    let result: HlsPlaybackInfo | null = null;
    const request = this.seekQueue.then(async () => {
      if (this.disposed || revision !== this.seekRevision || !this.session) return;
      const info = await this.transport.seek(this.session, position);
      if (this.disposed || revision !== this.seekRevision) return;
      result = validateInfo(info, false);
    });
    this.seekQueue = request.catch(() => {});
    return request.then(() => result);
  }

  dispose(pageClosing = false) {
    this.disposed = true;
    this.pageClosing ||= pageClosing;
    this.cancelSeek();
    clearInterval(this.heartbeat);
    this.heartbeat = undefined;
    this.release(pageClosing);
  }

  private release(pageClosing: boolean) {
    if (!this.session || this.released) return;
    this.released = true;
    void this.transport.release(this.session, pageClosing).catch(() => {});
  }
}
