import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
import {
  FeaturePrefs,
  fmtLen,
  fmtTemp,
  GlobalSettings,
  isAbortError,
  localTzOffsetMins,
  yearReviewApi,
  YearReviewReport,
} from '../../lib/api';
import { LazyEChart } from '../../components/LazyEChart';
import { StatPanel } from '../../components/GrafanaWidgets';
import { useThemeColors } from '../../lib/themeStore';
import { ShareCardModal } from '../../components/ShareCardModal';
import { ShareCardData } from '../../lib/shareCard';
import { Lang, pickLang, t } from '../../lib/i18n';
import { persistReviewYear, resolveSavedReviewYear } from '../../lib/timeRangePrefs';

interface Props {
  carId: number;
  carName: string;
  settings: GlobalSettings;
  prefs: FeaturePrefs;
  lang: Lang;
  onOpenDrive: (driveId: number) => void;
}

export function YearReviewView({ carId, carName, settings, prefs, lang, onOpenDrive }: Props) {
  const [carYearState, setCarYearState] = useState<{ carId: number; year: number | undefined }>(() => ({
    carId,
    year: resolveSavedReviewYear(carId),
  }));
  const effectiveYear =
    carYearState.carId === carId ? carYearState.year : resolveSavedReviewYear(carId);
  const [rep, setRep] = useState<YearReviewReport | null>(null);
  const [loading, setLoading] = useState(true);
  const [err, setErr] = useState<string | null>(null);
  const [shareOpen, setShareOpen] = useState(false);

  const c = useThemeColors();
  const uLen = settings.unit_of_length;
  const uTemp = settings.unit_of_temperature;
  const prevCarIdRef = useRef(carId);
  const loadedKeyRef = useRef<string | null>(null);

  useEffect(() => {
    const carChanged = prevCarIdRef.current !== carId;
    if (carChanged) {
      prevCarIdRef.current = carId;
      loadedKeyRef.current = null;
      setCarYearState({ carId, year: effectiveYear });
      setRep(null);
      setShareOpen(false);
    } else if (effectiveYear != null && loadedKeyRef.current === `${carId}:${effectiveYear}`) {
      return;
    }
    const ac = new AbortController();
    setLoading(true);
    setErr(null);
    yearReviewApi
      .get(carId, effectiveYear, localTzOffsetMins(), ac.signal)
      .then((res) => {
        if (!ac.signal.aborted) {
          loadedKeyRef.current = `${carId}:${res.year}`;
          setRep(res);
          if (effectiveYear == null || res.year !== effectiveYear) {
            setCarYearState({ carId, year: res.year });
          }
        }
      })
      .catch((e: any) => {
        if (!ac.signal.aborted && !isAbortError(e)) {
          setErr(e?.message || String(e));
        }
      })
      .finally(() => {
        if (!ac.signal.aborted) setLoading(false);
      });
    return () => ac.abort();
  }, [carId, effectiveYear]);

  const monthChartOption = useMemo(() => {
    if (!rep) return {};
    return {
      tooltip: { trigger: 'axis' },
      legend: { textStyle: { color: c.text }, top: 0 },
      grid: { left: 10, right: 12, top: 38, bottom: 20, containLabel: true },
      xAxis: { type: 'category', data: rep.monthly.map((m) => m.month.slice(5)), axisLabel: { color: c.muted, fontSize: 10 } },
      yAxis: [
        { type: 'value', name: uLen, nameGap: 12, axisLabel: { color: c.muted }, splitLine: { lineStyle: { color: c.grid, type: 'dashed' } } },
        { type: 'value', name: `Wh/${uLen}`, nameGap: 12, axisLabel: { color: c.muted }, splitLine: { show: false } },
      ],
      series: [
        {
          name: pickLang(lang, `里程 (${uLen})`, `Dist (${uLen})`, `Distancia (${uLen})`),
          type: 'bar',
          barMaxWidth: 26,
          itemStyle: { color: c.palette[0], borderRadius: [4, 4, 0, 0] },
          data: rep.monthly.map((m) => Number((uLen === 'mi' ? m.distance_km / 1.609344 : m.distance_km).toFixed(0))),
        },
        {
          name: `Wh/${uLen}`,
          type: 'line',
          smooth: 0.3,
          yAxisIndex: 1,
          lineStyle: { color: c.palette[4], width: 2.2 },
          data: rep.monthly.map((m) => Number((uLen === 'mi' ? m.efficiency_wh_km * 1.609344 : m.efficiency_wh_km).toFixed(0))),
        },
      ],
    };
  }, [rep, c.text, c.muted, c.grid, c.palette, uLen, lang]);

  const splitChartOption = useMemo(() => {
    if (!rep) return {};
    const labelMap: Record<string, string> = {
      home: pickLang(lang, '家充', 'Home', 'En casa'),
      supercharger: pickLang(lang, '超充', 'Supercharger', 'Supercargador'),
      other: pickLang(lang, '其他', 'Other', 'Otro'),
    };
    return {
      tooltip: { trigger: 'item' },
      series: [
        {
          type: 'pie',
          radius: ['45%', '72%'],
          label: { color: c.text, fontSize: 11 },
          data: rep.charge_split.map((b, i) => ({
            name: `${labelMap[b.kind] || b.kind} (${b.energy_kwh.toFixed(0)} kWh)`,
            value: Number(b.energy_kwh.toFixed(1)),
            itemStyle: { color: c.palette[i % c.palette.length] },
          })),
        },
      ],
    };
  }, [rep, c.text, c.palette, lang]);

  const shareData = useMemo<ShareCardData | null>(() => {
    if (!rep) return null;
    return {
      eyebrow: pickLang(lang, `${rep.year} 年度出行回顾`, `${rep.year} Year in Review`, `Resumen anual ${rep.year}`),
      title: carName,
      subtitle: `${rep.overview.active_days} ${pickLang(lang, '天出行', 'active days', 'días activos')} · ${rep.overview.longest_streak_days} ${pickLang(lang, '天连续', 'day streak', 'días seguidos')}`,
      badge: String(rep.year),
      bars: rep.monthly.map((m) => ({
        label: m.month.slice(5),
        value: uLen === 'mi' ? m.distance_km / 1.609344 : m.distance_km,
      })),
      stats: [
        { label: pickLang(lang, '全年里程', 'Distance', 'Distancia anual'), value: fmtLen(rep.overview.distance_km, uLen, 0), accent: true },
        { label: pickLang(lang, '总行程数', 'Drives', 'Trayectos'), value: String(rep.overview.drive_count) },
        { label: pickLang(lang, '平均能耗', 'Efficiency', 'Eficiencia'), value: `${(uLen === 'mi' ? rep.overview.efficiency_wh_km * 1.609344 : rep.overview.efficiency_wh_km).toFixed(0)} Wh/${uLen}` },
        { label: pickLang(lang, '充入电量', 'Added', 'Añadido'), value: `${rep.overview.energy_added_kwh.toFixed(0)} kWh` },
        { label: pickLang(lang, '电费总计', 'Charge Cost', 'Coste de carga'), value: rep.overview.total_cost.toFixed(2) },
        { label: pickLang(lang, '电池健康', 'Battery SoH', 'SoH de batería'), value: rep.battery_snapshot.health_pct != null ? `${rep.battery_snapshot.health_pct.toFixed(1)}%` : '—' },
      ],
      footerLeft: 'TeslaMate-RS',
      footerRight: `${rep.year} Annual Recap`,
    };
  }, [rep, carName, uLen, lang]);

  if (!prefs.year_review_enabled) {
    return (
      <div class="notification is-info is-light is-size-7">
        {pickLang(lang, '年度回顾功能已在设置中关闭。', 'Year in Review is disabled in Settings.', 'El resumen anual está desactivado en Ajustes.')}
      </div>
    );
  }

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: '1rem' }}>
      <div class="box py-2 px-4 mb-0 is-flex is-flex-wrap-wrap is-justify-content-space-between is-align-items-center" style={{ gap: '0.5rem' }}>
        <span class="has-text-weight-semibold">{t(lang, 'yr.title')}</span>
        <div class="is-flex is-align-items-center" style={{ gap: '0.5rem' }}>
          {rep && (
            <div class="select is-small">
              <select
                value={rep.year}
                onChange={(e) => {
                  const y = Number((e.target as HTMLSelectElement).value);
                  persistReviewYear(carId, y);
                  setCarYearState({ carId, year: y });
                }}
              >
                {rep.available_years.map((y) => (
                  <option key={y} value={y}>{y}</option>
                ))}
              </select>
            </div>
          )}
          {prefs.share_cards_enabled && rep && (
            <button type="button" class="button is-small is-light" onClick={() => setShareOpen(true)}>
              {t(lang, 'share.btn')}
            </button>
          )}
        </div>
      </div>

      {loading ? (
        <div class="box has-text-centered py-6 is-size-7 has-text-grey">{t(lang, 'common.loading')}</div>
      ) : err ? (
        <div class="notification is-warning is-light is-size-7 mb-0">{err}</div>
      ) : rep ? (
        <>
          <div class="columns is-mobile is-multiline mb-0" style={{ marginLeft: 0, marginRight: 0 }}>
            <div class="column is-2-desktop is-6-mobile"><StatPanel title={t(lang, 'report.distance')} value={fmtLen(rep.overview.distance_km, uLen, 0)} color={c.palette[0]} /></div>
            <div class="column is-2-desktop is-6-mobile"><StatPanel title={t(lang, 'report.drives')} value={`${rep.overview.drive_count}`} sub={pickLang(lang, `累计 ${Math.round(rep.overview.drive_duration_min / 60)} 小时`, `${Math.round(rep.overview.drive_duration_min / 60)} h`, `${Math.round(rep.overview.drive_duration_min / 60)} h`)} /></div>
            <div class="column is-2-desktop is-6-mobile"><StatPanel title={t(lang, 'yr.active_days')} value={`${rep.overview.active_days}`} sub={`${t(lang, 'yr.streak')}: ${rep.overview.longest_streak_days}d`} /></div>
            <div class="column is-2-desktop is-6-mobile"><StatPanel title={t(lang, 'report.energy')} value={`${(uLen === 'mi' ? rep.overview.efficiency_wh_km * 1.609344 : rep.overview.efficiency_wh_km).toFixed(0)} Wh/${uLen}`} color={c.palette[1]} /></div>
            <div class="column is-2-desktop is-6-mobile"><StatPanel title={t(lang, 'report.added')} value={`${rep.overview.energy_added_kwh.toFixed(0)} kWh`} sub={`${rep.overview.charge_count}×`} /></div>
            <div class="column is-2-desktop is-6-mobile"><StatPanel title={t(lang, 'report.cost')} value={rep.overview.total_cost.toFixed(2)} sub={`${rep.overview.cost_per_kwh.toFixed(2)} / kWh`} color={c.palette[4]} /></div>
          </div>

          <div class="columns mb-0" style={{ marginLeft: 0, marginRight: 0 }}>
            <div class="column is-7" style={{ minWidth: 0 }}>
              <div class="gf-panel" style={{ height: '100%' }}>
                <div class="gf-panel-title">{pickLang(lang, '各月里程与能耗', 'Monthly Distance & Efficiency', 'Distancia y eficiencia mensual')}</div>
                <LazyEChart height={250} lang={lang} option={monthChartOption} />
              </div>
            </div>
            <div class="column is-5" style={{ minWidth: 0 }}>
              <div class="gf-panel" style={{ height: '100%' }}>
                <div class="gf-panel-title">{pickLang(lang, '充电渠道分布', 'Charging Split', 'Distribución de cargas')}</div>
                <LazyEChart height={250} lang={lang} option={splitChartOption} />
              </div>
            </div>
          </div>

          <div class="columns mb-0" style={{ marginLeft: 0, marginRight: 0 }}>
            <div class="column is-6">
              <div class="box mb-0" style={{ height: '100%' }}>
                <h3 class="title is-6 mb-2">{t(lang, 'yr.records')}</h3>
                <table class="table is-narrow is-fullwidth is-size-7 mb-0">
                  <tbody>
                    <tr>
                      <th>{pickLang(lang, '单次最长行程', 'Longest Drive', 'Trayecto más largo')}</th>
                      <td class="is-tabular">
                        {rep.records.longest_drive_km != null ? (
                          rep.records.longest_drive_id ? (
                            <a onClick={() => onOpenDrive(rep.records.longest_drive_id!)}>
                              {fmtLen(rep.records.longest_drive_km, uLen, 1)}
                            </a>
                          ) : (
                            fmtLen(rep.records.longest_drive_km, uLen, 1)
                          )
                        ) : '—'}
                      </td>
                    </tr>
                    <tr>
                      <th>{pickLang(lang, '最多里程月份', 'Busiest Month', 'Mes con más distancia')}</th>
                      <td class="is-tabular">
                        {rep.records.busiest_month ? `${rep.records.busiest_month} (${fmtLen(rep.records.busiest_month_km, uLen, 0)})` : '—'}
                      </td>
                    </tr>
                    <tr>
                      <th>{pickLang(lang, '最多里程日期', 'Busiest Day', 'Día con más distancia')}</th>
                      <td class="is-tabular">
                        {rep.records.busiest_day ? `${rep.records.busiest_day} (${fmtLen(rep.records.busiest_day_km, uLen, 0)})` : '—'}
                      </td>
                    </tr>
                    <tr>
                      <th>{pickLang(lang, '最高车速', 'Top Speed', 'Velocidad máxima')}</th>
                      <td class="is-tabular">{rep.records.top_speed_kmh != null ? `${fmtLen(rep.records.top_speed_kmh, uLen, 0)}/h` : '—'}</td>
                    </tr>
                    <tr>
                      <th>{pickLang(lang, '最快充电峰值', 'Fastest Charge', 'Carga más rápida')}</th>
                      <td class="is-tabular">{rep.records.fastest_charge_kw != null ? `${rep.records.fastest_charge_kw} kW` : '—'}</td>
                    </tr>
                    <tr>
                      <th>{pickLang(lang, '温差范围', 'Temperature Span', 'Rango de temperatura')}</th>
                      <td class="is-tabular">
                        {fmtTemp(rep.records.coldest_temp_c, uTemp)} ~ {fmtTemp(rep.records.hottest_temp_c, uTemp)}
                      </td>
                    </tr>
                  </tbody>
                </table>
              </div>
            </div>

            <div class="column is-6">
              <div class="box mb-0" style={{ height: '100%' }}>
                <h3 class="title is-6 mb-2">{t(lang, 'yr.battery_snap')}</h3>
                <table class="table is-narrow is-fullwidth is-size-7 mb-0">
                  <tbody>
                    <tr>
                      <th>{pickLang(lang, '年内可用容量', 'Year Capacity', 'Capacidad del año')}</th>
                      <td class="is-tabular">
                        {rep.battery_snapshot.start_kwh != null ? `${rep.battery_snapshot.start_kwh.toFixed(1)}` : '—'} → {rep.battery_snapshot.end_kwh != null ? `${rep.battery_snapshot.end_kwh.toFixed(1)} kWh` : '—'}
                      </td>
                    </tr>
                    <tr>
                      <th>{pickLang(lang, '当前健康度', 'Current SoH', 'SoH actual')}</th>
                      <td class="is-tabular">{rep.battery_snapshot.health_pct != null ? `${rep.battery_snapshot.health_pct.toFixed(1)}%` : '—'}</td>
                    </tr>
                    <tr>
                      <th>{t(lang, 'bat.loss_yr')}</th>
                      <td class="is-tabular">{rep.battery_snapshot.loss_pct_per_year != null ? `${rep.battery_snapshot.loss_pct_per_year.toFixed(2)}% / yr` : '—'}</td>
                    </tr>
                    <tr>
                      <th>{t(lang, 'bat.loss_10k')}</th>
                      <td class="is-tabular">{rep.battery_snapshot.loss_pct_per_10k_km != null ? `${rep.battery_snapshot.loss_pct_per_10k_km.toFixed(2)}%` : '—'}</td>
                    </tr>
                    <tr>
                      <th>{t(lang, 'bat.est_100k')}</th>
                      <td class="is-tabular">{rep.battery_snapshot.projected_100k_km_pct != null ? `${rep.battery_snapshot.projected_100k_km_pct.toFixed(1)}%` : '—'}</td>
                    </tr>
                    <tr>
                      <th>{t(lang, 'bat.est_200k')}</th>
                      <td class="is-tabular">{rep.battery_snapshot.projected_200k_km_pct != null ? `${rep.battery_snapshot.projected_200k_km_pct.toFixed(1)}%` : '—'}</td>
                    </tr>
                  </tbody>
                </table>
              </div>
            </div>
          </div>

          {rep.top_places.length > 0 && (
            <div class="box mb-0 gf-table-wrap">
              <h3 class="title is-6 mb-2">{t(lang, 'yr.top_places')}</h3>
              <table class="table is-narrow is-striped is-fullwidth is-size-7 mb-0 tm-resp-table">
                <thead>
                  <tr>
                    <th>{pickLang(lang, '地点', 'Place', 'Lugar')}</th>
                    <th>{pickLang(lang, '到达次数', 'Arrivals', 'Llegadas')}</th>
                    <th>{pickLang(lang, '累计停留', 'Stay', 'Estancia')}</th>
                    <th>{pickLang(lang, '充电量', 'Energy', 'Energía')}</th>
                  </tr>
                </thead>
                <tbody>
                  {rep.top_places.map((p, i) => (
                    <tr key={i}>
                      <td data-label={pickLang(lang, '地点', 'Place', 'Lugar')}>
                        {p.pinned_home && <span class="tag is-link is-light is-small mr-1">{t(lang, 'place.home_badge')}</span>}
                        {p.name}
                      </td>
                      <td data-label={pickLang(lang, '到达次数', 'Arrivals', 'Llegadas')} class="is-tabular">{p.arrivals}</td>
                      <td data-label={pickLang(lang, '累计停留', 'Stay', 'Estancia')} class="is-tabular">{p.total_stay_hours.toFixed(1)} h</td>
                      <td data-label={pickLang(lang, '充电量', 'Energy', 'Energía')} class="is-tabular">{p.charge_energy_kwh.toFixed(1)} kWh</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </>
      ) : null}

      {shareOpen && shareData && (
        <ShareCardModal
          data={shareData}
          filename={`year-review-${rep?.year || 'all'}.png`}
          lang={lang}
          onClose={() => setShareOpen(false)}
        />
      )}
    </div>
  );
}
