import type { EChartsOption } from 'echarts'
import {
  metricLineRuns,
  type MetricChartGeometry,
  type MetricColumnPoint,
} from '../metricHistory'
import { METRIC_CHART_THEME } from './nodeMetricChartOption'

export type MetricHistoryChartOptionInput = {
  label: string
  fromMs: number
  toMs: number
  gaps: { from: string; to: string }[]
  geometry: MetricChartGeometry
  axisFormat: (value: number) => string
  valueFormat: (value: number) => string
  dark: boolean
}

export type MetricHistoryChartTelemetry = {
  gapBands: number
  lineRuns: number
  lineEdges: number
  buckets: number
  holedBuckets: number
  whiskers: number
  points: number
  gapCrossed: number
}

type ParsedGap = [startMs: number, endMs: number]

function parseGapIntervals(gaps: { from: string; to: string }[], fromMs: number, toMs: number): ParsedGap[] {
  const result: ParsedGap[] = []
  for (const gap of gaps) {
    const start = Date.parse(gap.from)
    const end = Date.parse(gap.to)
    if (!Number.isFinite(start) || !Number.isFinite(end)) continue
    const clippedStart = Math.max(fromMs, Math.min(start, end))
    const clippedEnd = Math.min(toMs, Math.max(start, end))
    if (clippedEnd > clippedStart) {
      result.push([clippedStart, clippedEnd])
    }
  }
  return result
}

function columnCenterMs(point: MetricColumnPoint): number {
  return Math.round((point.firstInstant + point.lastInstant) / 2)
}

function formatAxisTime(value: number, spanMs: number): string {
  const date = new Date(value)
  const pad = (n: number) => String(n).padStart(2, '0')
  const clock = pad(date.getUTCHours()) + ':' + pad(date.getUTCMinutes())
  if (spanMs <= 24 * 60 * 60 * 1000) return clock
  return pad(date.getUTCMonth() + 1) + '-' + pad(date.getUTCDate()) + ' ' + clock
}

function formatTooltipInstant(value: number): string {
  const d = new Date(value)
  if (!Number.isFinite(d.getTime())) return ''
  return d.toISOString().replace('T', ' ').slice(0, 19) + ' UTC'
}

function escapeText(value: string): string {
  return value.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;')
}

function collectWhiskerPoints(geometry: MetricChartGeometry): MetricColumnPoint[] {
  const whiskers: MetricColumnPoint[] = []
  for (const segment of geometry.segments) {
    for (const point of segment) {
      if (segment.length === 1 || point.min !== point.max) {
        whiskers.push(point)
      }
    }
  }
  return whiskers
}

export function metricHistoryChartTelemetry(
  geometry: MetricChartGeometry,
  gaps: { from: string; to: string }[],
  fromMs: number,
  toMs: number,
): MetricHistoryChartTelemetry {
  const parsedGaps = parseGapIntervals(gaps, fromMs, toMs)
  const runs = geometry.segments.flatMap((segment) => metricLineRuns(segment)).filter((run) => run.length > 1)
  const allPoints = geometry.segments.flat()
  let lineEdges = 0
  let gapCrossed = 0
  for (const run of runs) {
    lineEdges += Math.max(0, run.length - 1)
    for (let i = 0; i + 1 < run.length; i += 1) {
      const a = run[i]
      const b = run[i + 1]
      for (const [gs, ge] of parsedGaps) {
        if (gs < b.firstInstant && ge > a.lastInstant) {
          gapCrossed += 1
        }
      }
    }
  }
  return {
    gapBands: parsedGaps.length,
    lineRuns: runs.length,
    lineEdges,
    buckets: allPoints.filter((p) => p.aggregateCount > 0).length,
    holedBuckets: allPoints.filter((p) => p.aggregateCount > 0 && p.provenHole).length,
    whiskers: collectWhiskerPoints(geometry).length,
    points: allPoints.length,
    gapCrossed,
  }
}

export function metricHistoryChartOption(input: MetricHistoryChartOptionInput): EChartsOption {
  const theme = input.dark ? METRIC_CHART_THEME.dark : METRIC_CHART_THEME.light
  const primaryColor = input.dark ? '#34d399' : '#059669'
  const areaTop = input.dark ? 'rgba(52, 211, 153, 0.22)' : 'rgba(5, 150, 105, 0.20)'
  const areaBottom = input.dark ? 'rgba(52, 211, 153, 0.02)' : 'rgba(5, 150, 105, 0.02)'
  const gapColor = input.dark ? 'rgba(148, 163, 184, 0.16)' : 'rgba(100, 116, 139, 0.14)'
  const spanMs = Math.max(1, input.toMs - input.fromMs)
  const parsedGaps = parseGapIntervals(input.gaps, input.fromMs, input.toMs)

  type SeriesItem = Extract<NonNullable<EChartsOption['series']>, unknown[]>[number]
  const series: SeriesItem[] = []

  if (parsedGaps.length > 0) {
    series.push({
      name: 'Silences',
      type: 'line',
      data: [],
      silent: true,
      tooltip: { show: false },
      markArea: {
        silent: true,
        itemStyle: { color: gapColor },
        data: parsedGaps.map(([start, end]) => [{ xAxis: start }, { xAxis: end }]),
      },
    })
  }

  const runs = input.geometry.segments
    .flatMap((segment) => metricLineRuns(segment))
    .filter((run) => run.length > 1)

  for (let i = 0; i < runs.length; i += 1) {
    const run = runs[i]
    series.push({
      name: input.label + ' stretch ' + String(i + 1),
      type: 'line',
      showSymbol: false,
      smooth: false,
      silent: true,
      tooltip: { show: false },
      lineStyle: {
        color: primaryColor,
        width: 2,
        cap: 'round',
        join: 'round',
      },
      areaStyle: {
        color: {
          type: 'linear',
          x: 0,
          y: 0,
          x2: 0,
          y2: 1,
          colorStops: [
            { offset: 0, color: areaTop },
            { offset: 1, color: areaBottom },
          ],
        },
      },
      data: run.map((point) => [columnCenterMs(point), point.last]),
      z: 2,
    })
  }

  const whiskerPoints = collectWhiskerPoints(input.geometry)
  if (whiskerPoints.length > 0) {
    series.push({
      name: input.label + ' min-max',
      type: 'custom',
      silent: true,
      tooltip: { show: false },
      renderItem: (_params, api) => {
        const ts = api.value(0)
        const minVal = api.value(1)
        const maxVal = api.value(2)
        const low = api.coord([ts, minVal])
        const high = api.coord([ts, maxVal])
        return {
          type: 'line',
          shape: {
            x1: low[0],
            y1: high[1],
            x2: low[0],
            y2: low[1],
          },
          style: {
            stroke: primaryColor,
            lineWidth: 2,
            lineCap: 'round',
          },
        }
      },
      data: whiskerPoints.map((point) => [columnCenterMs(point), point.min, point.max]),
      z: 3,
    })
  }

  const scatterPoints = input.geometry.segments.flat().map((point) => {
    const isBucket = point.aggregateCount > 0
    return {
      value: [columnCenterMs(point), point.last, point.min, point.max, point.weight, point.aggregateCount, point.provenHole ? 1 : 0, point.firstInstant, point.lastInstant],
      symbol: isBucket ? 'rect' : 'circle',
      symbolSize: isBucket ? 7 : 6,
      itemStyle: {
        color: point.provenHole ? (input.dark ? '#f59e0b' : '#d97706') : primaryColor,
        borderColor: theme.markerBorder,
        borderWidth: 1.5,
      },
    }
  })

  series.push({
    name: input.label,
    type: 'scatter',
    data: scatterPoints,
    z: 4,
  })

  const halfMax = input.geometry.max / 2

  return {
    animation: false,
    grid: {
      top: 16,
      right: 16,
      bottom: 28,
      left: 52,
      containLabel: false,
    },
    xAxis: {
      type: 'time',
      min: input.fromMs,
      max: input.toMs,
      splitNumber: 4,
      boundaryGap: [0, 0],
      axisLabel: {
        color: theme.textSecondary,
        fontSize: 11,
        margin: 8,
        hideOverlap: true,
        formatter: (value: number) => formatAxisTime(value, spanMs),
      },
      axisTick: { show: false },
      axisLine: { show: true, lineStyle: { color: theme.axisLine, width: 1 } },
    },
    yAxis: {
      type: 'value',
      min: 0,
      max: input.geometry.max,
      interval: halfMax > 0 ? halfMax : undefined,
      axisLabel: {
        color: theme.textSecondary,
        fontSize: 11,
        margin: 6,
        formatter: input.axisFormat,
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
        const record = raw as { data?: { value?: unknown[] } }
        const tuple = Array.isArray(record.data?.value) ? record.data.value : []
        const centerMs = Number(tuple[0] ?? 0)
        const latest = Number(tuple[1] ?? 0)
        const minVal = Number(tuple[2] ?? latest)
        const maxVal = Number(tuple[3] ?? latest)
        const weight = Number(tuple[4] ?? 1)
        const aggCount = Number(tuple[5] ?? 0)
        const holed = Number(tuple[6] ?? 0) === 1
        const firstInstant = Number(tuple[7] ?? centerMs)
        const lastInstant = Number(tuple[8] ?? centerMs)

        const instantLabel =
          aggCount > 0 && lastInstant > firstInstant
            ? formatTooltipInstant(firstInstant) + ' – ' + formatTooltipInstant(lastInstant)
            : formatTooltipInstant(lastInstant)
        const rangeRow =
          minVal !== maxVal
            ? '<div>Range: ' +
              escapeText(input.valueFormat(minVal)) +
              ' – ' +
              escapeText(input.valueFormat(maxVal)) +
              '</div>'
            : ''
        const kindRow =
          aggCount > 0
            ? '<div>' + String(weight) + ' observation(s) · aggregate bucket' + (holed ? ' (hole inside stretch)' : '') + '</div>'
            : weight > 1
              ? '<div>' + String(weight) + ' stored observations in column</div>'
              : '<div>Stored observation</div>'

        return (
          '<div style="font-weight:600;margin-bottom:4px;color:' +
          theme.textSecondary +
          '">' +
          escapeText(instantLabel) +
          '</div>' +
          '<div><span style="font-weight:600">' +
          escapeText(input.label) +
          ':</span> ' +
          escapeText(input.valueFormat(latest)) +
          '</div>' +
          rangeRow +
          kindRow
        )
      },
    },
    series,
  }
}
