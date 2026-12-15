import { useEffect, useMemo, useRef, useState } from 'react'
import type { ECharts } from 'echarts/core'
import type { AdminValidatorTrendResponse } from '../api/generated'
import { useIsDark } from '../lib/useIsDark'
import {
  VALIDATOR_TREND_SERIES,
  validatorTrendChartGeometry,
  type ValidatorTrendSeries,
} from '../validatorTrend'
import { loadECharts } from './echartsCore'
import {
  validatorTrendChartOption,
  validatorTrendChartTelemetry,
} from './validatorTrendChartOption'

export type ValidatorTrendChartProps = {
  page: AdminValidatorTrendResponse
  series: ValidatorTrendSeries
}

export default function ValidatorTrendChart({ page, series }: ValidatorTrendChartProps) {
  const container = useRef<HTMLDivElement>(null)
  const chart = useRef<ECharts | null>(null)
  const [failed, setFailed] = useState(false)
  const dark = useIsDark()

  const summary = useMemo(() => validatorTrendChartGeometry(page, series), [page, series])
  const telemetry = useMemo(() => validatorTrendChartTelemetry(page, series), [page, series])
  const definition = VALIDATOR_TREND_SERIES.find((item) => item.value === series)

  const label =
    definition?.label +
    ' of this Validator over ' +
    page.answeredFromLocalDate +
    ' to ' +
    page.answeredToLocalDate +
    ' in ' +
    page.timezone

  const ariaLabel =
    label +
    ': ' +
    summary.columns.length +
    ' stored day(s) drawn, ' +
    summary.unknownDays +
    ' configured local day(s) without a snapshot and ' +
    summary.unknownValues +
    ' stored day(s) whose row carries no value for this series'

  const option = useMemo(
    () => validatorTrendChartOption({ page, series, dark }),
    [page, series, dark],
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
    <figure className="mt-3" data-slot="validator-trend-chart">
      <div
        ref={container}
        className="h-44 w-full"
        role="img"
        aria-label={ariaLabel}
        data-slot="validator-trend-canvas"
        data-gap-bands={String(telemetry.gapBands)}
        data-line-runs={String(telemetry.lineRuns)}
        data-points={String(telemetry.points)}
        data-gap-crossed={String(telemetry.gapCrossed)}
      />
      {failed && (
        <p role="status" className="text-xs text-muted-foreground">
          Unable to load chart renderer.
        </p>
      )}
      <figcaption className="mt-1 text-xs text-muted-foreground">
        {label}. {summary.columns.length} stored day(s) are drawn
        {summary.unknownDays > 0
          ? '; ' +
            summary.unknownDays +
            ' configured local day(s) of this stretch hold no snapshot and are drawn as silence'
          : ''}
        {summary.unknownValues > 0
          ? '; ' +
            summary.unknownValues +
            ' stored day(s) whose row carries no ' +
            (definition?.label.toLowerCase() ?? 'value') +
            ' are left blank'
          : ''}
        . Shaded bands are silences, and the line breaks across them rather than drawing through.
      </figcaption>
    </figure>
  )
}
