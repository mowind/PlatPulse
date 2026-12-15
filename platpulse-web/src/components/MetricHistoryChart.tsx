import { useId, useMemo } from 'react'
import { useIsDark } from '../lib/useIsDark'
import type { MetricChartGeometry } from '../metricHistory'
import {
  metricHistoryChartOption,
  metricHistoryChartTelemetry,
} from './metricHistoryChartOption'
import { useEChartsSvgChart } from './useEChartsSvgChart'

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

  const { container, failed } = useEChartsSvgChart(option)

  return (
    <div className="mt-3">
      <div
        className="relative h-44 w-full"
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
      >
        <div ref={container} aria-hidden="true" className="h-full w-full" />
        {failed && (
          <p
            role="status"
            className="absolute inset-0 flex items-center justify-center text-xs text-muted-foreground"
          >
            Unable to load chart renderer.
          </p>
        )}
      </div>
      <p id={descId} className="sr-only">
        {description}
      </p>
    </div>
  )
}
