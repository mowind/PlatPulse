import { describe, expect, it } from 'vitest'
import { metricChartGeometry, type MetricHistorySample } from '../metricHistory'
import {
  metricHistoryChartOption,
  metricHistoryChartTelemetry,
} from './metricHistoryChartOption'

const BASE_MS = Date.parse('2026-08-12T10:00:00Z')
const MINUTE = 60_000
const FROM = BASE_MS
const TO = BASE_MS + 10 * MINUTE

function rawSample(minOffset: number, value: number): MetricHistorySample {
  const iso = new Date(BASE_MS + minOffset * MINUTE).toISOString()
  return { observedAt: iso, value }
}

function aggBucket(
  minOffset: number,
  value: number,
  minValue: number,
  maxValue: number,
  maxGapSeconds = 1,
): MetricHistorySample {
  const iso = new Date(BASE_MS + minOffset * MINUTE).toISOString()
  return {
    observedAt: iso,
    value,
    grain: '1m',
    source: 'aggregate',
    minValue,
    maxValue,
    sampleCount: 10,
    firstObservedAt: iso,
    lastObservedAt: new Date(BASE_MS + minOffset * MINUTE + 50_000).toISOString(),
    maxGapSeconds,
  }
}

describe('metricHistoryChartOption', () => {
  it('breaks line runs across reported silences and renders gap markAreas without crossing them', () => {
    const gap = {
      from: new Date(BASE_MS + 2 * MINUTE).toISOString(),
      to: new Date(BASE_MS + 7 * MINUTE).toISOString(),
    }
    const samples = [rawSample(1, 10), rawSample(2, 20), rawSample(7, 40), rawSample(8, 50)]
    const geometry = metricChartGeometry(samples, [gap], FROM, TO)
    const option = metricHistoryChartOption({
      label: 'Process CPU',
      fromMs: FROM,
      toMs: TO,
      gaps: [gap],
      geometry,
      axisFormat: (v) => `${v}%`,
      valueFormat: (v) => `${v}%`,
      dark: false,
    })
    const stats = metricHistoryChartTelemetry(geometry, [gap], FROM, TO)

    expect(stats.gapBands).toBe(1)
    expect(stats.lineRuns).toBe(2)
    expect(stats.lineEdges).toBe(2)
    expect(stats.gapCrossed).toBe(0)

    const series = Array.isArray(option.series) ? option.series : []
    const lineSeries = series.filter((s) => s.type === 'line' && Array.isArray(s.data) && s.data.length > 0)
    expect(lineSeries).toHaveLength(2)

    const gapCarrier = series.find((s) => 'markArea' in s && s.markArea !== undefined)
    expect(gapCarrier).toBeDefined()
    const markData = (gapCarrier as { markArea?: { data?: unknown[] } }).markArea?.data ?? []
    expect(markData).toHaveLength(1)
  })

  it('draws holed aggregate buckets as squares isolated from neighbouring line runs and includes min-max whiskers', () => {
    const samples = [
      aggBucket(1, 10, 8, 12, 1),
      aggBucket(2, 20, 15, 25, 1),
      aggBucket(3, 30, 5, 90, 300),
      aggBucket(4, 40, 38, 42, 1),
    ]
    const geometry = metricChartGeometry(samples, [], FROM, TO)
    const option = metricHistoryChartOption({
      label: 'Host CPU',
      fromMs: FROM,
      toMs: TO,
      gaps: [],
      geometry,
      axisFormat: (v) => `${v}%`,
      valueFormat: (v) => `${v}%`,
      dark: true,
    })
    const stats = metricHistoryChartTelemetry(geometry, [], FROM, TO)

    expect(stats.buckets).toBe(4)
    expect(stats.holedBuckets).toBe(1)
    expect(stats.whiskers).toBe(4)
    expect(stats.lineRuns).toBe(1)
    expect(stats.lineEdges).toBe(1)

    const series = Array.isArray(option.series) ? option.series : []
    const customWhiskers = series.find((s) => s.type === 'custom')
    expect(customWhiskers).toBeDefined()

    const scatter = series.find((s) => s.type === 'scatter') as {
      data?: Array<{ symbol?: string }>
    }
    expect(scatter?.data?.every((point) => point.symbol === 'rect')).toBe(true)
    expect(option.tooltip).toBeDefined()
  })

  it('draws a single-column spike whisker spanning [min, max] with latest point strictly between them', () => {
    const spikeSamples = [
      rawSample(1, 10),
      { observedAt: new Date(BASE_MS + 62_000).toISOString(), value: 90 },
      { observedAt: new Date(BASE_MS + 64_000).toISOString(), value: 20 },
    ]
    const geometry = metricChartGeometry(spikeSamples, [], FROM, TO)
    const option = metricHistoryChartOption({
      label: 'Process CPU',
      fromMs: FROM,
      toMs: TO,
      gaps: [],
      geometry,
      axisFormat: (v) => `${v}%`,
      valueFormat: (v) => `${v}%`,
      dark: false,
    })
    const stats = metricHistoryChartTelemetry(geometry, [], FROM, TO)

    expect(stats.whiskers).toBe(1)
    expect(stats.points).toBe(1)

    const series = Array.isArray(option.series) ? option.series : []
    const customWhiskers = series.find((s) => s.type === 'custom') as {
      data?: Array<[number, number, number]>
    }
    expect(customWhiskers?.data).toHaveLength(1)
    const [, minVal, maxVal] = customWhiskers?.data?.[0] ?? [0, 0, 0]
    expect(minVal).toBe(10)
    expect(maxVal).toBe(90)

    const scatter = series.find((s) => s.type === 'scatter') as {
      data?: Array<{ value: number[] }>
    }
    const latest = scatter?.data?.[0]?.value?.[1] ?? 0
    expect(latest).toBe(20)
    expect(latest).toBeGreaterThan(minVal)
    expect(latest).toBeLessThan(maxVal)
  })
})
