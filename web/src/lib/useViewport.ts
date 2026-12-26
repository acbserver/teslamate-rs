import { useEffect, useState } from 'preact/hooks';

const MOBILE_QUERY = '(max-width: 768px)';
const listeners = new Set<(mobile: boolean) => void>();
let mq: MediaQueryList | null = null;
let cachedMobile = false;

function readInitialMobile(): boolean {
  if (typeof window === 'undefined') return false;
  if (window.matchMedia) return window.matchMedia(MOBILE_QUERY).matches;
  return window.innerWidth <= 768;
}

function attachSharedMediaListener(): boolean {
  if (typeof window === 'undefined') return false;
  if (!mq && window.matchMedia) {
    mq = window.matchMedia(MOBILE_QUERY);
    cachedMobile = mq.matches;
    mq.addEventListener?.('change', (ev) => {
      cachedMobile = ev.matches;
      listeners.forEach((fn) => fn(cachedMobile));
    });
  } else if (mq) {
    cachedMobile = mq.matches;
  } else {
    cachedMobile = window.innerWidth <= 768;
  }
  return cachedMobile;
}

/**
 * Shared module-level mobile viewport subscription so 20+ dashboard panels share
 * a single `MediaQueryList` listener instead of registering one listener per panel.
 */
export function useIsMobileViewport(): boolean {
  const [isMobile, setIsMobile] = useState<boolean>(readInitialMobile);

  useEffect(() => {
    const cur = attachSharedMediaListener();
    setIsMobile(cur);
    listeners.add(setIsMobile);
    return () => {
      listeners.delete(setIsMobile);
    };
  }, []);

  return isMobile;
}

/** Pure viewport classification helper exported for unit testing. */
export function isMobileWidth(widthPx: number): boolean {
  return Number.isFinite(widthPx) && widthPx <= 768;
}
