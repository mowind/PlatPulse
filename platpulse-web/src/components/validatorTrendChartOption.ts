import type { EChartsOption } from 'echarts'
import type { AdminValidatorTrendResponse } from '../api/generated'
import { formatAmountExact } from '../lib/amount'
import {
  VALIDATOR_TREND_SERIES,
  validatorTrendChartGeometry,
  validatorTrendDayOrdinal,
  type ValidatorTrendSeries,
} from '../validatorTrend'
import { METRIC_CHART_THEME } from './nodeMetricChartOption'

export type ValidatorTrendChartOptionInput = {
  page: AdminValidatorTrendResponse
  series: ValidatorTrendSeries
  dark: boolean
}

export type ValidatorTrendChartTelemetry = {
  gapBands: number
  lineRuns: number
  points: number
  gapCrossed: number
}

function ordinalToLocalDate(ordinal: number): string {
  const d = new Date(ordinal * 86_400_000)
  return d.toISOString().slice(0, 10)
}

function escapeText(value: string): string {
  return value.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;')
}

function formatAxisValue(series: ValidatorTrendSeries, value: number): string {
  if (!Number.isFinite(value)) return ''
  if (series === 'stake') {
    if (Math.abs(value) >= 1_000_000) return (value / 1_000_000).toFixed(1) + 'M'
    if (Math.abs(value) >= 1_000) return (value / 1_000).toFixed(1) + 'k'
  }
  return Number.isInteger(value) ? String(value) : value.toFixed(1)
}

function gapOrdinalIntervals(page: AdminValidatorTrendResponse): Array<[number, number]> {
  const first = validatorTrendDayOrdinal(page.answeredFromLocalDate)
  const last = validatorTrendDayOrdinal(page.answeredToLocalDate)
  const intervals: Array<[number, number]> = []
  for (const gap of page.gaps) {
    const fromOrd = validatorTrendDayOrdinal(gap.fromLocalDate)
    const toOrd = validatorTrendDayOrdinal(gap.toLocalDate)
    if (fromOrd == null || toOrd == null) continue
    const clampedFrom = first != null ? Math.max(first, fromOrd) : fromOrd
    const clampedTo = last != null ? Math.min(last, toOrd) : toOrd
    if (clampedTo >= clampedFrom) {
      intervals.push([clampedFrom, clampedTo])
    }
  }
  return intervals
}

export function validatorTrendChartTelemetry(
  page: AdminValidatorTrendResponse,
  series: ValidatorTrendSeries,
): ValidatorTrendChartTelemetry {
  const geometry = validatorTrendChartGeometry(page, series)
  const intervals = gapOrdinalIntervals(page)
  const lineSegments = geometry.segments.filter((segment) => segment.length > 1)
  let gapCrossed = 0
  for (const segment of lineSegments) {
    for (let i = 0; i + 1 < segment.length; i += 1) {
      const a = validatorTrendDayOrdinal(segment[i].localDate)
      const b = validatorTrendDayOrdinal(segment[i + 1].localDate)
      if (a == null || b == null) continue
      for (const [gf, gt] of intervals) {
        if (gf <= b && gt >= a) {
          gapCrossed += 1
        }
      }
    }
  }
  return {
    gapBands: intervals.length,
    lineRuns: lineSegments.length,
    points: geometry.columns.length,
    gapCrossed,
  }
}

export function validatorTrendChartOption(input: ValidatorTrendChartOptionInput): EChartsOption {
  const { page, series, dark } = input
  const geometry = validatorTrendChartGeometry(page, series)
  const theme = dark ? METRIC_CHART_THEME.dark : METRIC_CHART_THEME.light
  const primaryColor = dark ? '#34d399' : '#059669'
  const gapColor = dark ? 'rgba(148, 163, 184, 0.16)' : 'rgba(100, 116, 139, 0.14)'
  const definition = VALIDATOR_TREND_SERIES.find((item) => item.value === series)
  const seriesLabel = definition?.label ?? series

  const firstOrd = validatorTrendDayOrdinal(page.answeredFromLocalDate) ?? 0
  const lastOrd = validatorTrendDayOrdinal(page.answeredToLocalDate) ?? firstOrd
  const xMin = firstOrd
  const xMax = Math.max(firstOrd + 1, lastOrd)

  const pointByDate = new Map(page.points.map((point) => [point.localDate, point]))
  const intervals = gapOrdinalIntervals(page)

  type SeriesItem = Extract<NonNullable<EChartsOption['series']>, unknown[]>[number]
  const echartsSeries: SeriesItem[] = []

  if (intervals.length > 0) {
    echartsSeries.push({
      name: 'Silences',
      type: 'line',
      data: [],
      silent: true,
      tooltip: { show: false },
      markArea: {
        silent: true,
        itemStyle: { color: gapColor },
        data: intervals.map(([fromOrd, toOrd]) => [
          { xAxis: fromOrd - 0.35 },
          { xAxis: toOrd + 0.35 },
        ]),
      },
    })
  }

  const lineSegments = geometry.segments.filter((segment) => segment.length > 1)
  for (let i = 0; i < lineSegments.length; i += 1) {
    const segment = lineSegments[i]
    echartsSeries.push({
      name: seriesLabel + ' run ' + String(i + 1),
      type: 'line',
      showSymbol: false,
      silent: true,
      tooltip: { show: false },
      lineStyle: {
        color: primaryColor,
        width: 1.75,
        cap: 'round',
        join: 'round',
      },
      data: segment.map((col) => [validatorTrendDayOrdinal(col.localDate) ?? firstOrd, col.value]),
      z: 2,
    })
  }

  echartsSeries.push({
    name: seriesLabel,
    type: 'scatter',
    symbol: 'circle',
    symbolSize: 6,
    itemStyle: {
      color: primaryColor,
      borderColor: theme.markerBorder,
      borderWidth: 1.5,
    },
    data: geometry.columns.map((col) => [validatorTrendDayOrdinal(col.localDate) ?? firstOrd, col.value, col.localDate]),
    z: 3,
  })

  const values = geometry.columns.map((c) => c.value)
  const lowest = values.length > 0 ? Math.min(...values) : 0
  const highest = values.length > 0 ? Math.max(...values) : 0
  const pad = highest === lowest ? Math.max(1, Math.abs(highest) * 0.1) : 0
  const yMin = lowest - pad
  const yMax = highest + pad

  return {
    animation: false,
    grid: {
      top: 14,
      right: 16,
      bottom: 28,
      left: 52,
      containLabel: false,
    },
    xAxis: {
      type: 'value',
      min: xMin - 0.5,
      max: xMax + 0.5,
      minInterval: 1,
      splitNumber: 4,
      axisLabel: {
        color: theme.textSecondary,
        fontSize: 11,
        margin: 8,
        hideOverlap: true,
        formatter: (value: number) => ordinalToLocalDate(Math.round(value)),
      },
      axisTick: { show: false },
      axisLine: { show: true, lineStyle: { color: theme.axisLine, width: 1 } },
      splitLine: { show: false },
    },
    yAxis: {
      type: 'value',
      min: yMin,
      max: yMax,
      splitNumber: 4,
      axisLabel: {
        color: theme.textSecondary,
        fontSize: 11,
        margin: 6,
        formatter: (value: number) => formatAxisValue(series, value),
      },
      axisLine: { show: false },
      axisTick: { show: false },
      splitLine: { lineStyle: { color: theme.splitLine, type: 'solid' } },
    },
    tooltip: {
      trigger: 'item',
      confine: true,
      backgroundColor: theme.tooltipBackground,
      borderColor: 'transparent',
      borderWidth: 0,
      borderRadius: 6,
      padding: [6, 10, 6, 10],
      textStyle: { color: theme.text, fontSize: 12, lineHeight: 18 },
      extraCssText:
        'z-index: 9; border-radius: 6px; box-shadow: 0 0 0 1px ' +
        theme.tooltipShadow +
        ', 0 0 16px ' +
        theme.tooltipShadow +
        ';',
      formatter: (raw: unknown) => {
        if (typeof raw !== 'object' || raw === null) return ''
        const record = raw as { data?: unknown[] }
        const tuple = Array.isArray(record.data) ? record.data : []
        const localDate = typeof tuple[2] === 'string' ? tuple[2] : ordinalToLocalDate(Math.round(Number(tuple[0] ?? 0)))
        const value = Number(tuple[1] ?? 0)
        const point = pointByDate.get(localDate)
        const formatted =
          series === 'stake'
            ? formatAmountExact(point?.stakeAmount)
            : String(value)
        const extra =
          point != null
            ? '<div>Reward (cumulative): ' +
              escapeText(formatAmountExact(point.rewardAmount)) +
              '</div><div>Blocks (cumulative): ' +
              escapeText(point.blockCount == null ? 'Unknown' : String(point.blockCount)) +
              '</div>'
            : ''
        return (
          '<div style="font-weight:600;margin-bottom:4px;color:' +
          theme.textSecondary +
          '">' +
          escapeText(localDate + ' (' + page.timezone + ')') +
          '</div>' +
          '<div><span style="font-weight:600">' +
          escapeText(seriesLabel) +
          ':</span> ' +
          escapeText(formatted) +
          '</div>' +
          extra
        )
      },
    },
    series: echartsSeries,
  }
}
