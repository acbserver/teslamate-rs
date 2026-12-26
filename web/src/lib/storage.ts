/**
 * Crash-proof browser `localStorage` wrappers.
 * Safari Private Mode, Sandboxed WebViews / iframes, and quota-full storage
 * can throw `SecurityError` or `QuotaExceededError` even on property access
 * (`window.localStorage`) or `getItem` / `setItem` / `removeItem`.
 */

export interface StorageLike {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

function resolveDefaultStorage(): StorageLike | null {
  try {
    if (typeof globalThis !== 'undefined' && 'localStorage' in globalThis) {
      return (globalThis as any).localStorage ?? null;
    }
  } catch {
    return null;
  }
  return null;
}

export function safeGetItem(key: string, store?: StorageLike | null): string | null {
  try {
    const target = store === undefined ? resolveDefaultStorage() : store;
    return target ? target.getItem(key) : null;
  } catch {
    return null;
  }
}

export function safeSetItem(key: string, value: string, store?: StorageLike | null): boolean {
  try {
    const target = store === undefined ? resolveDefaultStorage() : store;
    if (!target) return false;
    target.setItem(key, value);
    return true;
  } catch {
    return false;
  }
}

export function safeRemoveItem(key: string, store?: StorageLike | null): boolean {
  try {
    const target = store === undefined ? resolveDefaultStorage() : store;
    if (!target) return false;
    target.removeItem(key);
    return true;
  } catch {
    return false;
  }
}

/**
 * Computes a lightweight structural topology signature of an ECharts option
 * (series count, types, names, axis layout, visualMap presence) so data-only
 * refreshes can update in place (`notMerge: false`) while structural changes
 * cleanly rebuild coordinate systems (`notMerge: true`).
 */
export function computeChartTopologySig(opt: any): string {
  if (!opt || typeof opt !== 'object') return 'empty';
  const toArr = (v: any): any[] => (Array.isArray(v) ? v : v ? [v] : []);
  const seriesSig = toArr(opt.series)
    .map(
      (s, idx) =>
        `${s?.type || 'line'}:${s?.id ?? s?.name ?? idx}:${s?.xAxisIndex ?? 0}:${s?.yAxisIndex ?? 0}:${s?.stack ?? ''}`
    )
    .join('|');
  const xSig = toArr(opt.xAxis)
    .map((a) => `${a?.type || 'category'}:${a?.position || ''}`)
    .join(',');
  const ySig = toArr(opt.yAxis)
    .map((a) => `${a?.type || 'value'}:${a?.position || ''}`)
    .join(',');
  const vmSig = toArr(opt.visualMap)
    .map((v) => `${v?.type || ''}:${v?.seriesIndex ?? ''}`)
    .join(',');
  const gridCount = toArr(opt.grid).length;
  return `g${gridCount};x[${xSig}];y[${ySig}];vm[${vmSig}];s[${seriesSig}]`;
}
