import type { TimeRangeQuery } from './api';
import type { Lang } from './i18n';

export const VALID_RANGE_PRESETS = [
  '6h',
  '12h',
  '24h',
  '7d',
  '30d',
  '90d',
  '6M',
  '1y',
  'all',
] as const;

export type ValidRangePreset = (typeof VALID_RANGE_PRESETS)[number];

const VALID_PRESET_SET = new Set<string>(VALID_RANGE_PRESETS);

/** Earliest epoch anchor for 'all' queries (matches backend 2008-01-01T00:00:00Z). */
export const ALL_TIME_EPOCH_MS = Date.UTC(2008, 0, 1, 0, 0, 0, 0);

/** Dashboards/views with fixed lifetime or dedicated period controls (no top TimeRangeBar). */
export const STATIC_LIFETIME_DASH_UIDS = new Set<string>([
  'monthly-report',
  'journeys',
  'year-review',
  'jchmRiqUfXgTM',
  'jchmDbInfo',
]);

/**
 * Compile-time default preset for every built-in dashboard so frame 0 renders
 * with the exact active preset highlighted and zero async flash or cross-page leakage.
 */
export const BUILTIN_DASH_DEFAULT_PRESETS: Readonly<Record<string, ValidRangePreset>> = {
  // Daily / activity / log dashboards -> 12h fast default
  Y8upc6ZRk: '12h', // Drives
  TSmNYvRRk: '12h', // Charges
  kOuP_Fggz: '12h', // Overview
  FkUpJpQZk: '12h', // Trip
  SUBgwtigz: '12h', // Timeline
  xo4BNRkZz: '12h', // States
  zhHx2Fggk: '12h', // Vampire Drain
  RG_DxSmgk: '12h', // Visited
  'teslamate-temperatures': '12h', // Temperatures

  // Detail picker dashboards -> 30d picker window
  zm7wN6Zgz: '30d', // Drive Details
  BHhxFeZRz: '30d', // Charge Details

  // Medium-horizon (6-month) analytical dashboards
  WopVO_mgz: '6M', // Charge Level
  NjtMTFggz: '6M', // Mileage
  riqUfXgRz: '6M', // Projected Range

  // Annual (1-year) analytical dashboards
  _7WkNSyWk: '1y', // Drive Stats
  fu4SiQgWz: '1y', // Efficiency
  'ZzhF-aRWz': '1y', // Locations
  lBIoQIggk: '1y', // Drives - Dutch tax
  'teslamate-tire-pressure': '1y', // Tire Pressure

  // Full-history analytical dashboards
  '-pkIkhmRz': 'all', // Charging Stats
  '1EZnXszMk': 'all', // Statistics
  IiC07mgWz: 'all', // Updates
};

/** Backwards-compatible export of daily 12h default dashboard UIDs. */
export const DAILY_DEFAULT_12H_UIDS = new Set<string>(
  Object.entries(BUILTIN_DASH_DEFAULT_PRESETS)
    .filter(([, preset]) => preset === '12h')
    .map(([uid]) => uid)
);

/** Ephemeral single-record / vehicle variables that must NOT be persisted as sticky page filters. */
const EPHEMERAL_TEMPLATE_VARS = new Set<string>([
  'car_id',
  'drive_id',
  'charging_process_id',
]);

export const DASH_RANGES_STORAGE_KEY = 'tm-dash-time-ranges';
export const LEGACY_LAST_PRESET_STORAGE_KEY = 'tm-dash-last-range';
export const DASH_VARS_STORAGE_KEY = 'tm-dash-filter-vars';
export const REPORT_MONTH_STORAGE_KEY = 'tm-report-month';
export const REVIEW_YEAR_STORAGE_KEY = 'tm-review-years';

export interface StorageLike {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem?(key: string): void;
}

interface StoredRangeEntry {
  range?: string;
  from?: string;
  to?: string;
}

export interface ResolvedTimeRange {
  isCustom: boolean;
  presetKey: ValidRangePreset;
  from_ms: number;
  to_ms: number;
  from_iso: string;
  to_iso: string;
  customFromRaw?: string;
  customToRaw?: string;
}

function defaultStorage(): StorageLike | null {
  try {
    return typeof localStorage !== 'undefined' ? localStorage : null;
  } catch {
    return null;
  }
}

function readJsonMap<T>(storage: StorageLike | null, key: string): Record<string, T> {
  if (!storage) return {};
  try {
    const raw = storage.getItem(key);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
      return parsed as Record<string, T>;
    }
  } catch {
    // Ignore malformed or blocked storage data
  }
  return {};
}

function writeJsonMap<T>(storage: StorageLike | null, key: string, map: Record<string, T>): void {
  if (!storage) return;
  try {
    storage.setItem(key, JSON.stringify(map));
  } catch {
    // Ignore quota / security errors
  }
}

export function isValidRangePreset(val?: string | null): val is ValidRangePreset {
  return Boolean(val && VALID_PRESET_SET.has(val));
}

function presetDurationMs(preset: ValidRangePreset): number | null {
  switch (preset) {
    case '6h':
      return 6 * 3600_000;
    case '12h':
      return 12 * 3600_000;
    case '24h':
      return 24 * 3600_000;
    case '7d':
      return 7 * 86400_000;
    case '30d':
      return 30 * 86400_000;
    case '90d':
      return 90 * 86400_000;
    case '6M':
      return 180 * 86400_000;
    case '1y':
      return 365 * 86400_000;
    case 'all':
      return null;
  }
}

/**
 * Maps any Grafana relative `time.from` expression (e.g. `now-12h`, `now-2d`, `now-3M`, `now-10y`)
 * to the canonical `ValidRangePreset` button key.
 */
export function mapTimeFromToPresetKey(timeFrom?: string | null): ValidRangePreset | undefined {
  if (!timeFrom) return undefined;
  const r = timeFrom.trim().replace(/^now-/, '').trim();
  if (!r) return undefined;
  if (isValidRangePreset(r)) return r;
  if (r === '3M') return '90d';

  const m = /^(\d+)([smhdwMy])$/.exec(r);
  if (!m) return undefined;
  const n = Number(m[1]);
  if (!Number.isFinite(n) || n <= 0) return undefined;
  const unit = m[2];
  if (unit === 'y') {
    return n <= 1 ? '1y' : 'all';
  }
  const hours =
    unit === 's'
      ? n / 3600
      : unit === 'm'
      ? n / 60
      : unit === 'h'
      ? n
      : unit === 'd'
      ? n * 24
      : unit === 'w'
      ? n * 7 * 24
      : n * 30 * 24;
  if (hours <= 6) return '6h';
  if (hours <= 12) return '12h';
  if (hours <= 24) return '24h';
  if (hours <= 7 * 24) return '7d';
  if (hours <= 30 * 24) return '30d';
  if (hours <= 90 * 24) return '90d';
  if (hours <= 180 * 24) return '6M';
  if (hours <= 365 * 24) return '1y';
  return 'all';
}

/**
 * Always returns a valid `ValidRangePreset` for any built-in or custom dashboard.
 */
export function resolveDefaultRangeKey(
  uid: string,
  dashTimeFrom?: string | null
): ValidRangePreset {
  const builtin = BUILTIN_DASH_DEFAULT_PRESETS[uid];
  if (builtin) return builtin;
  return mapTimeFromToPresetKey(dashTimeFrom) ?? '30d';
}

/**
 * Single authoritative date/timestamp parser for custom time bounds, URL params,
 * `<input type="datetime-local">`, and CSV export filters.
 */
export function parseBoundDateMs(
  raw: string | number | undefined | null,
  endOfDay = false
): number | undefined {
  if (raw == null) return undefined;
  if (typeof raw === 'number') {
    if (!Number.isFinite(raw)) return undefined;
    return Math.abs(raw) < 1e11 ? Math.round(raw * 1000) : Math.round(raw);
  }
  const s = raw.trim();
  if (!s) return undefined;

  if (/^-?\d{10,13}$/.test(s)) {
    const n = Number(s);
    if (!Number.isFinite(n)) return undefined;
    const digits = s.startsWith('-') ? s.length - 1 : s.length;
    const ms = digits <= 10 ? n * 1000 : n;
    return Number.isFinite(ms) ? ms : undefined;
  }

  const dateOnly = /^(\d{4})-(\d{2})-(\d{2})$/.exec(s);
  if (dateOnly) {
    const d = new Date(
      Number(dateOnly[1]),
      Number(dateOnly[2]) - 1,
      Number(dateOnly[3]),
      endOfDay ? 23 : 0,
      endOfDay ? 59 : 0,
      endOfDay ? 59 : 0,
      endOfDay ? 999 : 0
    );
    const ms = d.getTime();
    return Number.isFinite(ms) ? ms : undefined;
  }

  const naiveDt = /^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,3}))?)?$/.exec(s);
  if (naiveDt) {
    const hasSec = naiveDt[6] != null;
    const d = new Date(
      Number(naiveDt[1]),
      Number(naiveDt[2]) - 1,
      Number(naiveDt[3]),
      Number(naiveDt[4]),
      Number(naiveDt[5]),
      hasSec ? Number(naiveDt[6]) : endOfDay ? 59 : 0,
      naiveDt[7] != null ? Number(naiveDt[7].padEnd(3, '0')) : !hasSec && endOfDay ? 999 : 0
    );
    const ms = d.getTime();
    return Number.isFinite(ms) ? ms : undefined;
  }

  const dt = new Date(s);
  const ms = dt.getTime();
  return Number.isFinite(ms) ? ms : undefined;
}

function pad2(n: number): string {
  return String(n).padStart(2, '0');
}

export function formatLocalDatetimeInput(ms: number): string {
  const d = new Date(ms);
  if (!Number.isFinite(d.getTime())) return '';
  return `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}T${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

export function toLocalDatetimeInputValue(raw: string | undefined, endOfDay: boolean): string {
  if (!raw) return '';
  const s = raw.trim();
  if (!s) return '';
  if (/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/.test(s)) return s;
  const ms = parseBoundDateMs(s, endOfDay);
  return ms != null ? formatLocalDatetimeInput(ms) : '';
}

export function formatBoundUtcIso(raw: string | undefined, endOfDay: boolean): string | undefined {
  const ms = parseBoundDateMs(raw, endOfDay);
  return ms != null ? new Date(ms).toISOString() : undefined;
}

export function isReversedTimeBounds(fromStr: string, toStr: string): boolean {
  const f = fromStr.trim();
  const t0 = toStr.trim();
  if (!f || !t0) return false;
  const fMs = parseBoundDateMs(f, false);
  const tMs = parseBoundDateMs(t0, true);
  return fMs != null && tMs != null && fMs > tMs;
}

/**
 * Normalizes arbitrary `TimeRangeQuery` inputs (including Grafana data-link tokens like
 * `{ from: "now-90d", to: "now" }`, `{ range: "3M" }`, or epoch millisecond strings).
 */
export function normalizeTimeRangeInput(
  input?: TimeRangeQuery | null
): TimeRangeQuery | null {
  if (!input) return null;
  const rawFrom = typeof input.from === 'string' ? input.from.trim() : '';
  const rawTo = typeof input.to === 'string' ? input.to.trim() : '';
  const rawRange = typeof input.range === 'string' ? input.range.trim() : '';

  // Relative Grafana URL expressions (`from=now-90d&to=now`) normalize cleanly to a preset
  if (rawFrom.startsWith('now-') && (!rawTo || rawTo === 'now')) {
    const mapped = mapTimeFromToPresetKey(rawFrom);
    if (mapped) {
      return input.nonce != null ? { range: mapped, nonce: input.nonce } : { range: mapped };
    }
  }

  if (rawFrom || rawTo) {
    const fMs = rawFrom ? parseBoundDateMs(rawFrom, false) : undefined;
    const tMs = rawTo && rawTo !== 'now' ? parseBoundDateMs(rawTo, true) : undefined;
    if (fMs == null && tMs == null) {
      if (rawRange) {
        const mapped = mapTimeFromToPresetKey(rawRange);
        if (mapped) {
          return input.nonce != null ? { range: mapped, nonce: input.nonce } : { range: mapped };
        }
      }
      return null;
    }
    const keepRaw = (raw: string, ms: number) =>
      /^\d{4}-\d{2}-\d{2}(?:[T ]\d{2}:\d{2}(?::\d{2}(?:\.\d{1,3})?)?)?$/.test(raw)
        ? raw.replace(' ', 'T')
        : /^-?\d{10,13}$/.test(raw)
        ? String(ms)
        : new Date(ms).toISOString();
    let normFrom = fMs != null ? keepRaw(rawFrom, fMs) : undefined;
    let normTo = tMs != null ? keepRaw(rawTo, tMs) : undefined;
    if (fMs != null && tMs != null && fMs > tMs) {
      const tmp = normFrom;
      normFrom = normTo;
      normTo = tmp;
    }
    return {
      ...(normFrom ? { from: normFrom } : {}),
      ...(normTo ? { to: normTo } : {}),
      ...(input.nonce != null ? { nonce: input.nonce } : {}),
    };
  }

  if (rawRange) {
    const mapped = mapTimeFromToPresetKey(rawRange);
    if (mapped) {
      return input.nonce != null ? { range: mapped, nonce: input.nonce } : { range: mapped };
    }
  }

  return null;
}

/**
 * Parses `range` / `from` / `to` from a Grafana data-link query string (`URLSearchParams`).
 */
export function parseTimeRangeFromSearchParams(
  params: URLSearchParams
): TimeRangeQuery | undefined {
  const range = params.get('range') || undefined;
  const from = params.get('from') || undefined;
  const to = params.get('to') || undefined;
  if (!range && !from && !to) return undefined;
  const normalized = normalizeTimeRangeInput({ range, from, to, nonce: Date.now() });
  return normalized ?? undefined;
}

/**
 * Resolves the initial `TimeRangeQuery` for a specific dashboard `uid`.
 * Strictly isolated per dashboard (`uid`): changing one dashboard NEVER alters another dashboard.
 * Always returns an explicit `{ range: ValidRangePreset }` or `{ from?, to? }` (never `{}`).
 */
export function resolveInitialTimeRange(
  uid: string,
  initialTimeRange?: TimeRangeQuery,
  dashTimeFrom?: string | null,
  storage: StorageLike | null = defaultStorage()
): TimeRangeQuery {
  const normalizedInit = normalizeTimeRangeInput(initialTimeRange);
  if (normalizedInit) {
    return normalizedInit;
  }

  const savedMap = readJsonMap<StoredRangeEntry>(storage, DASH_RANGES_STORAGE_KEY);
  const saved = savedMap[uid];
  if (saved && typeof saved === 'object') {
    const normalizedSaved = normalizeTimeRangeInput(saved);
    if (normalizedSaved) {
      return normalizedSaved;
    }
  }

  return { range: resolveDefaultRangeKey(uid, dashTimeFrom) };
}

export function hasPersistedTimeRange(
  uid: string,
  storage: StorageLike | null = defaultStorage()
): boolean {
  if (!uid) return false;
  const savedMap = readJsonMap<StoredRangeEntry>(storage, DASH_RANGES_STORAGE_KEY);
  return normalizeTimeRangeInput(savedMap[uid]) != null;
}

/**
 * Persists a user-selected time range strictly for `uid` without mutating any other dashboard.
 */
export function persistTimeRangeSelection(
  uid: string,
  next: TimeRangeQuery,
  storage: StorageLike | null = defaultStorage()
): TimeRangeQuery {
  const normalized = normalizeTimeRangeInput(next) ?? { range: resolveDefaultRangeKey(uid) };
  if (!storage || !uid) return normalized;

  const map = readJsonMap<StoredRangeEntry>(storage, DASH_RANGES_STORAGE_KEY);
  if (normalized.from || normalized.to) {
    map[uid] = {
      ...(normalized.from ? { from: normalized.from } : {}),
      ...(normalized.to ? { to: normalized.to } : {}),
    };
  } else if (isValidRangePreset(normalized.range)) {
    map[uid] = { range: normalized.range };
  }
  writeJsonMap(storage, DASH_RANGES_STORAGE_KEY, map);
  try {
    storage.removeItem?.(LEGACY_LAST_PRESET_STORAGE_KEY);
  } catch {
    // Ignore
  }
  return normalized;
}

/**
 * Clears any saved time-range override for `uid` and returns its canonical default range.
 */
export function resetPersistedTimeRange(
  uid: string,
  dashTimeFrom?: string | null,
  storage: StorageLike | null = defaultStorage()
): TimeRangeQuery {
  const fallback: TimeRangeQuery = {
    range: resolveDefaultRangeKey(uid, dashTimeFrom),
    nonce: Date.now(),
  };
  if (!storage || !uid) return fallback;
  const map = readJsonMap<StoredRangeEntry>(storage, DASH_RANGES_STORAGE_KEY);
  if (uid in map) {
    delete map[uid];
    writeJsonMap(storage, DASH_RANGES_STORAGE_KEY, map);
  }
  return fallback;
}

/**
 * Single authoritative calculation of `[from_ms, to_ms]` and UTC ISO bounds used simultaneously
 * by Grafana panel queries, detail dropdown pickers, data links, and CSV exports.
 */
export function resolveEffectiveTimeRange(
  tr: TimeRangeQuery,
  uid: string,
  dashTimeFrom?: string | null,
  nowMs = Date.now()
): ResolvedTimeRange {
  const defaultPreset = resolveDefaultRangeKey(uid, dashTimeFrom);
  const normalized = normalizeTimeRangeInput(tr);

  if (normalized && (normalized.from || normalized.to)) {
    const rawF = normalized.from ? parseBoundDateMs(normalized.from, false) : undefined;
    const rawT = normalized.to ? parseBoundDateMs(normalized.to, true) : undefined;
    let from_ms = rawF ?? ALL_TIME_EPOCH_MS;
    let to_ms = rawT ?? nowMs;
    if (from_ms > to_ms) {
      const tmp = from_ms;
      from_ms = to_ms;
      to_ms = tmp;
    }
    return {
      isCustom: true,
      presetKey: defaultPreset,
      from_ms,
      to_ms,
      from_iso: new Date(from_ms).toISOString(),
      to_iso: new Date(to_ms).toISOString(),
      customFromRaw: normalized.from,
      customToRaw: normalized.to,
    };
  }

  const presetKey =
    normalized?.range && isValidRangePreset(normalized.range) ? normalized.range : defaultPreset;
  const dur = presetDurationMs(presetKey);
  const from_ms = dur == null ? ALL_TIME_EPOCH_MS : nowMs - dur;
  const to_ms = nowMs;
  return {
    isCustom: false,
    presetKey,
    from_ms,
    to_ms,
    from_iso: new Date(from_ms).toISOString(),
    to_iso: new Date(to_ms).toISOString(),
  };
}

function fmtCompactBound(ms: number, includeYear: boolean): string {
  const d = new Date(ms);
  if (!Number.isFinite(d.getTime())) return '—';
  const md = `${pad2(d.getMonth() + 1)}-${pad2(d.getDate())} ${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  return includeYear ? `${d.getFullYear()}-${md}` : md;
}

/**
 * Formats the active time range for badges such as `CSV · 7天` or `CSV · 12-20 08:00 ~ 12-24 20:00`.
 */
export function formatTimeRangeLabel(
  resolved: ResolvedTimeRange,
  lang: Lang,
  translate: (lang: Lang, key: string) => string
): string {
  if (!resolved.isCustom) {
    return translate(lang, `range.${resolved.presetKey}`);
  }
  const sameYear =
    new Date(resolved.from_ms).getFullYear() === new Date(resolved.to_ms).getFullYear();
  const fText = resolved.customFromRaw
    ? fmtCompactBound(resolved.from_ms, !sameYear)
    : '...';
  const tText = resolved.customToRaw
    ? fmtCompactBound(resolved.to_ms, !sameYear)
    : lang === 'zh'
    ? '现在'
    : lang === 'es'
    ? 'ahora'
    : 'now';
  return `${fText} ~ ${tText}`;
}

// ---------------------------------------------------------------------------
// Per-Dashboard Toolbar Filter Variables & Report Period Memory
// ---------------------------------------------------------------------------

export function sanitizePersistedVars(
  vars: Record<string, string>
): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(vars)) {
    if (EPHEMERAL_TEMPLATE_VARS.has(k)) continue;
    if (typeof v === 'string' && k.length <= 64 && v.length <= 256) {
      out[k] = v;
    }
  }
  return out;
}

export function resolveSavedDashboardVars(
  uid: string,
  storage: StorageLike | null = defaultStorage()
): Record<string, string> {
  if (!uid) return {};
  const map = readJsonMap<Record<string, string>>(storage, DASH_VARS_STORAGE_KEY);
  const saved = map[uid];
  if (!saved || typeof saved !== 'object' || Array.isArray(saved)) return {};
  return sanitizePersistedVars(saved);
}

export function persistDashboardVars(
  uid: string,
  vars: Record<string, string>,
  storage: StorageLike | null = defaultStorage()
): void {
  if (!storage || !uid) return;
  const cleaned = sanitizePersistedVars(vars);
  const map = readJsonMap<Record<string, string>>(storage, DASH_VARS_STORAGE_KEY);
  if (Object.keys(cleaned).length === 0) {
    if (uid in map) {
      delete map[uid];
      writeJsonMap(storage, DASH_VARS_STORAGE_KEY, map);
    }
    return;
  }
  map[uid] = cleaned;
  writeJsonMap(storage, DASH_VARS_STORAGE_KEY, map);
}

export function resolveSavedReportMonth(
  storage: StorageLike | null = defaultStorage()
): string {
  const now = new Date();
  const fallback = `${now.getFullYear()}-${pad2(now.getMonth() + 1)}`;
  if (!storage) return fallback;
  try {
    const saved = storage.getItem(REPORT_MONTH_STORAGE_KEY)?.trim();
    if (saved && /^\d{4}-(0[1-9]|1[0-2])$/.test(saved)) {
      return saved;
    }
  } catch {
    // Ignore
  }
  return fallback;
}

export function persistReportMonth(
  month: string,
  storage: StorageLike | null = defaultStorage()
): void {
  if (!storage) return;
  const trimmed = month.trim();
  if (!/^\d{4}-(0[1-9]|1[0-2])$/.test(trimmed)) return;
  try {
    storage.setItem(REPORT_MONTH_STORAGE_KEY, trimmed);
  } catch {
    // Ignore
  }
}

export function resolveSavedReviewYear(
  carId: number,
  storage: StorageLike | null = defaultStorage()
): number | undefined {
  const map = readJsonMap<number>(storage, REVIEW_YEAR_STORAGE_KEY);
  const val = map[String(carId)];
  return typeof val === 'number' && Number.isInteger(val) && val >= 2008 && val <= 2100
    ? val
    : undefined;
}

export function persistReviewYear(
  carId: number,
  year: number,
  storage: StorageLike | null = defaultStorage()
): void {
  if (!Number.isInteger(year) || year < 2008 || year > 2100) return;
  const map = readJsonMap<number>(storage, REVIEW_YEAR_STORAGE_KEY);
  map[String(carId)] = year;
  writeJsonMap(storage, REVIEW_YEAR_STORAGE_KEY, map);
}
