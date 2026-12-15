import { describe, expect, it } from 'vitest'
import type { AdminValidatorTrendPoint, AdminValidatorTrendResponse } from '../api/generated'
import {
  validatorTrendChartOption,
  validatorTrendChartTelemetry,
} from './validatorTrendChartOption'

function makePoint(localDate: string, rank: number | null): AdminValidatorTrendPoint {
  return {
    blockCount: 42,
    clockSuspect: false,
    dayEnd: `${localDate}T16:00:00Z`,
    dayStart: `${localDate}T00:00:00Z`,
    delaySeconds: 1,
    delegatorCount: 10,
    epoch: 5,
    localDate,
    monthKey: localDate.slice(0, 7),
    observationKey: `observation-Asia/Shanghai-${localDate}`,
    providerTimestamp: null,
    rank,
    receivedAt: `${localDate}T15:55:01Z`,
    rewardAmount: '5.000000',
    rewardRate: '0.05',
    sampleAt: `${localDate}T15:55:00Z`,
    sampleTime: 'receipt',
    source: 'platsScan',
    stakeAmount: '100.000000',
  }
}

function makeTrendPage(): AdminValidatorTrendResponse {
  return {
    answeredFromLocalDate: '2026-08-01',
    answeredToLocalDate: '2026-08-05',
    associationHistoryPartial: false,
    associations: [],
    associationsTruncated: false,
    clamped: false,
    continuation: null,
    counterSemantics: 'cumulative',
    coverage: 'partial',
    deletedNodes: 0,
    expectedDays: 5,
    firstObservedLocalDate: '2026-08-01',
    foreignRows: 0,
    foreignTimezones: [],
    gaps: [{ days: 1, fromLocalDate: '2026-08-03', toLocalDate: '2026-08-03' }],
    lastObservedLocalDate: '2026-08-05',
    missingDays: 1,
    months: [],
    networkKey: 'platon-mainnet',
    observedDays: 4,
    points: [
      makePoint('2026-08-01', 3),
      makePoint('2026-08-02', 2),
      makePoint('2026-08-04', 1),
      makePoint('2026-08-05', null),
    ],
    requestedDays: 5,
    requestedFrom: '2026-08-01T00:00:00Z',
    requestedFromLocalDate: '2026-08-01',
    requestedTo: '2026-08-06T00:00:00Z',
    requestedToLocalDate: '2026-08-05',
    timezone: 'Asia/Shanghai',
    truncated: false,
    validatorId: 'v-1',
  }
}

describe('validatorTrendChartOption', () => {
  it('breaks the line on silence days and null metric days while keeping configured local dates on the xAxis', () => {
    const page = makeTrendPage()
    const option = validatorTrendChartOption({ page, series: 'rank', dark: false })
    const stats = validatorTrendChartTelemetry(page, 'rank')

    expect(stats.gapBands).toBe(1)
    expect(stats.points).toBe(3)
    expect(stats.lineRuns).toBe(1)
    expect(stats.gapCrossed).toBe(0)

    const seriesList = Array.isArray(option.series) ? option.series : []
    const lineSeries = seriesList.filter((s) => s.type === 'line' && Array.isArray(s.data) && s.data.length > 0)
    expect(lineSeries).toHaveLength(1)

    const gapCarrier = seriesList.find((s) => 'markArea' in s && s.markArea !== undefined)
    expect(gapCarrier).toBeDefined()
    const markData = (gapCarrier as { markArea?: { data?: unknown[] } }).markArea?.data ?? []
    expect(markData).toHaveLength(1)
  })
})
