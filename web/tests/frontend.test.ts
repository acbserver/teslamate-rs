import test from 'node:test';
import assert from 'node:assert/strict';

import {
  applyGrafanaTransformations,
  applyValueMappings,
  compareGrafanaCellValues,
  formatGrafanaValue,
  joinFramesByField,
  mapGrafanaColorName,
  reduceValuesList,
  resolveFieldConfig,
  resolveGrafanaThresholdColor,
  resolveSemanticThresholdColor,
  toFiniteNumber,
} from '../src/lib/grafanaTransforms';
import { selectSeriesIndices, simplifyTrackPolyline } from '../src/lib/downsample';
import { gcj02ToWgs84, wgs84ToGcj02 } from '../src/lib/coords';
import { isMobileWidth } from '../src/lib/useViewport';
import {
  ALL_TIME_EPOCH_MS,
  BUILTIN_DASH_DEFAULT_PRESETS,
  formatTimeRangeLabel,
  hasPersistedTimeRange,
  mapTimeFromToPresetKey,
  normalizeTimeRangeInput,
  parseBoundDateMs,
  parseTimeRangeFromSearchParams,
  persistDashboardVars,
  persistReportMonth,
  persistReviewYear,
  persistTimeRangeSelection,
  resetPersistedTimeRange,
  resolveDefaultRangeKey,
  resolveEffectiveTimeRange,
  resolveInitialTimeRange,
  resolveSavedDashboardVars,
  resolveSavedReportMonth,
  resolveSavedReviewYear,
  type StorageLike,
} from '../src/lib/timeRangePrefs';
import {
  computeChartTopologySig,
  safeGetItem,
  safeRemoveItem,
  safeSetItem,
} from '../src/lib/storage';
import { fmtLen, fmtPress, fmtTemp, type ColumnarDataFrame } from '../src/lib/api';
import { detectBrowserLang, getUiDictionaries, translateGrafanaLabel, translatePanelDescription } from '../src/lib/i18n';
import {
  CHUNK_RELOAD_COOLDOWN_MS,
  canTriggerChunkReload,
  createChunkLoader,
  detectServerBuildSkew,
  extractModuleEntryAsset,
  isChunkLoadError,
  markChunkReloadTriggered,
  normalizeEntryAssetName,
} from '../src/lib/lazyChunk';
import { computeRouteProjection, truncateCodePoints } from '../src/lib/shareCard';
import { replaceTitleVars, selectTargetColumns } from '../src/components/grafana/utils';

function makeMemoryStorage(): StorageLike {
  const m = new Map<string, string>();
  return {
    getItem: (k) => (m.has(k) ? m.get(k)! : null),
    setItem: (k, v) => {
      m.set(k, v);
    },
    removeItem: (k) => {
      m.delete(k);
    },
  };
}

test('regex /g and /y flags never alternate across repeated matcher evaluations', () => {
  const mappings = [
    {
      type: 'regex',
      options: {
        pattern: '/^drive_(\\d+)$/g',
        result: { text: 'Drive #$1', color: 'green' },
      },
    },
  ];
  for (let i = 0; i < 8; i++) {
    const res = applyValueMappings(`drive_${i}`, mappings, false);
    assert.ok(res, `iteration ${i} must match without sticky lastIndex failure`);
    assert.equal(res.text, `Drive #${i}`);
  }

  const panel = {
    field_config: {
      defaults: {},
      overrides: [
        {
          matcher: { id: 'byRegexp', options: '/\\[psi\\]$/gy' },
          properties: [{ id: 'unit', value: 'pressurepsi' }],
        },
      ],
    },
  };
  for (const name of [
    'Front Left [psi]',
    'Front Right [psi]',
    'Rear Left [psi]',
    'Rear Right [psi]',
  ]) {
    const fc = resolveFieldConfig(panel, { name, kind: 'number' }, {}, undefined, {}, false);
    assert.equal(fc.unit, 'pressurepsi');
  }
});

test('unsorted threshold steps sort null base first and respect explicit theme', () => {
  const unsortedThresholds = {
    steps: [
      { value: 80, color: 'red' },
      { value: 40, color: 'yellow' },
      { value: null, color: 'green' },
    ],
  };

  assert.equal(
    resolveGrafanaThresholdColor(15, unsortedThresholds, false),
    mapGrafanaColorName('green', false)
  );
  assert.equal(
    resolveGrafanaThresholdColor(55, unsortedThresholds, false),
    mapGrafanaColorName('yellow', false)
  );
  assert.equal(
    resolveGrafanaThresholdColor(90, unsortedThresholds, true),
    mapGrafanaColorName('red', true)
  );
  assert.notEqual(
    mapGrafanaColorName('green', true),
    mapGrafanaColorName('green', false)
  );
  assert.equal(
    resolveSemanticThresholdColor(55, unsortedThresholds, true),
    mapGrafanaColorName('yellow', true)
  );
});

test('joinFramesByField isolates null keys from literal "null" and pre-allocates full width', () => {
  const f1: ColumnarDataFrame = {
    ref_id: 'A',
    columns: [
      { name: 'key', kind: 'string' },
      { name: 'v1', kind: 'number' },
    ],
    cols: [
      [null, 'null', '10'],
      [1, 2, 3],
    ],
    row_count: 3,
    elapsed_ms: 1,
    error: null,
  };
  const f2: ColumnarDataFrame = {
    ref_id: 'B',
    columns: [
      { name: 'key', kind: 'string' },
      { name: 'v2', kind: 'number' },
    ],
    cols: [
      [null, 'null', 10],
      [100, 200, 300],
    ],
    row_count: 3,
    elapsed_ms: 1,
    error: null,
  };

  const joined = joinFramesByField([f1, f2], 'key');
  assert.equal(joined.columns.length, 3);
  assert.equal(joined.rows.length, 4);
  for (const row of joined.rows) {
    assert.equal(row.length, 3);
  }
  const literalNullRow = joined.rows.find((r) => r[0] === 'null');
  assert.deepEqual(literalNullRow, ['null', 2, 200]);
  const tenRow = joined.rows.find((r) => String(r[0]) === '10');
  assert.deepEqual(tenRow, ['10', 3, 300]);
});

test('compareGrafanaCellValues and multi-column sortBy handle numeric strings and tie-breakers', () => {
  assert.ok(compareGrafanaCellValues('9.5', '100.2') < 0);
  assert.ok(compareGrafanaCellValues('-12.4', '-3.1') < 0);

  const frame: ColumnarDataFrame = {
    ref_id: 'A',
    columns: [
      { name: 'group', kind: 'string' },
      { name: 'score', kind: 'string' },
    ],
    cols: [
      ['B', 'A', 'A', 'A'],
      ['5', '100.5', '9.2', null],
    ],
    row_count: 4,
    elapsed_ms: 1,
    error: null,
  };
  const { table } = applyGrafanaTransformations(frame ? [frame] : [], [
    {
      id: 'sortBy',
      options: {
        sort: [
          { field: 'group', desc: false },
          { field: 'score', desc: false },
        ],
      },
    },
  ]);
  assert.deepEqual(table.rows, [
    ['A', '9.2'],
    ['A', '100.5'],
    ['A', null],
    ['B', '5'],
  ]);
});

test('formatGrafanaValue preserves sub-minute and negative durations cleanly', () => {
  assert.equal(formatGrafanaValue(0, 's', undefined, undefined, undefined, 'en'), '0s');
  assert.equal(formatGrafanaValue(25, 's', undefined, undefined, undefined, 'en'), '25s');
  assert.equal(formatGrafanaValue(25, 'dtdurations', undefined, undefined, undefined, 'zh'), '25秒');
  assert.equal(formatGrafanaValue(-45, 's', undefined, undefined, undefined, 'en'), '-45s');
  assert.equal(formatGrafanaValue(0.5, 'm', undefined, undefined, undefined, 'en'), '30 s');
  assert.equal(formatGrafanaValue(-125, 'clocks'), '-00:02:05');
});

test('selectSeriesIndices preserves endpoints and sharp extrema within pixelCap', () => {
  const n = 2400;
  const ys = Array.from({ length: n }, (_, i) => {
    if (i === 777) return 999.5;
    if (i === 1555) return -444.25;
    return Math.sin(i * 0.02) * 10;
  });
  const indices = selectSeriesIndices(n, (_ci, ri) => ys[ri], 1, 800);
  assert.ok(indices.length <= 800);
  assert.equal(indices[0], 0);
  assert.equal(indices[indices.length - 1], n - 1);
  assert.ok(indices.includes(777), 'global peak must be preserved');
  assert.ok(indices.includes(1555), 'global trough must be preserved');
});

test('WGS-84 <-> GCJ-02 round-trips Mainland China coords and leaves overseas coords untouched', () => {
  const [gLat, gLon] = wgs84ToGcj02(24.4798, 118.0894);
  assert.ok(Math.abs(gLat - 24.4798) > 0.001);
  const [wLat, wLon] = gcj02ToWgs84(gLat, gLon);
  assert.ok(Math.abs(wLat - 24.4798) < 1e-5);
  assert.ok(Math.abs(wLon - 118.0894) < 1e-5);

  const [usLat, usLon] = wgs84ToGcj02(33.6846, -117.8265);
  assert.equal(usLat, 33.6846);
  assert.equal(usLon, -117.8265);
});

test('timeRangePrefs enforces strict per-dashboard isolation, synchronous defaults, and reset memory', () => {
  const store = makeMemoryStorage();

  // Every built-in dashboard resolves an explicit preset synchronously on frame 0 (never `{}`)
  assert.equal(Object.keys(BUILTIN_DASH_DEFAULT_PRESETS).length, 22);
  assert.deepEqual(resolveInitialTimeRange('Y8upc6ZRk', undefined, undefined, store), { range: '12h' });
  assert.deepEqual(resolveInitialTimeRange('TSmNYvRRk', undefined, undefined, store), { range: '12h' });
  assert.deepEqual(resolveInitialTimeRange('zm7wN6Zgz', undefined, undefined, store), { range: '30d' });
  assert.deepEqual(resolveInitialTimeRange('WopVO_mgz', undefined, undefined, store), { range: '6M' });
  assert.deepEqual(resolveInitialTimeRange('_7WkNSyWk', undefined, undefined, store), { range: '1y' });
  assert.deepEqual(resolveInitialTimeRange('IiC07mgWz', undefined, undefined, store), { range: 'all' });
  assert.equal(resolveDefaultRangeKey('Y8upc6ZRk', 'now-3M'), '12h');
  assert.equal(resolveDefaultRangeKey('IiC07mgWz', 'now-10y'), 'all');
  assert.equal(mapTimeFromToPresetKey('now-12h'), '12h');
  assert.equal(mapTimeFromToPresetKey('now-2d'), '7d');
  assert.equal(mapTimeFromToPresetKey('now-3M'), '90d');
  assert.equal(mapTimeFromToPresetKey('now-10y'), 'all');

  // Changing Drives (Y8upc6ZRk) NEVER mutates Charges (TSmNYvRRk), Visited (RG_DxSmgk), or Updates (IiC07mgWz)
  persistTimeRangeSelection('Y8upc6ZRk', { range: '7d', nonce: 1 }, store);
  assert.equal(hasPersistedTimeRange('Y8upc6ZRk', store), true);
  assert.equal(hasPersistedTimeRange('TSmNYvRRk', store), false);
  assert.deepEqual(resolveInitialTimeRange('Y8upc6ZRk', undefined, undefined, store), { range: '7d' });
  assert.deepEqual(resolveInitialTimeRange('TSmNYvRRk', undefined, undefined, store), { range: '12h' });
  assert.deepEqual(resolveInitialTimeRange('RG_DxSmgk', undefined, undefined, store), { range: '12h' });
  assert.deepEqual(resolveInitialTimeRange('IiC07mgWz', undefined, undefined, store), { range: 'all' });

  // Custom dashboard not in built-in catalog uses dashTimeFrom
  assert.deepEqual(resolveInitialTimeRange('custom-dash-1', undefined, 'now-7d', store), { range: '7d' });

  // Custom datetime bounds persist per-UID and preserve exact minute/second precision
  persistTimeRangeSelection(
    'Y8upc6ZRk',
    { from: '2026-12-24T08:00', to: '2026-12-24T20:00', nonce: 4 },
    store
  );
  assert.deepEqual(resolveInitialTimeRange('Y8upc6ZRk', undefined, undefined, store), {
    from: '2026-12-24T08:00',
    to: '2026-12-24T20:00',
  });
  // Explicit initialTimeRange takes priority for one-off navigation without erasing saved preference
  assert.deepEqual(resolveInitialTimeRange('Y8upc6ZRk', { range: '90d' }, undefined, store), {
    range: '90d',
  });
  assert.deepEqual(resolveInitialTimeRange('Y8upc6ZRk', undefined, undefined, store), {
    from: '2026-12-24T08:00',
    to: '2026-12-24T20:00',
  });

  // Resetting clears only that dashboard's saved override
  persistTimeRangeSelection('TSmNYvRRk', { range: '30d', nonce: 2 }, store);
  const resetRes = resetPersistedTimeRange('Y8upc6ZRk', undefined, store);
  assert.equal(resetRes.range, '12h');
  assert.equal(hasPersistedTimeRange('Y8upc6ZRk', store), false);
  assert.deepEqual(resolveInitialTimeRange('TSmNYvRRk', undefined, undefined, store), { range: '30d' });
});

test('timeRangePrefs unifies URL param parsing, effective [from_ms, to_ms] bounds, and filter/period memory', () => {
  const store = makeMemoryStorage();

  // Relative Grafana data-link URL params normalize cleanly to presets
  const relTr = parseTimeRangeFromSearchParams(new URLSearchParams('from=now-90d&to=now'));
  assert.equal(relTr?.range, '90d');
  assert.equal(relTr?.from, undefined);
  assert.equal(relTr?.to, undefined);

  // Epoch millisecond data-link params preserve millisecond fidelity and auto-order reversed bounds
  const msTr = normalizeTimeRangeInput({ from: '1766566842789', to: '1766563215345' });
  assert.deepEqual(msTr, { from: '1766563215345', to: '1766566842789' });

  const nowAnchor = Date.UTC(2026, 11, 26, 12, 0, 0, 0);
  const eff7d = resolveEffectiveTimeRange({ range: '7d' }, 'Y8upc6ZRk', 'now-3M', nowAnchor);
  assert.equal(eff7d.isCustom, false);
  assert.equal(eff7d.presetKey, '7d');
  assert.equal(eff7d.to_ms, nowAnchor);
  assert.equal(eff7d.from_ms, nowAnchor - 7 * 86400_000);
  assert.equal(
    formatTimeRangeLabel(eff7d, 'zh', (_l, k) => (k === 'range.7d' ? '7天' : k)),
    '7天'
  );

  const effAll = resolveEffectiveTimeRange({ range: 'all' }, 'IiC07mgWz', 'now-10y', nowAnchor);
  assert.equal(effAll.from_ms, ALL_TIME_EPOCH_MS);
  assert.equal(effAll.from_iso, '2008-01-01T00:00:00.000Z');
  assert.equal(parseBoundDateMs(1766563215, false), 1766563215000);

  // Toolbar filter variables persist per dashboard while stripping ephemeral car_id / drive_id / charging_process_id
  persistDashboardVars(
    'Y8upc6ZRk',
    {
      car_id: '1',
      drive_id: '99',
      charging_process_id: '88',
      efficiency: 'by distance',
      min_dist: '5',
    },
    store
  );
  persistDashboardVars('TSmNYvRRk', { charge_type: 'DC', cost: '10' }, store);
  assert.deepEqual(resolveSavedDashboardVars('Y8upc6ZRk', store), {
    efficiency: 'by distance',
    min_dist: '5',
  });
  assert.deepEqual(resolveSavedDashboardVars('TSmNYvRRk', store), {
    charge_type: 'DC',
    cost: '10',
  });

  // Monthly Report & per-car Year in Review period memory
  persistReportMonth('2026-11', store);
  assert.equal(resolveSavedReportMonth(store), '2026-11');
  persistReportMonth('invalid-month', store);
  assert.equal(resolveSavedReportMonth(store), '2026-11');

  persistReviewYear(1, 2025, store);
  persistReviewYear(2, 2026, store);
  assert.equal(resolveSavedReviewYear(1, store), 2025);
  assert.equal(resolveSavedReviewYear(2, store), 2026);
  assert.equal(resolveSavedReviewYear(3, store), undefined);
});

test('simplifyTrackPolyline preserves sharp hairpin turn while compressing straight highway points', () => {
  const pts: [number, number][] = [];
  for (let i = 0; i < 100; i++) {
    pts.push([24.48, 118.08 + i * 0.0005]);
  }
  const apex: [number, number] = [24.49, 118.13];
  pts.push(apex);
  for (let i = 1; i <= 100; i++) {
    pts.push([24.48, 118.13 + i * 0.0005]);
  }

  const simplified = simplifyTrackPolyline(pts, 12);
  assert.equal(simplified.length, 12);
  assert.deepEqual(simplified[0], pts[0]);
  assert.deepEqual(simplified[simplified.length - 1], pts[pts.length - 1]);
  assert.ok(
    simplified.some((p) => p[0] === apex[0] && p[1] === apex[1]),
    'RDP simplifier must preserve sharp hairpin turn apex'
  );
});

test('simplifyTrackPolyline handles 20k collinear points in O(N log K) without quadratic stall and handles closed loops', () => {
  const collinear: [number, number][] = Array.from({ length: 20_000 }, (_, i) => [
    24.48,
    118.08 + i * 0.00001,
  ]);
  const t0 = performance.now();
  const outCollinear = simplifyTrackPolyline(collinear, 64);
  const elapsedMs = performance.now() - t0;
  assert.equal(outCollinear.length, 64);
  assert.deepEqual(outCollinear[0], collinear[0]);
  assert.deepEqual(outCollinear[63], collinear[19_999]);
  assert.ok(elapsedMs < 80, `20k collinear RDP took ${elapsedMs.toFixed(2)}ms (must be sub-80ms)`);

  // Closed round-trip loop (start == end) must still preserve the farthest turnaround vertex
  const turnaround: [number, number] = [24.62, 118.25];
  const loopPts: [number, number][] = [
    [24.48, 118.08],
    [24.52, 118.12],
    turnaround,
    [24.51, 118.11],
    [24.48, 118.08],
  ];
  const outLoop = simplifyTrackPolyline(loopPts, 3);
  assert.equal(outLoop.length, 3);
  assert.deepEqual(outLoop[1], turnaround);
});

test('safe storage helpers survive SecurityError / QuotaExceededError and computeChartTopologySig detects topology changes', () => {
  const brokenStore = {
    getItem() {
      throw new Error('SecurityError: storage disabled');
    },
    setItem() {
      throw new Error('QuotaExceededError');
    },
    removeItem() {
      throw new Error('SecurityError');
    },
  };
  assert.equal(safeGetItem('tm-lang', brokenStore), null);
  assert.equal(safeSetItem('tm-lang', 'zh', brokenStore), false);
  assert.equal(safeRemoveItem('tm-lang', brokenStore), false);

  const opt1 = {
    xAxis: { type: 'time' },
    yAxis: [{ type: 'value' }],
    series: [{ type: 'line', name: 'SOC', data: [[1, 80], [2, 79]] }],
  };
  const opt2 = {
    xAxis: { type: 'time' },
    yAxis: [{ type: 'value' }],
    series: [{ type: 'line', name: 'SOC', data: [[1, 80], [2, 78], [3, 77]] }],
  };
  const opt3 = {
    xAxis: { type: 'time' },
    yAxis: [{ type: 'value' }],
    series: [
      { type: 'line', name: 'SOC', data: [[1, 80]] },
      { type: 'bar', name: 'Power', data: [[1, 15]] },
    ],
  };
  assert.equal(computeChartTopologySig(opt1), computeChartTopologySig(opt2));
  assert.notEqual(computeChartTopologySig(opt1), computeChartTopologySig(opt3));
});

test('applyGrafanaTransformations preserves upstream mutations across chained merge/joinByField, clamps Infinity, and isolates typed groupBy keys', () => {
  const frameA: ColumnarDataFrame = {
    ref_id: 'A',
    columns: [
      { name: 'time', kind: 'time' },
      { name: 'raw_soc', kind: 'number' },
      { name: 'drop_me', kind: 'number' },
    ],
    cols: [
      [1000, 1000],
      [80, null],
      [999, 999],
    ],
    row_count: 2,
    elapsed_ms: 1,
  };
  const frameB: ColumnarDataFrame = {
    ref_id: 'B',
    columns: [
      { name: 'time', kind: 'time' },
      { name: 'raw_power', kind: 'number' },
    ],
    cols: [
      [1000],
      [42],
    ],
    row_count: 1,
    elapsed_ms: 1,
  };

  const chained = applyGrafanaTransformations([frameA, frameB], [
    { id: 'filterFieldsByName', options: { exclude: { names: ['drop_me'] } } },
    { id: 'renameByRegex', options: { regex: '^raw_(.*)$', renamePattern: '$1' } },
    { id: 'joinByField', options: { byField: 'time' } },
    {
      id: 'calculateField',
      options: {
        mode: 'binary',
        alias: 'safe_prod',
        binary: { left: 'soc', operator: '*', right: { fixed: Infinity } },
      },
    },
    {
      id: 'organize',
      options: { renameByName: { safe_prod: '' } },
    },
  ]);
  assert.deepEqual(
    chained.table.columns.map((c) => c.name),
    ['time', 'soc', 'power', '']
  );
  assert.equal(chained.table.rows.length, 1);
  assert.deepEqual(chained.table.rows[0], [1000, 80, 42, null]);

  const grpFrame: ColumnarDataFrame = {
    ref_id: 'G',
    columns: [
      { name: 'tag', kind: 'string' },
      { name: 'v', kind: 'number' },
    ],
    cols: [
      [0, '0'],
      [10, 20],
    ],
    row_count: 2,
    elapsed_ms: 1,
  };
  const grouped = applyGrafanaTransformations([grpFrame], [
    {
      id: 'groupBy',
      options: {
        fields: {
          tag: { operation: 'groupby' },
          v: { operation: 'aggregate', aggregations: ['sum'] },
        },
      },
    },
  ]);
  assert.equal(grouped.table.rows.length, 2);
});

test('isMobileWidth classifies mobile breakpoint accurately and rejects non-finite values', () => {
  assert.equal(isMobileWidth(375), true);
  assert.equal(isMobileWidth(768), true);
  assert.equal(isMobileWidth(769), false);
  assert.equal(isMobileWidth(1440), false);
  assert.equal(isMobileWidth(Number.NaN), false);
  assert.equal(isMobileWidth(Number.POSITIVE_INFINITY), false);
});

test('single-frame joinByField preserves distinct null-key rows while merging matching literal and numeric-string keys', () => {
  const single: ColumnarDataFrame = {
    ref_id: 'A',
    columns: [
      { name: 'k', kind: 'string' },
      { name: 'a', kind: 'number' },
      { name: 'b', kind: 'number' },
    ],
    cols: [
      [null, null, 'null', 'null', 10, '10'],
      [1, 2, 10, null, 7, null],
      [null, 20, null, 30, null, 9],
    ],
    row_count: 6,
    elapsed_ms: 1,
  };
  const { table } = applyGrafanaTransformations([single], [
    { id: 'joinByField', options: { byField: 'k' } },
  ]);
  assert.equal(table.rows.length, 4);
  assert.deepEqual(table.rows[0], [null, 1, null]);
  assert.deepEqual(table.rows[1], [null, 2, 20]);
  assert.deepEqual(table.rows[2], ['null', 10, 30]);
  assert.deepEqual(table.rows[3], [10, 7, 9]);
});

test('toFiniteNumber, reduceValuesList, and threshold resolvers never coerce empty strings, booleans, or null to 0', () => {
  for (const bad of [null, undefined, '', '   ', false, true, Number.NaN, Infinity, -Infinity, {}]) {
    assert.equal(toFiniteNumber(bad), null);
  }
  assert.equal(toFiniteNumber(0), 0);
  assert.equal(toFiniteNumber(' -42.75 '), -42.75);

  assert.equal(reduceValuesList([null, '', '   ', undefined], 'sum'), null);
  assert.equal(reduceValuesList([10, null, '', '   ', false, '25.5'], 'sum'), 35.5);
  assert.equal(reduceValuesList([10, null, '', '   ', '20'], 'mean'), 15);
  assert.equal(reduceValuesList(['100', '20', null, ''], 'min'), '20');
  assert.equal(reduceValuesList(['9', '20', null, ''], 'max'), '20');

  const steps = {
    steps: [
      { value: null, color: 'red' },
      { value: 50, color: 'green' },
    ],
  };
  for (const nonNum of [null, undefined, '', '   ', false, Number.NaN, Infinity]) {
    assert.equal(resolveGrafanaThresholdColor(nonNum, steps, true), undefined);
    assert.equal(resolveSemanticThresholdColor(nonNum, steps, true), undefined);
  }
  assert.equal(resolveGrafanaThresholdColor('75', steps, true), mapGrafanaColorName('green', true));
});

test('replaceTitleVars preserves trailing colons on bare $vars and selectTargetColumns strips /g and /y flags', () => {
  assert.equal(
    replaceTitleVars('Car $car_id: Battery Health', { car_id: '1' }),
    'Car 1: Battery Health'
  );
  assert.equal(
    replaceTitleVars('${car_id:text}: Overview', { car_id: '1' }, { car_id: 'Model Y' }),
    'Model Y: Overview'
  );

  const cols = [
    { name: 'Front Left [psi]', kind: 'number' },
    { name: 'Front Right [psi]', kind: 'number' },
    { name: 'Rear Left [psi]', kind: 'number' },
    { name: 'Rear Right [psi]', kind: 'number' },
  ];
  const fcs = cols.map(() => ({
    hidden: false,
    cellColorText: false,
  }));
  assert.deepEqual(selectTargetColumns(cols, fcs as any, '/\\[psi\\]$/gy'), [0, 1, 2, 3]);
});

test('shareCard code-point truncation and polar route projection remain Unicode- and NaN-safe', () => {
  const emojiStr = '🚗🔋🛣️⚡';
  const cut = truncateCodePoints(emojiStr, 2, '…');
  assert.equal(cut, '🚗🔋…');
  assert.equal(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])/.test(cut), false);

  const proj = computeRouteProjection(
    [
      [
        [89.95, 10.0],
        [Number.NaN, 12.0],
        [89.96, 12.0],
      ],
    ],
    0,
    0,
    800,
    400
  );
  assert.ok(proj);
  assert.equal(proj.validSegments[0].length, 2);
  const [px, py] = proj.project(89.955, 11.0);
  assert.ok(Number.isFinite(px) && Number.isFinite(py));
});

test('fmtLen uses exact 1.609344 km/mi factor and UI dictionaries maintain 100% ZH/EN/ES key and placeholder parity', () => {
  assert.equal(fmtLen(1609.344, 'mi', 3), '1,000.000 mi');
  assert.equal(fmtLen(Infinity, 'km', 1), '—');
  assert.equal(fmtTemp(-Infinity, 'C'), '—');
  assert.equal(fmtPress(Infinity, 'bar'), '—');

  const { zh, en, es } = getUiDictionaries();
  const zhKeys = Object.keys(zh).sort();
  const enKeys = Object.keys(en).sort();
  const esKeys = Object.keys(es).sort();
  assert.deepEqual(zhKeys, enKeys);
  assert.deepEqual(esKeys, enKeys);
  const extractPlaceholders = (s: string) =>
    Array.from(s.matchAll(/\{([a-zA-Z0-9_]+)\}/g), (m) => m[1]).sort();
  for (const k of zhKeys) {
    assert.deepEqual(
      extractPlaceholders(zh[k]),
      extractPlaceholders(en[k]),
      `i18n placeholder mismatch on key ${k}`
    );
    assert.deepEqual(
      extractPlaceholders(es[k]),
      extractPlaceholders(en[k]),
      `i18n ES placeholder mismatch on key ${k}`
    );
  }
});

test('lazyChunk unifies dynamic import caching, stale-deployment skew detection, and loop-proof reload cooldown', async () => {
  assert.equal(
    isChunkLoadError(new TypeError('Failed to fetch dynamically imported module: ./assets/GeofencesView-OLD.js')),
    true
  );
  assert.equal(isChunkLoadError(new Error('Importing a module script failed.')), true);
  assert.equal(isChunkLoadError(new Error('error loading dynamically imported module')), true);
  assert.equal(isChunkLoadError(new Error('Unable to preload CSS for ./assets/OsmMapImpl.css')), true);
  assert.equal(isChunkLoadError(new Error('Validation failed: invalid latitude')), false);

  const htmlV10 =
    '<!doctype html><html><head><script src="./theme-init.js"></script><script type="module" crossorigin src="./assets/index-8NqsyxPs.js"></script></head></html>';
  const htmlV11 =
    '<!doctype html><html><head><script src="./assets/index-CvMnwJqb.js?v=1" type="module"></script></head></html>';
  assert.equal(extractModuleEntryAsset(htmlV10), 'index-8NqsyxPs.js');
  assert.equal(extractModuleEntryAsset(htmlV11), 'index-CvMnwJqb.js');
  assert.equal(normalizeEntryAssetName('/hassio/ingress/abc/assets/index-CvMnwJqb.js?x=1#y'), 'index-CvMnwJqb.js');

  // Same build -> no reload
  assert.equal(
    await detectServerBuildSkew('index-CvMnwJqb.js', async () => htmlV11),
    'none'
  );
  // Server upgraded and plain ./ already serves new HTML -> standard reload
  assert.equal(
    await detectServerBuildSkew('index-8NqsyxPs.js', async () => htmlV11),
    'reload'
  );
  // Server upgraded while proxy cached plain ./ -> cache-busting reload
  assert.equal(
    await detectServerBuildSkew('index-8NqsyxPs.js', async (bust) => (bust ? htmlV11 : htmlV10)),
    'bust_reload'
  );

  // Cooldown prevents infinite reload loops
  const store = makeMemoryStorage();
  assert.equal(canTriggerChunkReload(100_000, store, 0), true);
  markChunkReloadTriggered(100_000, store);
  assert.equal(canTriggerChunkReload(100_000 + 5_000, store, 100_000), false);
  assert.equal(
    canTriggerChunkReload(100_000 + CHUNK_RELOAD_COOLDOWN_MS + 1, store, 100_000),
    true
  );

  // createChunkLoader deduplicates concurrent loads, skips recovery on background preload, and caches after retry
  let calls = 0;
  const recoverCalls: boolean[] = [];
  const loader = createChunkLoader(
    async () => {
      calls += 1;
      if (calls <= 2) {
        throw new TypeError('Failed to fetch dynamically imported module');
      }
      return { view: 'GeofencesView' };
    },
    async (_err, force) => {
      recoverCalls.push(force);
      return false;
    }
  );

  // 1) Background preload failure never triggers unprompted page reload
  loader.preload();
  await new Promise((r) => setTimeout(r, 10));
  assert.equal(calls, 1);
  assert.deepEqual(recoverCalls, []);
  assert.equal(loader.getCached(), null);

  // 2) Active mount failure invokes recoverFn(err, false)
  await assert.rejects(() => loader.load(), /Failed to fetch dynamically imported module/);
  assert.equal(calls, 2);
  assert.deepEqual(recoverCalls, [false]);

  // 3) Manual retry succeeds and caches permanently across concurrent callers
  const [r1, r2] = await Promise.all([
    loader.load({ manualRetry: true }),
    loader.load({ manualRetry: true }),
  ]);
  assert.deepEqual(r1, { view: 'GeofencesView' });
  assert.equal(r1, r2);
  assert.equal(calls, 3);
  assert.deepEqual(loader.getCached(), { view: 'GeofencesView' });
});

test('dashboard i18n covers variable labels, data-link titles and panel descriptions in es and zh', () => {
  const labels = [
    'Car',
    'temperature unit',
    'length unit',
    'Show charge details',
    'Review incomplete charges',
    'Review incomplete drives',
    'Trip',
    'Charging stats',
    'Starting at',
    'In cold weather, the estimated range loss cannot be estimated correctly and is therefore hidden.',
    'Show every day in ${__data.fields.City}',
    '${__data.fields[version]} release notes',
  ];
  for (const raw of labels) {
    const es = translateGrafanaLabel('es', raw);
    const zh = translateGrafanaLabel('zh', raw);
    assert.notEqual(es, raw, `es label missing: ${raw}`);
    assert.notEqual(zh, raw, `zh label missing: ${raw}`);
  }

  const descs = [
    'Latest reading, regardless of the selected time range.',
    'Pressure at the start of drives after 3+ hours parked, normalized to 20 °C (68 °F) outside temperature. Removes seasonal and driving-heat swings.',
    'Difference between tires. A steadily growing gap usually means a slow leak.',
    'Data used to calculate Moving Average / Percentiles is unevenly sampled in TeslaMate. To avoid biases towards more frequently sampled values, the data is bucketed. For buckets without sampled values, the last observed value is carried forward. Bucketing is not time-weighted but is a simple average. Increasing the bucket width results in a loss of accuracy.',
    'Type a text contained in Location',
    'Comma separated list of locations to exclude. Ex: home, work',
    'Type a text contained in Start or Destination Location',
    'Select how Efficiency ratings should be calculated.\n\n"by distance" is doing a simple comparison based on distance driven and range lost while driving.\n\n"slope-adjusted" takes ascent / descent of the drive into account and adjusts the energy consumed accordingly. regen breaking efficiency is set to 85% and the vehicle is assumed to have a weight of 2100 kg.',
    'When enabled "Ø Consumption (gross)" will be calculated via Positions instead of Charging Processes and Drives.\n\nWhile being more accurate (especially for shorter periods) this will be slow on slow hardware!',
    'A high level overview of your car',
  ];
  for (const raw of descs) {
    const es = translatePanelDescription('es', raw);
    const zh = translatePanelDescription('zh', raw);
    assert.notEqual(es, raw, `es description missing: ${raw.slice(0, 50)}`);
    assert.notEqual(zh, raw, `zh description missing: ${raw.slice(0, 50)}`);
  }

  // Template-based data-link titles keep their placeholders and translate the words.
  assert.equal(
    translateGrafanaLabel('es', 'Show every day in ${__data.fields.City}'),
    'Ver todos los días en ${__data.fields.City}'
  );
  assert.equal(
    translateGrafanaLabel('es', '${__data.fields[version]} release notes'),
    '${__data.fields[version]} notas de la versión'
  );
  assert.equal(
    translatePanelDescription('es', 'Latest reading, regardless of the selected time range.'),
    'Última lectura, independientemente del intervalo de tiempo seleccionado.'
  );
});

test('detectBrowserLang maps browser preferences to supported UI languages', () => {
  // Preferred languages win in order; first translated match is used.
  assert.equal(detectBrowserLang(['es-ES', 'es', 'en-US']), 'es');
  assert.equal(detectBrowserLang(['en-US', 'es-419']), 'es');
  assert.equal(detectBrowserLang(['en', 'zh-CN']), 'zh');
  assert.equal(detectBrowserLang(['zh-TW']), 'zh');
  // Untranslated or empty preferences fall through to the caller's default.
  assert.equal(detectBrowserLang(['en-US', 'de-DE', 'fr-FR']), null);
  assert.equal(detectBrowserLang(['en']), null);
  assert.equal(detectBrowserLang([]), null);
  assert.equal(detectBrowserLang(null), null);
  assert.equal(detectBrowserLang(undefined), null);
  // Sparse/odd entries are tolerated.
  assert.equal(detectBrowserLang([undefined, null, 'es-MX']), 'es');
});
