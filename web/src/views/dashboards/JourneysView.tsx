import { useEffect, useRef, useState } from 'preact/hooks';
import {
  api,
  DrivePickerRow,
  FeaturePrefs,
  fmtLen,
  fmtTemp,
  GlobalSettings,
  isAbortError,
  JourneyRoute,
  journeysApi,
  JourneySuggestion,
  JourneySummary,
  weatherApi,
  WeatherPoint,
} from '../../lib/api';
import { simplifyTrackPolyline } from '../../lib/downsample';
import { OsmMap } from '../../components/GrafanaWidgets';
import { ShareCardModal } from '../../components/ShareCardModal';
import { ShareCardData } from '../../lib/shareCard';
import { Lang, pickLang, t } from '../../lib/i18n';
import { pressableProps, useEscapeKey } from '../../lib/a11y';

interface Props {
  carId: number;
  carName: string;
  settings: GlobalSettings;
  prefs: FeaturePrefs;
  lang: Lang;
  embedded?: boolean;
  onOpenDrive: (driveId: number) => void;
}

function fmtLocalIso(raw: string | null | undefined, dateOnly = false): string {
  if (!raw) return '';
  const hasTz = /[zZ]|[+-]\d{2}:\d{2}$/.test(raw);
  const d = new Date(hasTz ? raw : `${raw.replace(' ', 'T')}Z`);
  if (!Number.isFinite(d.getTime())) {
    return dateOnly ? raw.slice(0, 10) : raw.slice(0, 16).replace('T', ' ');
  }
  const pad = (n: number) => String(n).padStart(2, '0');
  const ymd = `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
  return dateOnly ? ymd : `${ymd} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function fmtDur(min: number, lang: Lang): string {
  const h = Math.floor(min / 60);
  const m = min % 60;
  if (lang === 'zh') return h > 0 ? `${h}小时 ${m}分` : `${m}分`;
  if (lang === 'es') return h > 0 ? `${h} h ${m} min` : `${m} min`;
  return h > 0 ? `${h}h ${m}m` : `${m}m`;
}

export function JourneysView({ carId, carName, settings, prefs, lang, embedded = false, onOpenDrive }: Props) {
  const [items, setItems] = useState<JourneySummary[]>([]);
  const [suggestions, setSuggestions] = useState<JourneySuggestion[]>([]);
  const [gapHours, setGapHours] = useState(6);
  const [loading, setLoading] = useState(true);
  const [err, setErr] = useState<string | null>(null);
  const [expandedId, setExpandedId] = useState<number | null>(null);
  const [routes, setRoutes] = useState<Record<number, JourneyRoute>>({});
  const [weatherMap, setWeatherMap] = useState<Record<number, WeatherPoint | null>>({});
  const [editing, setEditing] = useState<{ id: number; title: string; notes: string } | null>(null);
  const [shareState, setShareState] = useState<{ data: ShareCardData; filename: string } | null>(null);
  const [createOpen, setCreateOpen] = useState(false);
  useEscapeKey(editing != null, () => setEditing(null));
  useEscapeKey(createOpen, () => setCreateOpen(false));
  const [recentDrives, setRecentDrives] = useState<DrivePickerRow[]>([]);
  const [newTitle, setNewTitle] = useState('');
  const [newNotes, setNewNotes] = useState('');
  const [pickedIds, setPickedIds] = useState<number[]>([]);
  const [busy, setBusy] = useState(false);

  const uLen = settings.unit_of_length;
  const uTemp = settings.unit_of_temperature;
  const prevCarIdRef = useRef(carId);
  const carEpochRef = useRef(0);
  const pickerSeqRef = useRef(0);
  const aliveRef = useRef(true);
  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  async function loadAll(signal?: AbortSignal) {
    setLoading(true);
    setErr(null);
    try {
      const [list, sugs] = await Promise.all([
        journeysApi.list(carId, signal),
        journeysApi.suggestions(carId, gapHours, 20, signal),
      ]);
      if (!signal?.aborted) {
        setItems(list);
        setSuggestions(sugs);
      }
    } catch (e: any) {
      if (!signal?.aborted && !isAbortError(e)) {
        setErr(e?.message || String(e));
      }
    } finally {
      if (!signal?.aborted) setLoading(false);
    }
  }

  useEffect(() => {
    if (prevCarIdRef.current !== carId) {
      prevCarIdRef.current = carId;
      carEpochRef.current += 1;
      setExpandedId(null);
      setRoutes({});
      setWeatherMap({});
      setEditing(null);
      setCreateOpen(false);
      setShareState(null);
    }
    const ac = new AbortController();
    loadAll(ac.signal);
    return () => ac.abort();
  }, [carId, gapHours]);

  async function toggleExpand(j: JourneySummary) {
    if (expandedId === j.id) {
      setExpandedId(null);
      return;
    }
    setExpandedId(j.id);
    const reqEpoch = carEpochRef.current;
    if (!routes[j.id]) {
      journeysApi
        .route(j.id)
        .then((r) => {
          if (aliveRef.current && carEpochRef.current === reqEpoch) {
            const totalPts = r.segments.reduce((acc, s) => acc + s.length, 0);
            const segments =
              totalPts > 4000
                ? r.segments.map((s) =>
                    s.length <= 2
                      ? s
                      : simplifyTrackPolyline(s, Math.max(2, Math.round((s.length * 4000) / totalPts)))
                  )
                : r.segments;
            setRoutes((prev) => ({ ...prev, [j.id]: { ...r, segments } }));
          }
        })
        .catch(() => {});
    }
    if (
      prefs.weather_enabled &&
      !(j.id in weatherMap) &&
      j.start_lat != null &&
      j.start_lon != null &&
      j.start_date_ts_ms != null
    ) {
      weatherApi
        .lookup(j.start_lat, j.start_lon, j.start_date_ts_ms)
        .then((w) => {
          if (aliveRef.current && carEpochRef.current === reqEpoch) {
            setWeatherMap((prev) => ({ ...prev, [j.id]: w }));
          }
        })
        .catch(() => {});
    }
  }

  async function openShare(j: JourneySummary) {
    const reqEpoch = carEpochRef.current;
    let route = routes[j.id];
    if (!route) {
      try {
        route = await journeysApi.route(j.id);
        if (!aliveRef.current || carEpochRef.current !== reqEpoch) return;
        setRoutes((prev) => ({ ...prev, [j.id]: route }));
      } catch {
        if (!aliveRef.current || carEpochRef.current !== reqEpoch) return;
        // Optional route silhouette
      }
    }
    if (!aliveRef.current || carEpochRef.current !== reqEpoch) return;
    const w = weatherMap[j.id];
    const data: ShareCardData = {
      eyebrow: pickLang(lang, '多段旅程战报', 'Journey Recap', 'Resumen del viaje'),
      title: j.title,
      subtitle: `${j.start_address || '—'} → ${j.end_address || '—'}`,
      badge: w?.temp_c != null ? fmtTemp(w.temp_c, uTemp) : `${j.drive_count} ${pickLang(lang, '段', 'legs', 'etapas')}`,
      routeSegments: route?.segments,
      stats: [
        { label: pickLang(lang, '总里程', 'Distance', 'Distancia'), value: `${j.distance.toFixed(1)} ${uLen}`, accent: true },
        { label: pickLang(lang, '总时长', 'Duration', 'Duración'), value: fmtDur(j.duration_min, lang) },
        { label: pickLang(lang, '耗电量', 'Consumed', 'Consumido'), value: `${j.consumption_kwh.toFixed(1)} kWh` },
        { label: pickLang(lang, '平均能耗', 'Efficiency', 'Eficiencia'), value: `${j.efficiency_wh_per_dist.toFixed(0)} Wh/${uLen}` },
        { label: pickLang(lang, '途中充电', 'Charging', 'Cargas'), value: `${j.charge_count}× · ${j.charge_energy_kwh.toFixed(1)} kWh` },
        { label: pickLang(lang, '行程段数', 'Legs', 'Etapas'), value: String(j.drive_count) },
      ],
      footerLeft: `TeslaMate-RS · ${carName}`,
      footerRight: fmtLocalIso(j.start_date, true),
    };
    setShareState({ data, filename: `journey-${j.id}.png` });
  }

  async function saveSuggestion(s: JourneySuggestion) {
    setBusy(true);
    try {
      await journeysApi.create({
        car_id: carId,
        title: s.suggested_title,
        drive_ids: s.drive_ids,
      });
      await loadAll();
    } catch (e: any) {
      setErr(e?.message || String(e));
    } finally {
      setBusy(false);
    }
  }

  async function openCreateModal() {
    const reqEpoch = carEpochRef.current;
    const seq = ++pickerSeqRef.current;
    setCreateOpen(true);
    setNewTitle('');
    setNewNotes('');
    setPickedIds([]);
    setRecentDrives([]);
    try {
      const list = await api.drivesPicker(carId, { range: '90d' });
      if (aliveRef.current && carEpochRef.current === reqEpoch && pickerSeqRef.current === seq) {
        setRecentDrives(list.slice(0, 50));
      }
    } catch {
      if (aliveRef.current && carEpochRef.current === reqEpoch && pickerSeqRef.current === seq) {
        setRecentDrives([]);
      }
    }
  }

  async function submitCreate() {
    if (!newTitle.trim() || pickedIds.length === 0) return;
    setBusy(true);
    try {
      await journeysApi.create({
        car_id: carId,
        title: newTitle.trim(),
        notes: newNotes.trim(),
        drive_ids: pickedIds,
      });
      setCreateOpen(false);
      await loadAll();
    } catch (e: any) {
      setErr(e?.message || String(e));
    } finally {
      setBusy(false);
    }
  }

  if (!prefs.journeys_enabled) {
    return (
      <div class="notification is-info is-light is-size-7">
        {pickLang(lang, '多段旅程功能已在设置中关闭。', 'Journeys module is disabled in Settings.', 'El módulo de viajes está desactivado en Ajustes.')}
      </div>
    );
  }

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: embedded ? '0.85rem' : '1rem' }}>
      {embedded ? (
        <div class="is-flex is-flex-wrap-wrap is-justify-content-space-between is-align-items-center" style={{ gap: '0.5rem' }}>
          <h4 class="title is-6 mb-0">
            {t(lang, 'jrn.title')}
            {!loading && items.length > 0 ? ` (${items.length})` : ''}
          </h4>
          <button type="button" class="button is-small is-link" onClick={openCreateModal}>
            + {t(lang, 'jrn.new')}
          </button>
        </div>
      ) : (
        <div class="box py-3 px-4 mb-0 is-flex is-flex-wrap-wrap is-justify-content-space-between is-align-items-center" style={{ gap: '0.5rem' }}>
          <div>
            <h2 class="title is-5 mb-0">{t(lang, 'jrn.title')}</h2>
            <p class="is-size-7 has-text-grey">
              {pickLang(
                lang,
                '将多段连贯出行合并为一次完整旅程，聚合里程、耗时、途中充电与路线预览。',
                'Combine multi-leg drives into single journeys with combined stats, charging, and route preview.',
                'Combina varios trayectos en un único viaje con estadísticas, cargas y vista previa de ruta.'
              )}
            </p>
          </div>
          <button type="button" class="button is-small is-link" onClick={openCreateModal}>
            + {t(lang, 'jrn.new')}
          </button>
        </div>
      )}

      {err && <div class="notification is-warning is-light is-size-7 mb-0">{err}</div>}

      {loading ? (
        <div class={`${embedded ? 'tm-subcard' : 'box mb-0'} has-text-centered py-5 is-size-7 has-text-grey`}>{t(lang, 'common.loading')}</div>
      ) : (
        <>
          {items.length === 0 ? (
            <div class={`${embedded ? 'tm-subcard' : 'box mb-0'} has-text-centered py-4 is-size-7 has-text-grey`}>{t(lang, 'jrn.empty')}</div>
          ) : (
            <div style={{ display: 'flex', flexDirection: 'column', gap: '0.75rem' }}>
              {items.map((j) => {
                const isOpen = expandedId === j.id;
                const route = routes[j.id];
                const weather = weatherMap[j.id];
                return (
                  <div key={j.id} class={embedded ? 'tm-subcard' : 'box mb-0'}>
                    <div class="is-flex is-flex-wrap-wrap is-justify-content-space-between is-align-items-center" style={{ gap: '0.5rem' }}>
                      <div
                        style={{ cursor: 'pointer', flex: 1, minWidth: '200px' }}
                        aria-expanded={isOpen}
                        {...pressableProps(() => toggleExpand(j))}
                      >
                        <div class="is-flex is-align-items-center" style={{ gap: '0.5rem', flexWrap: 'wrap' }}>
                          <strong class="is-size-6">{j.title}</strong>
                          <span class="tag is-light is-tabular">
                            {j.drive_count} {pickLang(lang, '段', 'legs', 'etapas')}
                          </span>
                          {weather?.temp_c != null && (
                            <span class="tm-weather-pill is-tabular">
                              {fmtTemp(weather.temp_c, uTemp)} · {weather.condition}
                            </span>
                          )}
                        </div>
                        <div class="is-size-7 has-text-grey mt-1">
                          {fmtLocalIso(j.start_date)} · {j.start_address || '—'} → {j.end_address || '—'}
                        </div>
                      </div>
                      <div class="is-flex is-align-items-center is-flex-wrap-wrap" style={{ gap: '0.6rem' }}>
                        <span class="is-tabular has-text-weight-semibold">
                          {j.distance.toFixed(1)} {uLen}
                        </span>
                        <span class="is-size-7 has-text-grey is-tabular">{fmtDur(j.duration_min, lang)}</span>
                        <span class="is-size-7 has-text-grey is-tabular">
                          {j.efficiency_wh_per_dist.toFixed(0)} Wh/{uLen}
                        </span>
                        {prefs.share_cards_enabled && (
                          <button type="button" class="button is-small is-light" onClick={() => openShare(j)}>
                            {t(lang, 'share.btn')}
                          </button>
                        )}
                        <button
                          type="button"
                          disabled={busy}
                          class="button is-small is-light"
                          onClick={() => setEditing({ id: j.id, title: j.title, notes: j.notes })}
                        >
                          {t(lang, 'common.edit')}
                        </button>
                        <button
                          type="button"
                          disabled={busy}
                          class="button is-small is-danger is-light"
                          onClick={async () => {
                            const confirmMsg =
                              pickLang(
                              lang,
                              `确定删除旅程「${j.title}」吗？（不会删除原始行程记录）`,
                              `Delete journey "${j.title}"? (Underlying drives will not be deleted.)`,
                              `¿Eliminar el viaje «${j.title}»? (Los trayectos originales no se eliminarán).`
                            );
                            if (typeof window !== 'undefined' && !window.confirm(confirmMsg)) return;
                            setBusy(true);
                            try {
                              await journeysApi.remove(j.id);
                              if (expandedId === j.id) setExpandedId(null);
                              await loadAll();
                            } catch (e: any) {
                              setErr(e?.message || String(e));
                            } finally {
                              setBusy(false);
                            }
                          }}
                        >
                          {t(lang, 'common.delete')}
                        </button>
                      </div>
                    </div>

                    {isOpen && (
                      <div class="mt-3 pt-3" style={{ borderTop: '1px solid var(--tm-border)' }}>
                        {j.notes && <p class="is-size-7 mb-2">{j.notes}</p>}
                        {route && route.segments.length > 0 && (
                          <div class="mb-3" style={{ borderRadius: '10px', overflow: 'hidden' }}>
                            <OsmMap polylines={route.segments} height={240} showGcjToggle />
                          </div>
                        )}
                        <div class="tm-activity-list">
                          {j.legs.map((leg) => (
                            <button
                              key={leg.drive_id}
                              type="button"
                              class="tm-activity-row"
                              onClick={() => onOpenDrive(leg.drive_id)}
                            >
                              <div class="tm-activity-main">
                                <span class="tm-activity-route">
                                  {leg.start_address || '—'} → {leg.end_address || '—'}
                                </span>
                                <span class="tm-activity-meta is-tabular">
                                  #{leg.drive_id} · {fmtLocalIso(leg.start_date)} · {leg.duration_min} min
                                </span>
                              </div>
                              <div class="tm-activity-right is-tabular">
                                <strong>{leg.distance.toFixed(1)} {uLen}</strong>
                                <span>{leg.consumption_kwh.toFixed(2)} kWh</span>
                              </div>
                              <span class="tm-activity-arrow">›</span>
                            </button>
                          ))}
                        </div>
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          )}

          {/* Suggestions */}
          <div class={embedded ? 'tm-subcard' : 'box mb-0'}>
            <div class="is-flex is-flex-wrap-wrap is-justify-content-space-between is-align-items-center mb-3" style={{ gap: '0.5rem' }}>
              <h3 class="title is-6 mb-0">{t(lang, 'jrn.suggestions')}</h3>
              <div class="is-flex is-align-items-center" style={{ gap: '0.4rem' }}>
                <span class="is-size-7 has-text-grey">{pickLang(lang, '间隔上限', 'Max gap', 'Separación máxima')}:</span>
                <div class="select is-small">
                  <select value={gapHours} onChange={(e) => setGapHours(Number((e.target as HTMLSelectElement).value))}>
                    {[3, 6, 12, 24].map((h) => (
                      <option key={h} value={h}>{h}h</option>
                    ))}
                  </select>
                </div>
              </div>
            </div>
            {suggestions.length === 0 ? (
              <p class="is-size-7 has-text-grey">{t(lang, 'common.no_data')}</p>
            ) : (
              <div class="tm-activity-list">
                {suggestions.map((s, idx) => (
                  <div key={idx} class="tm-activity-row" style={{ cursor: 'default' }}>
                    <div class="tm-activity-main">
                      <span class="tm-activity-route">{s.suggested_title}</span>
                      <span class="tm-activity-meta is-tabular">
                        {s.drive_ids.length} {pickLang(lang, '段', 'legs', 'etapas')} · {fmtLen(s.distance_km, uLen, 1)} · {fmtDur(s.duration_min, lang)}
                      </span>
                    </div>
                    <button
                      type="button"
                      disabled={busy}
                      class="button is-small is-link is-light"
                      onClick={() => saveSuggestion(s)}
                    >
                      {t(lang, 'jrn.save_suggestion')}
                    </button>
                  </div>
                ))}
              </div>
            )}
          </div>
        </>
      )}

      {editing && (
        <div class="modal is-active">
          <div class="modal-background" onClick={() => setEditing(null)} />
          <div class="modal-card" role="dialog" aria-modal="true" aria-label={t(lang, 'common.edit')} style={{ maxWidth: '460px' }}>
            <header class="modal-card-head py-3">
              <p class="modal-card-title is-size-6">{t(lang, 'common.edit')}</p>
              <button type="button" class="delete" aria-label={t(lang, 'common.close')} onClick={() => setEditing(null)} />
            </header>
            <section class="modal-card-body">
              <div class="field">
                <label class="label is-small">{pickLang(lang, '标题', 'Title', 'Título')}</label>
                <input
                  type="text"
                  class="input is-small"
                  value={editing.title}
                  onInput={(e) => setEditing({ ...editing, title: (e.target as HTMLInputElement).value })}
                />
              </div>
              <div class="field">
                <label class="label is-small">{pickLang(lang, '备注', 'Notes', 'Notas')}</label>
                <textarea
                  class="textarea is-small"
                  rows={3}
                  value={editing.notes}
                  onInput={(e) => setEditing({ ...editing, notes: (e.target as HTMLTextAreaElement).value })}
                />
              </div>
            </section>
            <footer class="modal-card-foot py-2 is-justify-content-flex-end" style={{ gap: '0.5rem' }}>
              <button type="button" class="button is-small" onClick={() => setEditing(null)}>
                {t(lang, 'common.cancel')}
              </button>
              <button
                type="button"
                disabled={busy || !editing.title.trim()}
                class="button is-small is-link"
                onClick={async () => {
                  setBusy(true);
                  try {
                    await journeysApi.update(editing.id, {
                      title: editing.title.trim(),
                      notes: editing.notes,
                    });
                    setEditing(null);
                    await loadAll();
                  } catch (e: any) {
                    setErr(e?.message || String(e));
                  } finally {
                    setBusy(false);
                  }
                }}
              >
                {t(lang, 'common.save')}
              </button>
            </footer>
          </div>
        </div>
      )}

      {createOpen && (
        <div class="modal is-active">
          <div class="modal-background" onClick={() => setCreateOpen(false)} />
          <div class="modal-card" role="dialog" aria-modal="true" aria-label={t(lang, 'jrn.new')} style={{ maxWidth: '560px' }}>
            <header class="modal-card-head py-3">
              <p class="modal-card-title is-size-6">{t(lang, 'jrn.new')}</p>
              <button type="button" class="delete" aria-label={t(lang, 'common.close')} onClick={() => setCreateOpen(false)} />
            </header>
            <section class="modal-card-body">
              <div class="field">
                <label class="label is-small">{pickLang(lang, '旅程标题', 'Title', 'Título del viaje')}</label>
                <input
                  type="text"
                  class="input is-small"
                  placeholder={pickLang(lang, '例如：周末自驾厦门', 'e.g. Weekend Road Trip', 'p. ej., escapada de fin de semana')}
                  value={newTitle}
                  onInput={(e) => setNewTitle((e.target as HTMLInputElement).value)}
                />
              </div>
              <div class="field">
                <label class="label is-small">{pickLang(lang, '备注（可选）', 'Notes (optional)', 'Notas (opcional)')}</label>
                <input
                  type="text"
                  class="input is-small"
                  value={newNotes}
                  onInput={(e) => setNewNotes((e.target as HTMLInputElement).value)}
                />
              </div>
              <div class="field">
                <label class="label is-small">
                  {pickLang(lang, `选择行程 (${pickedIds.length})`, `Select drives (${pickedIds.length})`, `Seleccionar trayectos (${pickedIds.length})`)}
                </label>
                <div style={{ maxHeight: '240px', overflowY: 'auto', border: '1px solid var(--tm-border)', borderRadius: '8px', padding: '0.4rem' }}>
                  {recentDrives.map((d) => {
                    const checked = pickedIds.includes(d.drive_id);
                    return (
                      <label key={d.drive_id} class="checkbox is-flex is-align-items-center py-1 px-2 is-size-7" style={{ gap: '0.5rem' }}>
                        <input
                          type="checkbox"
                          checked={checked}
                          onChange={() =>
                            setPickedIds((prev) =>
                              checked ? prev.filter((x) => x !== d.drive_id) : [...prev, d.drive_id]
                            )
                          }
                        />
                        <span class="is-tabular">
                          #{d.drive_id} · {fmtLocalIso(d.start_date)} · {d.distance != null ? `${Number(d.distance).toFixed(1)} ${uLen}` : '—'} · {d.start_address || '—'} → {d.end_address || '—'}
                        </span>
                      </label>
                    );
                  })}
                </div>
              </div>
            </section>
            <footer class="modal-card-foot py-2 is-justify-content-flex-end" style={{ gap: '0.5rem' }}>
              <button type="button" class="button is-small" onClick={() => setCreateOpen(false)}>
                {t(lang, 'common.cancel')}
              </button>
              <button
                type="button"
                disabled={busy || !newTitle.trim() || pickedIds.length === 0}
                class="button is-small is-link"
                onClick={submitCreate}
              >
                {t(lang, 'common.save')}
              </button>
            </footer>
          </div>
        </div>
      )}

      {shareState && (
        <ShareCardModal
          data={shareState.data}
          filename={shareState.filename}
          lang={lang}
          onClose={() => setShareState(null)}
        />
      )}
    </div>
  );
}
