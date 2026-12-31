import { useEffect, useId, useRef, useState } from 'preact/hooks';
import {
  DEFAULT_FEATURE_PREFS,
  deviceTokensApi,
  DeviceTokenSummary,
  featureApi,
  FeaturePrefs,
  PairingCodeSummary,
  pushApi,
  PushSubSummary,
} from '../lib/api';
import { Lang, pickLang, t } from '../lib/i18n';

interface Props {
  prefs: FeaturePrefs;
  lang: Lang;
  onPrefsChanged: (next: FeaturePrefs) => void;
  CollapsibleBox: (props: { id: string; title: string; defaultOpen?: boolean; children: any }) => any;
}

function urlBase64ToUint8Array(base64String: string): Uint8Array<ArrayBuffer> {
  const padding = '='.repeat((4 - (base64String.length % 4)) % 4);
  const base64 = (base64String + padding).replace(/-/g, '+').replace(/_/g, '/');
  const raw = atob(base64);
  const out = new Uint8Array(new ArrayBuffer(raw.length));
  for (let i = 0; i < raw.length; i++) out[i] = raw.charCodeAt(i);
  return out;
}

function arrayBufferToB64Url(buf: ArrayBuffer | null): string {
  if (!buf) return '';
  const bytes = new Uint8Array(buf);
  let bin = '';
  for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
  return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

const CARD_LABEL: Record<string, { zh: string; en: string; es: string }> = {
  kpis: { zh: '核心 KPI 指标卡', en: '30-Day KPI Cards', es: 'Tarjetas KPI de 30 días' },
  temp_efficiency: { zh: '温度与能耗分布卡', en: 'Temperature & Efficiency Card', es: 'Tarjeta de temperatura y eficiencia' },
  activity: { zh: '近期行程与充电记录', en: 'Recent Drives & Charges', es: 'Trayectos y cargas recientes' },
};

function Toggle({
  label,
  ariaLabel,
  desc,
  checked,
  disabled = false,
  onChange,
}: {
  label: string;
  ariaLabel?: string;
  desc?: string;
  checked: boolean;
  disabled?: boolean;
  onChange: (v: boolean) => void;
}) {
  const swId = useId();
  return (
    <div class="tm-feature-row">
      <div>
        <div class="has-text-weight-medium is-size-7">{label}</div>
        {desc && <div class="is-size-7 has-text-grey">{desc}</div>}
      </div>
      <div class="field mb-0" style={{ flexShrink: 0 }}>
        <input
          id={swId}
          type="checkbox"
          class="switch is-rounded is-success"
          disabled={disabled}
          checked={checked}
          onChange={(e) => onChange((e.target as HTMLInputElement).checked)}
        />
        <label for={swId} aria-label={ariaLabel || label} />
      </div>
    </div>
  );
}

export function FeatureSettingsTab({ prefs, lang, onPrefsChanged, CollapsibleBox }: Props) {
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState<string | null>(null);

  // Tokens & pairing codes
  const [tokens, setTokens] = useState<DeviceTokenSummary[]>([]);
  const [pairCodes, setPairCodes] = useState<PairingCodeSummary[]>([]);
  const [tokLabel, setTokLabel] = useState('');
  const [tokScope, setTokScope] = useState<'readonly' | 'mcp'>('readonly');
  const [tokDays, setTokDays] = useState<string>('90');
  const [newPlainToken, setNewPlainToken] = useState<string | null>(null);
  const [pairLabel, setPairLabel] = useState('');
  const [pairScope, setPairScope] = useState<'readonly' | 'mcp'>('readonly');
  const [pairTtl, setPairTtl] = useState(15);
  const [newPairCode, setNewPairCode] = useState<string | null>(null);

  // Web Push
  const [vapidPub, setVapidPub] = useState('');
  const [pushSubs, setPushSubs] = useState<PushSubSummary[]>([]);
  const [pushLabel, setPushLabel] = useState('');

  const aliveRef = useRef(true);
  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  async function refreshSecurityLists() {
    if (!prefs.device_tokens_enabled && !prefs.web_push_enabled) return;
    try {
      const [tokRes, pushRes] = await Promise.all([
        prefs.device_tokens_enabled ? deviceTokensApi.list().catch(() => null) : Promise.resolve(null),
        prefs.web_push_enabled ? pushApi.getConfig().catch(() => null) : Promise.resolve(null),
      ]);
      if (!aliveRef.current) return;
      if (tokRes) {
        setTokens(tokRes.tokens);
        setPairCodes(tokRes.pairing_codes);
      }
      if (pushRes) {
        setVapidPub(pushRes.vapid_public_key);
        setPushSubs(pushRes.subscriptions);
      }
    } catch {
      // Ignored for readonly views
    }
  }

  useEffect(() => {
    refreshSecurityLists();
  }, [prefs.device_tokens_enabled, prefs.web_push_enabled]);

  async function patch(p: Partial<FeaturePrefs>) {
    setBusy(true);
    setMsg(null);
    try {
      const next = await featureApi.patchPrefs(p);
      if (aliveRef.current) onPrefsChanged(next);
    } catch (e: any) {
      if (aliveRef.current) setMsg(e?.message || String(e));
    } finally {
      if (aliveRef.current) setBusy(false);
    }
  }

  function patchBoundedNumber(
    raw: string,
    min: number,
    max: number,
    build: (val: number) => Partial<FeaturePrefs>
  ) {
    const trimmed = raw.trim();
    if (!trimmed) return;
    const n = Number(trimmed);
    if (!Number.isFinite(n) || n < min || n > max) return;
    patch(build(n));
  }

  function moveCard(idx: number, delta: number) {
    const cur = [...(prefs.home_card_order || DEFAULT_FEATURE_PREFS.home_card_order)];
    const target = idx + delta;
    if (target < 0 || target >= cur.length) return;
    [cur[idx], cur[target]] = [cur[target], cur[idx]];
    patch({ home_card_order: cur });
  }

  async function subscribeBrowserPush() {
    if (typeof navigator === 'undefined' || !('serviceWorker' in navigator) || !('PushManager' in window)) {
      setMsg(pickLang(lang, '当前浏览器不支持 Web Push。', 'Web Push is not supported in this browser.', 'Este navegador no admite Web Push.'));
      return;
    }
    setBusy(true);
    setMsg(null);
    try {
      const reg = await navigator.serviceWorker.register('./sw.js');
      const perm = await Notification.requestPermission();
      if (perm !== 'granted') {
        throw new Error(pickLang(lang, '未授予浏览器通知权限。', 'Notification permission denied.', 'Permiso de notificaciones denegado.'));
      }
      const key = vapidPub || (await pushApi.getConfig()).vapid_public_key;
      const sub = await reg.pushManager.subscribe({
        userVisibleOnly: true,
        applicationServerKey: urlBase64ToUint8Array(key),
      });
      await pushApi.subscribe({
        endpoint: sub.endpoint,
        p256dh: arrayBufferToB64Url(sub.getKey('p256dh')),
        auth: arrayBufferToB64Url(sub.getKey('auth')),
        label: pushLabel.trim() || navigator.userAgent.slice(0, 32),
      });
      setPushLabel('');
      await refreshSecurityLists();
      setMsg(pickLang(lang, '已成功订阅当前浏览器推送。', 'Browser subscribed to Web Push.', 'Navegador suscrito a Web Push.'));
    } catch (e: any) {
      setMsg(e?.message || String(e));
    } finally {
      setBusy(false);
    }
  }

  const mcpOrigin = typeof window !== 'undefined' ? window.location.origin : 'http://localhost:4000';
  const mcpSnippet = JSON.stringify(
    {
      mcpServers: {
        'teslamate-rs': {
          url: `${mcpOrigin}/mcp`,
          headers: { Authorization: 'Bearer <tmrs_token>' },
        },
      },
    },
    null,
    2
  );

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: '1rem' }}>
      {msg && <div class="notification is-info is-light is-size-7 py-2 px-3 mb-0">{msg}</div>}
      <p class="is-size-7 has-text-grey mb-0">{t(lang, 'feat.sub')}</p>

      <CollapsibleBox id="feat-repark" title={t(lang, 'feat.repark')} defaultOpen>
        <Toggle disabled={busy}
          label={pickLang(lang, '启用此功能', 'Enable module', 'Activar módulo')}
          ariaLabel={t(lang, 'feat.repark')}
          desc={t(lang, 'feat.repark_desc')}
          checked={prefs.repark_collapse_enabled}
          onChange={(v) => patch({ repark_collapse_enabled: v })}
        />
        {prefs.repark_collapse_enabled && (
          <div class="columns is-mobile mt-2 mb-0">
            <div class="column is-6">
              <label class="label is-small">{pickLang(lang, '最大间隔（分钟）', 'Max gap (min)', 'Intervalo máx. (min)')}</label>
              <input
                type="number"
                min={1}
                max={60}
                class="input is-small is-tabular"
                value={prefs.repark_max_gap_min}
                onChange={(e) =>
                  patchBoundedNumber((e.target as HTMLInputElement).value, 1, 60, (v) => ({
                    repark_max_gap_min: Math.round(v),
                  }))
                }
              />
            </div>
            <div class="column is-6">
              <label class="label is-small">{pickLang(lang, '最大距离（km）', 'Max distance (km)', 'Distancia máx. (km)')}</label>
              <input
                type="number"
                min={0.05}
                max={5}
                step={0.05}
                class="input is-small is-tabular"
                value={prefs.repark_max_distance_km}
                onChange={(e) =>
                  patchBoundedNumber((e.target as HTMLInputElement).value, 0.05, 5, (v) => ({
                    repark_max_distance_km: v,
                  }))
                }
              />
            </div>
          </div>
        )}
      </CollapsibleBox>

      <CollapsibleBox id="feat-home" title={t(lang, 'feat.home_widgets')} defaultOpen>
        <Toggle disabled={busy}
          label={pickLang(lang, '24 小时时间轴弹窗', '24h Day Timeline Drawer', 'Cajón de cronología de 24 h')}
          checked={prefs.home_day_timeline_enabled}
          onChange={(v) => patch({ home_day_timeline_enabled: v })}
        />
        <Toggle disabled={busy}
          label={pickLang(lang, '首页温度与能耗分布卡', 'Home Temperature & Efficiency Card', 'Tarjeta de temperatura y eficiencia en inicio')}
          checked={prefs.home_temp_card_enabled}
          onChange={(v) => patch({ home_temp_card_enabled: v })}
        />
        <Toggle disabled={busy}
          label={pickLang(lang, '首页胎压偏低告警角标 + 快捷趋势入口', 'TPMS Low-Pressure Alert & Shortcuts', 'Aviso de presión baja de neumáticos y accesos directos')}
          checked={prefs.home_tpms_alert_enabled}
          onChange={(v) => patch({ home_tpms_alert_enabled: v })}
        />
        {prefs.home_tpms_alert_enabled && (
          <div class="field mt-2" style={{ maxWidth: '220px' }}>
            <label class="label is-small">{pickLang(lang, '低压告警阈值 (bar)', 'Low alert threshold (bar)', 'Umbral de aviso bajo (bar)')}</label>
            <input
              type="number"
              min={1.5}
              max={3.5}
              step={0.05}
              class="input is-small is-tabular"
              value={prefs.home_tpms_low_bar}
              onChange={(e) =>
                patchBoundedNumber((e.target as HTMLInputElement).value, 1.5, 3.5, (v) => ({
                  home_tpms_low_bar: v,
                }))
              }
            />
          </div>
        )}
        <div class="mt-3 pt-2" style={{ borderTop: '1px solid var(--tm-border)' }}>
          <div class="is-flex is-justify-content-space-between is-align-items-center mb-2">
            <span class="is-size-7 has-text-weight-semibold">
              {pickLang(lang, '首页卡片顺序', 'Home Card Order', 'Orden de tarjetas de inicio')}
            </span>
            <button
              type="button"
              class="button is-small is-light"
              onClick={() => patch({ home_card_order: [...DEFAULT_FEATURE_PREFS.home_card_order] })}
            >
              {pickLang(lang, '重置默认', 'Reset', 'Restablecer')}
            </button>
          </div>
          {(prefs.home_card_order || DEFAULT_FEATURE_PREFS.home_card_order).map((id, idx, arr) => (
            <div key={id} class="tm-feature-row">
              <span class="is-size-7">{CARD_LABEL[id]?.[lang] || id}</span>
              <div class="buttons has-addons mb-0">
                <button type="button" class="button is-small" aria-label={pickLang(lang, '上移', 'Move up', 'Subir')} disabled={idx === 0} onClick={() => moveCard(idx, -1)}>
                  ↑
                </button>
                <button type="button" class="button is-small" aria-label={pickLang(lang, '下移', 'Move down', 'Bajar')} disabled={idx === arr.length - 1} onClick={() => moveCard(idx, 1)}>
                  ↓
                </button>
              </div>
            </div>
          ))}
        </div>
      </CollapsibleBox>

      <CollapsibleBox id="feat-modules" title={pickLang(lang, '分析与分享模块', 'Analytics & Sharing Modules', 'Módulos de análisis y uso compartido')} defaultOpen>
        <Toggle disabled={busy}
          label={t(lang, 'feat.journeys')}
          desc={pickLang(lang, '位于「设置 → 高级 · 数据与云备份」数据维护子项目中。', 'Available under Settings → Advanced · Data Maintenance.', 'Disponible en Ajustes → Avanzado · Mantenimiento de datos.')}
          checked={prefs.journeys_enabled}
          onChange={(v) => patch({ journeys_enabled: v })}
        />
        <Toggle disabled={busy}
          label={t(lang, 'feat.year_review')}
          checked={prefs.year_review_enabled}
          onChange={(v) => patch({ year_review_enabled: v })}
        />
        <Toggle disabled={busy}
          label={t(lang, 'feat.places_custom')}
          checked={prefs.places_custom_enabled}
          onChange={(v) => patch({ places_custom_enabled: v })}
        />
        <Toggle disabled={busy}
          label={t(lang, 'feat.weather')}
          checked={prefs.weather_enabled}
          onChange={(v) => patch({ weather_enabled: v })}
        />
        <Toggle disabled={busy}
          label={t(lang, 'feat.share_cards')}
          checked={prefs.share_cards_enabled}
          onChange={(v) => patch({ share_cards_enabled: v })}
        />
      </CollapsibleBox>

      <CollapsibleBox id="feat-mcp" title={t(lang, 'feat.mcp')} defaultOpen={prefs.mcp_enabled}>
        <Toggle disabled={busy}
          label={pickLang(lang, '启用此功能', 'Enable module', 'Activar módulo')}
          ariaLabel={t(lang, 'feat.mcp')}
          desc={t(lang, 'feat.mcp_desc')}
          checked={prefs.mcp_enabled}
          onChange={(v) => patch({ mcp_enabled: v })}
        />
        {prefs.mcp_enabled && (
          <>
            <Toggle disabled={busy}
              label={pickLang(lang, '强制要求 Bearer 只读令牌', 'Require Bearer Read-Only Token', 'Exigir token Bearer de solo lectura')}
              checked={prefs.mcp_require_token}
              onChange={(v) => patch({ mcp_require_token: v })}
            />
            <pre class="is-size-7 mt-2 p-2" style={{ borderRadius: '8px', overflowX: 'auto' }}>
              {mcpSnippet}
            </pre>
          </>
        )}
      </CollapsibleBox>

      <CollapsibleBox id="feat-push" title={t(lang, 'feat.push')} defaultOpen={prefs.web_push_enabled}>
        <Toggle disabled={busy}
          label={pickLang(lang, '启用此功能', 'Enable module', 'Activar módulo')}
          ariaLabel={t(lang, 'feat.push')}
          desc={t(lang, 'feat.push_desc')}
          checked={prefs.web_push_enabled}
          onChange={(v) => patch({ web_push_enabled: v })}
        />
        {prefs.web_push_enabled && (
          <div class="mt-2">
            <Toggle disabled={busy}
              label={pickLang(lang, '行程结束推送摘要', 'Notify on Drive Completion', 'Notificar al finalizar un trayecto')}
              checked={prefs.push_on_drive_end}
              onChange={(v) => patch({ push_on_drive_end: v })}
            />
            <Toggle disabled={busy}
              label={pickLang(lang, '每月 1 日推送上月报告', 'Notify on 1st with Monthly Report', 'Notificar el día 1 con el informe mensual')}
              checked={prefs.push_on_monthly_report}
              onChange={(v) => patch({ push_on_monthly_report: v })}
            />
            <Toggle disabled={busy}
              label={pickLang(lang, '停车异常掉电告警', 'Parking Drain Alert', 'Aviso de descarga al estacionar')}
              checked={prefs.push_on_parking_drain}
              onChange={(v) => patch({ push_on_parking_drain: v })}
            />
            {prefs.push_on_parking_drain && (
              <div class="field mt-1" style={{ maxWidth: '220px' }}>
                <label class="label is-small">{pickLang(lang, '告警阈值 (%)', 'Drain threshold (%)', 'Umbral de aviso (%)')}</label>
                <input
                  type="number"
                  min={1}
                  max={20}
                  step={0.5}
                  class="input is-small is-tabular"
                  value={prefs.push_parking_drain_pct}
                  onChange={(e) =>
                    patchBoundedNumber((e.target as HTMLInputElement).value, 1, 20, (v) => ({
                      push_parking_drain_pct: v,
                    }))
                  }
                />
              </div>
            )}
            <div class="is-flex is-flex-wrap-wrap is-align-items-center mt-3" style={{ gap: '0.5rem' }}>
              <input
                type="text"
                class="input is-small"
                style={{ flex: '1 1 180px', minWidth: '0' }}
                placeholder={pickLang(lang, '设备名称（可选）', 'Device label (optional)', 'Nombre del dispositivo (opcional)')}
                aria-label={pickLang(lang, '设备名称', 'Device label', 'Nombre del dispositivo')}
                value={pushLabel}
                onInput={(e) => setPushLabel((e.target as HTMLInputElement).value)}
              />
              <button type="button" disabled={busy} class="button is-small is-link mb-0" onClick={subscribeBrowserPush}>
                {pickLang(lang, '订阅当前浏览器', 'Subscribe Browser', 'Suscribir navegador')}
              </button>
              <button
                type="button"
                disabled={busy || pushSubs.length === 0}
                class="button is-small is-light mb-0"
                onClick={async () => {
                  setBusy(true);
                  setMsg(null);
                  try {
                    const res = await pushApi.sendTest();
                    const okCount = res.results.filter((r) => r.ok).length;
                    setMsg(
                      lang === 'zh'
                        ? `测试推送已发送：${okCount}/${res.results.length} 成功`
                        : lang === 'es'
                        ? `Notificación de prueba enviada: ${okCount}/${res.results.length} correctas`
                        : `Test push sent: ${okCount}/${res.results.length} succeeded`
                    );
                    await refreshSecurityLists();
                  } catch (e: any) {
                    setMsg(e?.message || String(e));
                  } finally {
                    setBusy(false);
                  }
                }}
              >
                {pickLang(lang, '发送测试', 'Send Test', 'Enviar prueba')}
              </button>
            </div>
            {pushSubs.length > 0 && (
              <div class="mt-2">
                {pushSubs.map((s) => (
                  <div key={s.id} class="tm-feature-row">
                    <span class="is-size-7 is-tabular">
                      <strong>{s.label}</strong> ({s.endpoint_host})
                      {!s.enabled && <span class="tag is-warning is-light ml-1">{t(lang, 'common.disabled')}</span>}
                      {s.last_error && <span class="has-text-danger ml-1">{s.last_error}</span>}
                    </span>
                    <button
                      type="button"
                      disabled={busy}
                      class="button is-small is-danger is-light"
                      onClick={async () => {
                        setBusy(true);
                        setMsg(null);
                        try {
                          await pushApi.deleteSub(s.id);
                          await refreshSecurityLists();
                        } catch (e: any) {
                          setMsg(e?.message || String(e));
                        } finally {
                          setBusy(false);
                        }
                      }}
                    >
                      {t(lang, 'common.delete')}
                    </button>
                  </div>
                ))}
              </div>
            )}
          </div>
        )}
      </CollapsibleBox>

      <CollapsibleBox id="feat-tokens" title={t(lang, 'feat.tokens')} defaultOpen={false}>
        <Toggle disabled={busy}
          label={pickLang(lang, '启用此功能', 'Enable module', 'Activar módulo')}
          ariaLabel={t(lang, 'feat.tokens')}
          desc={t(lang, 'feat.tokens_desc')}
          checked={prefs.device_tokens_enabled}
          onChange={(v) => patch({ device_tokens_enabled: v })}
        />
        {prefs.device_tokens_enabled && (
          <div class="mt-3">
            <div class="is-flex is-flex-wrap-wrap" style={{ gap: '0.4rem' }}>
              <input
                type="text"
                class="input is-small"
                style={{ width: '160px' }}
                placeholder={pickLang(lang, '令牌备注', 'Token label', 'Etiqueta del token')}
                value={tokLabel}
                onInput={(e) => setTokLabel((e.target as HTMLInputElement).value)}
              />
              <div class="select is-small">
                <select value={tokScope} onChange={(e) => setTokScope((e.target as HTMLSelectElement).value as any)}>
                  <option value="readonly">readonly</option>
                  <option value="mcp">mcp</option>
                </select>
              </div>
              <input
                type="number"
                class="input is-small is-tabular"
                style={{ width: '90px' }}
                min={0}
                placeholder="Days"
                value={tokDays}
                onInput={(e) => setTokDays((e.target as HTMLInputElement).value)}
              />
              <button
                type="button"
                disabled={busy}
                class="button is-small is-link"
                onClick={async () => {
                  setBusy(true);
                  setMsg(null);
                  try {
                    const res = await deviceTokensApi.createToken({
                      label: tokLabel.trim() || 'Device',
                      scope: tokScope,
                      expires_days: Number(tokDays) > 0 ? Number(tokDays) : null,
                    });
                    setNewPlainToken(res.token);
                    setTokLabel('');
                    await refreshSecurityLists();
                  } catch (e: any) {
                    setMsg(e?.message || String(e));
                  } finally {
                    setBusy(false);
                  }
                }}
              >
                {pickLang(lang, '生成令牌', 'Create Token', 'Crear token')}
              </button>
            </div>
            {newPlainToken && (
              <div class="notification is-warning is-light is-size-7 mt-2 py-2 px-3">
                <strong>{pickLang(lang, '仅显示一次，请立即复制：', 'Shown once — copy now:', 'Se muestra una sola vez; cópialo ahora:')}</strong>
                <div class="is-tabular mt-1" style={{ wordBreak: 'break-all' }}>
                  <code>{newPlainToken}</code>
                </div>
              </div>
            )}
            <div class="mt-2">
              {tokens.map((tk) => (
                <div key={tk.id} class="tm-feature-row">
                  <span class="is-size-7 is-tabular">
                    <strong>{tk.label}</strong> · <code>{tk.token_prefix}…</code> · <span class="tag is-light is-small">{tk.scope}</span>
                    {tk.revoked_at && <span class="tag is-danger is-light ml-1">{pickLang(lang, '已吊销', 'Revoked', 'Revocado')}</span>}
                  </span>
                  {!tk.revoked_at && (
                    <button
                      type="button"
                      disabled={busy}
                      class="button is-small is-danger is-light"
                      onClick={async () => {
                        setBusy(true);
                        setMsg(null);
                        try {
                          await deviceTokensApi.revokeToken(tk.id);
                          await refreshSecurityLists();
                        } catch (e: any) {
                          setMsg(e?.message || String(e));
                        } finally {
                          setBusy(false);
                        }
                      }}
                    >
                      {pickLang(lang, '吊销', 'Revoke', 'Revocar')}
                    </button>
                  )}
                </div>
              ))}
            </div>

            <div class="mt-3 pt-2" style={{ borderTop: '1px solid var(--tm-border)' }}>
              <div class="is-flex is-flex-wrap-wrap" style={{ gap: '0.4rem' }}>
                <input
                  type="text"
                  class="input is-small"
                  style={{ width: '160px' }}
                  placeholder={pickLang(lang, '配对设备备注', 'Pairing label', 'Etiqueta del emparejamiento')}
                  value={pairLabel}
                  onInput={(e) => setPairLabel((e.target as HTMLInputElement).value)}
                />
                <div class="select is-small">
                  <select value={pairScope} onChange={(e) => setPairScope((e.target as HTMLSelectElement).value as any)}>
                    <option value="readonly">readonly</option>
                    <option value="mcp">mcp</option>
                  </select>
                </div>
                <input
                  type="number"
                  class="input is-small is-tabular"
                  style={{ width: '84px' }}
                  min={1}
                  max={1440}
                  value={pairTtl}
                  onInput={(e) => {
                    const n = Number((e.target as HTMLInputElement).value);
                    if (Number.isFinite(n)) setPairTtl(Math.max(1, Math.min(1440, Math.round(n))));
                  }}
                />
                <button
                  type="button"
                  disabled={busy}
                  class="button is-small is-link is-light"
                  onClick={async () => {
                    setBusy(true);
                    setMsg(null);
                    try {
                      const safeTtl = Number.isFinite(pairTtl) ? Math.max(1, Math.min(1440, pairTtl)) : 15;
                      const res = await deviceTokensApi.createPairingCode({
                        label: pairLabel.trim() || 'Paired Device',
                        scope: pairScope,
                        ttl_minutes: safeTtl,
                      });
                      setNewPairCode(res.code);
                      setPairLabel('');
                      await refreshSecurityLists();
                    } catch (e: any) {
                      setMsg(e?.message || String(e));
                    } finally {
                      setBusy(false);
                    }
                  }}
                >
                  {pickLang(lang, '生成配对码', 'Create Pairing Code', 'Crear código de emparejamiento')}
                </button>
              </div>
              {newPairCode && (
                <div class="notification is-success is-light is-size-7 mt-2 py-2 px-3">
                  {pickLang(lang, '一次性配对码：', 'One-time pairing code:', 'Código de emparejamiento de un solo uso:')}{' '}
                  <strong class="is-tabular">{newPairCode}</strong>
                </div>
              )}
              {pairCodes.map((pc) => (
                <div key={pc.id} class="tm-feature-row">
                  <span class="is-size-7 is-tabular">
                    <strong>{pc.label}</strong> ({pc.scope}) · {pc.redeemed_at ? 'used' : `exp ${pc.expires_at.slice(0, 16).replace('T', ' ')}`}
                  </span>
                  <button
                    type="button"
                    disabled={busy}
                    class="button is-small is-light"
                    onClick={async () => {
                      setBusy(true);
                      setMsg(null);
                      try {
                        await deviceTokensApi.deletePairingCode(pc.id);
                        await refreshSecurityLists();
                      } catch (e: any) {
                        setMsg(e?.message || String(e));
                      } finally {
                        setBusy(false);
                      }
                    }}
                  >
                    {t(lang, 'common.delete')}
                  </button>
                </div>
              ))}
            </div>
          </div>
        )}
      </CollapsibleBox>
    </div>
  );
}
