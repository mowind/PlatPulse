import { useEffect, useRef, useState } from 'react'
import type { ECharts } from 'echarts/core'
import type { EChartsOption } from 'echarts'
import { loadECharts } from './echartsCore'

/**
 * Shared on-demand ECharts SVG mount, resize, outside-click tooltip dismissal,
 * and disposal lifecycle hook for SVG chart wrappers.
 */
export function useEChartsSvgChart(option: EChartsOption) {
  const container = useRef<HTMLDivElement>(null)
  const chart = useRef<ECharts | null>(null)
  const optionRef = useRef(option)
  optionRef.current = option
  const [failed, setFailed] = useState(false)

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

  return { container, failed }
}
