import { useEffect, useRef, useState } from 'preact/hooks';
import type { EChartsCoreOption } from 'echarts/core';
import { createChunkLoader } from '../lib/lazyChunk';
import { Lang, t } from '../lib/i18n';

export interface LazyEChartProps {
  option: EChartsCoreOption;
  height?: number;
  onHoverTimeMs?: (tsMs: number | null) => void;
  onResizeWidth?: (widthPx: number) => void;
  eager?: boolean;
  lang?: Lang;
}

const echartChunk = createChunkLoader<(props: LazyEChartProps) => any>(() =>
  import('./EChart').then((m) => m.EChart)
);

export function preloadEChart() {
  echartChunk.preload();
}

export function LazyEChart({
  option,
  height = 240,
  onHoverTimeMs,
  onResizeWidth,
  eager = false,
  lang = 'en',
}: LazyEChartProps) {
  const boxRef = useRef<HTMLDivElement>(null);
  const [nearView, setNearView] = useState(
    () => Boolean(eager) || Boolean(echartChunk.getCached()) || typeof IntersectionObserver === 'undefined'
  );
  const [Comp, setComp] = useState<((props: LazyEChartProps) => any) | null>(() =>
    echartChunk.getCached()
  );
  const [loadErr, setLoadErr] = useState<string | null>(null);
  const [retryNonce, setRetryNonce] = useState(0);

  useEffect(() => {
    if (nearView) return;
    const el = boxRef.current;
    if (!el || typeof IntersectionObserver === 'undefined') {
      setNearView(true);
      return;
    }
    const io = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting)) {
          setNearView(true);
          io.disconnect();
        }
      },
      { rootMargin: '100% 0px' }
    );
    io.observe(el);
    return () => io.disconnect();
  }, [nearView]);

  useEffect(() => {
    if (!nearView || Comp || loadErr) return;
    let alive = true;
    echartChunk
      .load({ manualRetry: retryNonce > 0 })
      .then((loaded) => {
        if (alive) {
          setLoadErr(null);
          setComp(() => loaded);
        }
      })
      .catch((err) => {
        if (alive) {
          setLoadErr(err?.message || String(err || 'load error'));
        }
      });
    return () => {
      alive = false;
    };
  }, [nearView, Comp, loadErr, retryNonce]);

  if (loadErr) {
    return (
      <div
        ref={boxRef}
        style={{ height: `${height}px` }}
        class="is-size-7 has-text-danger is-flex is-flex-direction-column is-justify-content-center is-align-items-center"
      >
        <span>{t(lang, 'common.chart_load_failed')}</span>
        <button
          type="button"
          class="button is-small is-light mt-2"
          onClick={() => {
            setLoadErr(null);
            setRetryNonce((n) => n + 1);
          }}
        >
          {t(lang, 'common.retry')}
        </button>
      </div>
    );
  }

  if (!nearView || !Comp) {
    return (
      <div
        ref={boxRef}
        style={{ height: `${height}px` }}
        class="is-size-7 has-text-grey has-text-centered py-5"
      >
        …
      </div>
    );
  }
  return <Comp option={option} height={height} onHoverTimeMs={onHoverTimeMs} onResizeWidth={onResizeWidth} />;
}
