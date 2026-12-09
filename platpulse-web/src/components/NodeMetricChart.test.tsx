import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { EChartsOption } from 'echarts'
import NodeMetricChart from './NodeMetricChart'
import { countAxis, formatPercentSample } from './metricChartAxis'
import { METRIC_SERIES_COLORS, type MetricChartSeriesInput } from './nodeMetricChartOption'

// The component's side of the legend contract, with the engine replaced by a
// recorder: it subscribes once, restates the remembered choice on every full
// replacement and unsubscribes on unmount.
type Handler = (event: unknown) => void
const instances: Array<{
  setOption: ReturnType<typeof vi.fn>
  on: ReturnType<typeof vi.fn>
  off: ReturnType<typeof vi.fn>
  dispose: ReturnType<typeof vi.fn>
  resize: ReturnType<typeof vi.fn>
  dispatchAction: ReturnType<typeof vi.fn>
  getZr: ReturnType<typeof vi.fn>
  handlers: Map<string, Handler>
  zrHandlers: Map<string, Handler>
}> = []

vi.mock('./echartsCore', () => ({
  loadECharts: () => Promise.resolve({
    init: () => {
      const handlers = new Map<string, Handler>()
      const zrHandlers = new Map<string, Handler>()
      const zr = {
        on: vi.fn((name: string, handler: Handler) => { zrHandlers.set(name, handler) }),
        off: vi.fn((name: string) => { zrHandlers.delete(name) }),
      }
      const instance = {
        handlers,
        zrHandlers,
        setOption: vi.fn(),
        on: vi.fn((name: string, handler: Handler) => { handlers.set(name, handler) }),
        off: vi.fn((name: string) => { handlers.delete(name) }),
        dispose: vi.fn(),
        resize: vi.fn(),
        dispatchAction: vi.fn(),
        getZr: vi.fn(() => zr),
      }
      instances.push(instance)
      return instance
    },
  }),
}))

const AXIS = countAxis('Connections')
const FROM = Date.parse('2026-01-01T00:00:00Z')
const series = (offset: number): MetricChartSeriesInput[] => [
  { label: 'Inbound', color: METRIC_SERIES_COLORS.inbound, segments: [[{ sampledAt: FROM + offset, value: 3 }, { sampledAt: FROM + offset + 1000, value: 4 }]] },
  { label: 'Outbound', color: METRIC_SERIES_COLORS.outbound, segments: [[{ sampledAt: FROM + offset, value: 2 }]] },
]

function chart(offset: number) {
  return (
    <NodeMetricChart
      label="Peer connections"
      kind="line"
      from={FROM + offset}
      to={FROM + offset + 60_000}
      series={series(offset)}
      axis={AXIS}
      valueFormat={formatPercentSample}
      seconds={60}
      description="Peer connections"
      showLegend
    />
  )
}

const lastLegend = (index = 0) => {
  const calls = instances[index].setOption.mock.calls
  const [option, options] = calls[calls.length - 1] as [EChartsOption, { notMerge?: boolean }]
  expect(options).toEqual({ notMerge: true })
  return option.legend as { selected?: Record<string, boolean> }
}

beforeEach(() => { instances.length = 0 })
afterEach(cleanup)

describe('NodeMetricChart legend selection', () => {
  it('restates a hidden direction on every refresh and theme switch, and cleans up once', async () => {
    const view = render(chart(0))
    await act(async () => {})
    expect(instances).toHaveLength(1)
    expect(instances[0].on).toHaveBeenCalledTimes(1)
    expect(lastLegend().selected).toBeUndefined()

    act(() => instances[0].handlers.get('legendselectchanged')?.({ name: 'Outbound', selected: { Inbound: true, Outbound: false } }))
    for (const offset of [1000, 2000, 3000]) {
      view.rerender(chart(offset))
      expect(lastLegend().selected).toEqual({ Inbound: true, Outbound: false })
    }
    await act(async () => { document.documentElement.classList.add('dark') })
    expect(lastLegend().selected).toEqual({ Inbound: true, Outbound: false })
    document.documentElement.classList.remove('dark')
    await act(async () => {})

    expect(instances).toHaveLength(1)
    expect(instances[0].on).toHaveBeenCalledTimes(1)
    view.unmount()
    expect(instances[0].off).toHaveBeenCalledWith('legendselectchanged')
    expect(instances[0].dispose).toHaveBeenCalledTimes(1)
  })

  it('starts a newly mounted chart with every direction shown', async () => {
    const first = render(chart(0))
    await act(async () => {})
    act(() => instances[0].handlers.get('legendselectchanged')?.({ selected: { Inbound: false, Outbound: true } }))
    first.unmount()
    render(chart(0))
    await act(async () => {})
    expect(instances).toHaveLength(2)
    expect(lastLegend(1).selected).toBeUndefined()
  })

  it('calls setOption once on mount with sized container and skips identical prop rerenders', async () => {
    const widthSpy = vi.spyOn(HTMLElement.prototype, 'clientWidth', 'get').mockReturnValue(400)
    const heightSpy = vi.spyOn(HTMLElement.prototype, 'clientHeight', 'get').mockReturnValue(192)
    try {
      const stableSeries = series(0)
      const props = {
        label: 'Peer connections',
        kind: 'bar' as const,
        from: FROM,
        to: FROM + 60_000,
        series: stableSeries,
        axis: AXIS,
        valueFormat: formatPercentSample,
        seconds: 60,
        description: 'Peer connections',
        showLegend: true,
      }
      const view = render(<NodeMetricChart {...props} />)
      await act(async () => {})
      expect(instances).toHaveLength(1)
      expect(instances[0].setOption).toHaveBeenCalledTimes(1)

      view.rerender(<NodeMetricChart {...props} />)
      await act(async () => {})
      expect(instances[0].setOption).toHaveBeenCalledTimes(1)
    } finally {
      widthSpy.mockRestore()
      heightSpy.mockRestore()
    }
  })

  it('hides tooltip on outside pointerdown or blank canvas tap and exposes keyboard legend controls outside aria-hidden', async () => {
    const view = render(
      <div>
        <button type="button">Outside</button>
        {chart(0)}
      </div>,
    )
    await act(async () => {})
    expect(instances).toHaveLength(1)

    fireEvent.pointerDown(screen.getByRole('button', { name: 'Outside' }))
    expect(instances[0].dispatchAction).toHaveBeenCalledWith({ type: 'hideTip' })

    instances[0].dispatchAction.mockClear()
    act(() => {
      instances[0].zrHandlers.get('click')?.({})
    })
    expect(instances[0].dispatchAction).toHaveBeenCalledWith({ type: 'hideTip' })

    expect(view.container.querySelector('[data-slot="node-metric-legend"]')).toBeNull()
    const inboundToggle = screen.getByRole('button', { name: 'Toggle Inbound series' })
    expect(inboundToggle.closest('[aria-hidden="true"]')).toBeNull()
    expect(inboundToggle.getAttribute('aria-pressed')).toBe('true')

    fireEvent.click(inboundToggle)
    expect(inboundToggle.getAttribute('aria-pressed')).toBe('false')
    expect(instances[0].dispatchAction).toHaveBeenCalledWith({ type: 'legendToggleSelect', name: 'Inbound' })
  })
})
