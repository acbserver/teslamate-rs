import { safeGetItem, safeSetItem, type StorageLike } from './storage';

export const CHUNK_RELOAD_TS_KEY = 'tm-chunk-reload-at';
export const CHUNK_RELOAD_COOLDOWN_MS = 15_000;
const CACHE_BUST_PARAM = '_tm_v';

let inMemoryLastReloadMs = 0;

function getDefaultSessionStorage(): StorageLike | null {
  try {
    return typeof window !== 'undefined' && window.sessionStorage ? window.sessionStorage : null;
  } catch {
    return null;
  }
}

export function isChunkLoadError(err: unknown): boolean {
  if (!err) return false;
  const name =
    typeof err === 'object' && 'name' in err && typeof (err as { name?: unknown }).name === 'string'
      ? (err as { name: string }).name
      : '';
  const msg =
    typeof err === 'string'
      ? err
      : typeof err === 'object' &&
        'message' in err &&
        typeof (err as { message?: unknown }).message === 'string'
      ? (err as { message: string }).message
      : String(err);
  if (name === 'ChunkLoadError') return true;
  return /Failed to fetch dynamically imported module|Importing a module script failed|error loading dynamically imported module|Unable to preload CSS|Failed to load module script|Loading (?:CSS )?chunk [\w-]+ failed/i.test(
    msg
  );
}

export function normalizeEntryAssetName(src: string | null | undefined): string | null {
  if (!src || typeof src !== 'string') return null;
  const clean = src.trim().split('#')[0]?.split('?')[0] ?? '';
  if (!clean) return null;
  const parts = clean.split('/').filter(Boolean);
  const base = parts[parts.length - 1] ?? '';
  return /\.(?:m?js)$/i.test(base) ? base : null;
}

export function extractModuleEntryAsset(html: string): string | null {
  if (!html || typeof html !== 'string') return null;
  const scriptTags = html.match(/<script\b[^>]*>/gi);
  if (!scriptTags) return null;
  for (const tag of scriptTags) {
    if (!/\btype\s*=\s*["']module["']/i.test(tag)) continue;
    const mSrc = /\bsrc\s*=\s*["']([^"']+)["']/i.exec(tag);
    const asset = normalizeEntryAssetName(mSrc?.[1]);
    if (asset) return asset;
  }
  return null;
}

export function getRunningEntryAsset(): string | null {
  if (typeof document === 'undefined' || typeof document.querySelectorAll !== 'function') {
    return null;
  }
  const scripts = document.querySelectorAll('script[type="module"][src]');
  for (let i = 0; i < scripts.length; i++) {
    const el = scripts[i] as HTMLScriptElement;
    const asset = normalizeEntryAssetName(el.getAttribute('src') || el.src);
    if (asset) return asset;
  }
  return null;
}

export function canTriggerChunkReload(
  nowMs = Date.now(),
  store: StorageLike | null = getDefaultSessionStorage(),
  memLastMs = inMemoryLastReloadMs
): boolean {
  if (!Number.isFinite(nowMs)) return false;
  if (memLastMs > 0 && nowMs - memLastMs < CHUNK_RELOAD_COOLDOWN_MS) {
    return false;
  }
  const raw = safeGetItem(CHUNK_RELOAD_TS_KEY, store);
  if (raw) {
    const prev = Number(raw);
    if (Number.isFinite(prev) && prev > 0 && nowMs - prev < CHUNK_RELOAD_COOLDOWN_MS) {
      return false;
    }
  }
  return true;
}

export function markChunkReloadTriggered(
  nowMs = Date.now(),
  store: StorageLike | null = getDefaultSessionStorage()
): void {
  if (!Number.isFinite(nowMs)) return;
  inMemoryLastReloadMs = nowMs;
  safeSetItem(CHUNK_RELOAD_TS_KEY, String(Math.trunc(nowMs)), store);
}

export async function detectServerBuildSkew(
  runningAsset: string | null,
  fetchHtml: (bustCache: boolean) => Promise<string | null>
): Promise<'none' | 'reload' | 'bust_reload'> {
  if (!runningAsset) return 'none';
  const freshHtml = await fetchHtml(true).catch(() => null);
  const liveAsset = freshHtml ? extractModuleEntryAsset(freshHtml) : null;
  if (!liveAsset || liveAsset === runningAsset) {
    return 'none';
  }
  const plainHtml = await fetchHtml(false).catch(() => null);
  const plainAsset = plainHtml ? extractModuleEntryAsset(plainHtml) : null;
  return plainAsset === liveAsset ? 'reload' : 'bust_reload';
}

async function fetchLiveShellHtml(bustCache: boolean): Promise<string | null> {
  if (typeof window === 'undefined' || typeof fetch !== 'function') return null;
  try {
    const url = new URL('./', window.location.href);
    if (bustCache) {
      url.searchParams.set(CACHE_BUST_PARAM, String(Date.now()));
    }
    const res = await fetch(url.toString(), {
      method: 'GET',
      cache: 'no-store',
      credentials: 'same-origin',
      headers: { Accept: 'text/html' },
    });
    if (!res.ok) return null;
    return await res.text();
  } catch {
    return null;
  }
}

function performAppReload(bustCache: boolean, nowMs: number): boolean {
  if (typeof window === 'undefined') return false;
  markChunkReloadTriggered(nowMs);
  if (bustCache) {
    try {
      const nextUrl = new URL(window.location.href);
      nextUrl.searchParams.set(CACHE_BUST_PARAM, String(Math.trunc(nowMs)));
      window.location.replace(nextUrl.toString());
      return true;
    } catch {
      // fall through to standard reload
    }
  }
  window.location.reload();
  return true;
}

export async function tryRecoverStaleChunk(
  err: unknown,
  forceOnUnverifiedChunkError = false
): Promise<boolean> {
  if (typeof window === 'undefined' || !isChunkLoadError(err)) return false;
  if (typeof navigator !== 'undefined' && navigator.onLine === false) return false;

  const nowMs = Date.now();
  if (!canTriggerChunkReload(nowMs)) return false;

  const runningAsset = getRunningEntryAsset();
  const skew = await detectServerBuildSkew(runningAsset, fetchLiveShellHtml);
  if (skew === 'reload') {
    return performAppReload(false, nowMs);
  }
  if (skew === 'bust_reload') {
    return performAppReload(true, nowMs);
  }
  if (forceOnUnverifiedChunkError) {
    return performAppReload(true, nowMs);
  }
  return false;
}

let preloadRecoveryInstalled = false;

export function installChunkPreloadRecovery(): void {
  if (preloadRecoveryInstalled || typeof window === 'undefined') return;
  preloadRecoveryInstalled = true;

  // Strip one-shot cache-busting query param while preserving pathname, other params, and hash route.
  try {
    const curUrl = new URL(window.location.href);
    if (curUrl.searchParams.has(CACHE_BUST_PARAM)) {
      curUrl.searchParams.delete(CACHE_BUST_PARAM);
      window.history.replaceState(
        window.history.state,
        '',
        `${curUrl.pathname}${curUrl.search}${curUrl.hash}`
      );
    }
  } catch {
    // ignore malformed URL environments
  }

  window.addEventListener('vite:preloadError', (ev: Event) => {
    const payload = (ev as CustomEvent<unknown>).detail ?? (ev as { payload?: unknown }).payload;
    const err = payload ?? new Error('Unable to preload CSS');
    if (canTriggerChunkReload()) {
      ev.preventDefault();
      void tryRecoverStaleChunk(err, true);
    }
  });
}

export interface ChunkLoadOptions {
  background?: boolean;
  manualRetry?: boolean;
}

export interface ChunkLoader<T> {
  getCached: () => T | null;
  load: (opts?: ChunkLoadOptions) => Promise<T>;
  preload: () => void;
}

export function createChunkLoader<T>(
  importer: () => Promise<T>,
  recoverFn: (err: unknown, force: boolean) => Promise<boolean> = tryRecoverStaleChunk
): ChunkLoader<T> {
  let cached: T | null = null;
  let pending: Promise<T> | null = null;

  const load = (opts?: ChunkLoadOptions): Promise<T> => {
    if (cached !== null) return Promise.resolve(cached);
    const background = Boolean(opts?.background);
    const manualRetry = Boolean(opts?.manualRetry);

    if (!pending) {
      pending = importer()
        .then((mod) => {
          cached = mod;
          return mod;
        })
        .catch((err) => {
          pending = null;
          throw err;
        });
    }

    return pending.catch(async (err) => {
      if (background) {
        throw err;
      }
      const reloading = await recoverFn(err, manualRetry).catch(() => false);
      if (reloading) {
        // Hold pending state briefly while browser navigates so UI does not flash an error card.
        return await new Promise<T>((_resolve, reject) => {
          setTimeout(() => reject(err), 4000);
        });
      }
      throw err;
    });
  };

  return {
    getCached: () => cached,
    load,
    preload: () => {
      load({ background: true }).catch(() => {});
    },
  };
}
