import { useMemo } from 'react'
import type { AdminValidatorTrendResponse } from '../api/generated'
import { useIsDark } from '../lib/useIsDark'
import {
  VALIDATOR_TREND_SERIES,
  validatorTrendChartGeometry,
  type ValidatorTrendSeries,
} from '../validatorTrend'
import {
  validatorTrendChartOption,
  validatorTrendChartTelemetry,
} from './validatorTrendChartOption'
import { useEChartsSvgChart } from './useEChartsSvgChart'

export type ValidatorTrendChartProps = {
  page: AdminValidatorTrendResponse
  series: ValidatorTrendSeries
}

export default function ValidatorTrendChart({ page, series }: ValidatorTrendChartProps) {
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

  const { container, failed } = useEChartsSvgChart(option)

  return (
    <figure className="mt-3" data-slot="validator-trend-chart">
      <div
        className="relative h-44 w-full"
        role="img"
        aria-label={ariaLabel}
        data-slot="validator-trend-canvas"
        data-gap-bands={String(telemetry.gapBands)}
        data-line-runs={String(telemetry.lineRuns)}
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
