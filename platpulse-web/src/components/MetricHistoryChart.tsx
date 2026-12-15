import { useEffect, useId, useMemo, useRef, useState } from 'react'
import type { ECharts } from 'echarts/core'
import { useIsDark } from '../lib/useIsDark'
import type { MetricChartGeometry } from '../metricHistory'
import { loadECharts } from './echartsCore'
import {
  metricHistoryChartOption,
  metricHistoryChartTelemetry,
} from './metricHistoryChartOption'

export type MetricHistoryChartProps = {
  label: string
  ariaLabel: string
  description: string
  fromMs: number
  toMs: number
  gaps: { from: string; to: string }[]
  geometry: MetricChartGeometry
  axisFormat: (value: number) => string
  valueFormat: (value: number) => string
}

export default function MetricHistoryChart({
  label,
  ariaLabel,
  description,
  fromMs,
  toMs,
  gaps,
  geometry,
  axisFormat,
  valueFormat,
}: MetricHistoryChartProps) {
  const container = useRef<HTMLDivElement>(null)
  const chart = useRef<ECharts | null>(null)
  const [failed, setFailed] = useState(false)
  const dark = useIsDark()
  const descId = 'metric-history-chart-desc-' + useId().replaceAll(':', '')

  const telemetry = useMemo(
    () => metricHistoryChartTelemetry(geometry, gaps, fromMs, toMs),
    [geometry, gaps, fromMs, toMs],
  )

  const option = useMemo(
    () =>
      metricHistoryChartOption({
        label,
        fromMs,
        toMs,
        gaps,
        geometry,
        axisFormat,
        valueFormat,
        dark,
      }),
    [label, fromMs, toMs, gaps, geometry, axisFormat, valueFormat, dark],
  )

  const optionRef = useRef(option)
  optionRef.current = option

  useEffect(() => {
    const element = container.current
    if (!element) return undefined
    let disposed = false
    let instance: ECharts | null = null
    let zr: ReturnType<ECharts['getZr']> | null = null
    let observer: ResizeObserver | null = null

    const dismissOutside = (event: PointerEvent) => {
      if (event.target instanceof Node && !element.contains(event.target)) {
        instance?.dispatchAction?.({ type: 'hideTip' })
      }
    }
    const onBlankClick = (event: { target?: unknown }) => {
      if (!event?.target) {
        instance?.dispatchAction?.({ type: 'hideTip' })
      }
    }
    document.addEventListener('pointerdown', dismissOutside)

    loadECharts()
      .then((core) => {
        if (disposed || !container.current) return
        instance = core.init(container.current, undefined, { renderer: 'svg' })
        chart.current = instance
        instance.setOption(optionRef.current, { notMerge: true })
        zr = instance.getZr?.() ?? null
        zr?.on('click', onBlankClick)
        observer =
          typeof ResizeObserver === 'undefined'
            ? null
            : new ResizeObserver(() => {
                instance?.resize()
              })
        observer?.observe(container.current)
      })
      .catch(() => {
        if (!disposed) setFailed(true)
      })

    return () => {
      disposed = true
      document.removeEventListener('pointerdown', dismissOutside)
      observer?.disconnect()
      zr?.off?.('click', onBlankClick)
      instance?.dispose()
      chart.current = null
    }
  }, [])

  useEffect(() => {
    chart.current?.setOption(option, { notMerge: true })
  }, [option])

  return (
    <div className="mt-3">
      <div
        ref={container}
        className="h-44 w-full"
        role="img"
        aria-label={ariaLabel}
        aria-describedby={descId}
        data-slot="metric-history-chart"
        data-gap-bands={String(telemetry.gapBands)}
        data-line-runs={String(telemetry.lineRuns)}
        data-line-edges={String(telemetry.lineEdges)}
        data-buckets={String(telemetry.buckets)}
        data-holed-buckets={String(telemetry.holedBuckets)}
        data-whiskers={String(telemetry.whiskers)}
        data-points={String(telemetry.points)}
        data-gap-crossed={String(telemetry.gapCrossed)}
      />
      <p id={descId} className="sr-only">
        {description}
      </p>
      {failed && (
        <p role="status" className="text-xs text-muted-foreground">
          Unable to load chart renderer.
        </p>
      )}
    </div>
  )
}
