import { describe, expect, it } from 'vitest'
import {
  DARK_PALETTE,
  LIGHT_PALETTE,
  MAP_DOT_MULTIPLE,
  MAP_DOT_SINGLE,
  flagSrc,
  mapChartOption,
  type MapCountry,
} from './mapChartOption'

type MapDatum = { name: string; value: number; itemStyle: { areaColor: string; borderColor: string; borderWidth: number } }
type ScatterDatum = { code: string; value: number[]; symbolSize: number; label: { show: boolean }; itemStyle: { color: string } }

const names = new Map([['SE', 'Sweden'], ['DE', 'Germany']])
const countries: MapCountry[] = [
  { code: 'SE', point: { lat: 60.1282, lon: 18.6435 }, count: 3, staleCount: 0 },
  { code: 'DE', point: { lat: 51, lon: 10 }, count: 2, staleCount: 1 },
  { code: 'XK', point: null, count: 1, staleCount: 0 },
]

function build(overrides: Partial<Parameters<typeof mapChartOption>[0]> = {}) {
  return mapChartOption({
    mapName: 'platpulse-world',
    regionNameByCode: names,
    countries,
    labelFor: (code) => code,
    dark: false,
    reducedMotion: false,
    ...overrides,
  }) as unknown as {
    animation: boolean
    geo: Record<string, unknown>
    series: Array<Record<string, unknown>>
    tooltip: { formatter: (params: unknown) => string; backgroundColor: string; trigger: string; confine: boolean }
  }
}

describe('mapChartOption', () => {
  it('keeps the geo component silent and transparent, exactly as upstream does', () => {
    const option = build()
    expect(option.geo.map).toBe('platpulse-world')
    expect(option.geo.roam).toBe(false)
    expect(option.geo.silent).toBe(true)
    // Both layers fill the whole track box. Deriving the height from the world's
    // natural 1.94:1 ratio instead overflowed the 2:1 phone/tablet track and cut
    // the poles off, so the layer is told the track's height as well as its
    // width. preserveAspect stays at ECharts' default: a contain fit would
    // letterbox the world away from the track edges.
    for (const layer of [option.geo, option.series[0]]) {
      expect(layer.left).toBe('center')
      expect(layer.top).toBe('center')
      expect(layer.width).toBe('100%')
      expect(layer.height).toBe('100%')
      expect(layer.preserveAspect).toBeUndefined()
    }
    expect(option.geo.itemStyle).toEqual({ areaColor: 'transparent', borderColor: 'transparent' })
    // Upstream sets no zoom, center, projection, scaleLimit or boundingCoords,
    // so every ECharts default applies.
    for (const key of ['zoom', 'center', 'projection', 'scaleLimit', 'boundingCoords']) {
      expect(option.geo[key], key + ' must stay an ECharts default').toBeUndefined()
    }
  })

  it('keeps the map polygons silent so only the marker answers a pointer', () => {
    expect(build().series[0].tooltip).toEqual({ show: false })
  })

  it('fills an observed country emerald, a stale country yellow, and leaves the rest on the base fill', () => {
    const option = build()
    const mapSeries = option.series[0]
    const data = mapSeries.data as MapDatum[]
    expect(mapSeries.type).toBe('map')
    expect(mapSeries.itemStyle).toEqual({ areaColor: LIGHT_PALETTE.areaColor, borderColor: LIGHT_PALETTE.borderColor, borderWidth: 0.5 })
    expect(mapSeries.label).toEqual({ show: false })
    expect(mapSeries.roam).toBe(false)
    expect(data.map((datum) => datum.name)).toEqual(['Sweden', 'Germany'])
    expect(data[0].itemStyle.areaColor).toBe(LIGHT_PALETTE.activeAreaColor)
    expect(data[0].itemStyle.borderColor).toBe(LIGHT_PALETTE.activeBorderColor)
    expect(data[1].itemStyle.areaColor).toBe(LIGHT_PALETTE.offlineAreaColor)
    expect(data[1].itemStyle.borderColor).toBe(LIGHT_PALETTE.offlineBorderColor)
  })

  it('never paints a country the vendored geometry cannot name', () => {
    const option = build()
    const data = option.series[0].data as MapDatum[]
    // Kosovo has data but no polygon name in this fixture.
    expect(data.some((datum) => datum.name === 'XK')).toBe(false)
  })

  it('sizes the dot and prints the aggregate numeral by quantity alone', () => {
    const option = build()
    const scatterSeries = option.series[1]
    const data = scatterSeries.data as ScatterDatum[]
    expect(scatterSeries.type).toBe('scatter')
    expect(scatterSeries.coordinateSystem).toBe('geo')
    expect(scatterSeries.symbol).toBe('circle')
    expect(scatterSeries.itemStyle).toEqual({ color: LIGHT_PALETTE.dotEmerald, borderColor: '#ffffff', borderWidth: 1 })
    // A country without a Server representative point is never plotted.
    expect(data.map((datum) => datum.code)).toEqual(['SE', 'DE'])
    expect(data[0].value).toEqual([18.6435, 60.1282, 3])
    expect(data[0].symbolSize).toBe(MAP_DOT_MULTIPLE)
    expect(data[1].symbolSize).toBe(MAP_DOT_MULTIPLE)
    expect(data[1].label.show).toBe(true)
    const singleRecord = build({ countries: [{ code: 'SE', point: { lat: 1, lon: 2 }, count: 1, staleCount: 0 }] })
    const singleData = singleRecord.series[1].data as ScatterDatum[]
    expect(singleData[0].symbolSize).toBe(MAP_DOT_SINGLE)
    expect(singleData[0].label.show).toBe(false)
    // Stale records take the yellow dot, never the emerald one.
    expect(data[1].itemStyle.color).toBe(LIGHT_PALETTE.dotYellow)
  })

  it('labels the aggregate in white 10px with a legibility halo, as upstream does', () => {
    const option = build()
    const label = option.series[1].label as {
      fontSize: number
      color: string
      textBorderColor: string
      textBorderWidth: number
      formatter: (params: { value?: unknown }) => string
    }
    // The reference theme's own glyph, size and colour are unchanged (#240
    // only makes them readable): white numerals sit on a 14px emerald or amber
    // disc, where white-on-emerald is under the 4.5:1 ordinary-text contrast,
    // so the same glyph carries a thin dark halo in both themes.
    expect(label.fontSize).toBe(10)
    expect(label.color).toBe('#ffffff')
    expect(label.textBorderColor).toMatch(/^rgba\(\d+, \d+, \d+, 0\.\d+\)$/)
    expect(label.textBorderWidth).toBeGreaterThanOrEqual(1)
    expect(label.formatter({ value: [1, 2, 42] })).toBe('42')
    expect(label.formatter({ value: undefined })).toBe('0')
  })

  it('renders the upstream tooltip box with a flag, the record count and the stale count', () => {
    const option = build()
    expect(option.tooltip.trigger).toBe('item')
    expect(option.tooltip.confine).toBe(true)
    expect(option.tooltip.backgroundColor).toBe(LIGHT_PALETTE.tooltipBg)
    const html = option.tooltip.formatter({ data: { code: 'DE', value: [10, 51, 2] } })
    expect(html).toContain(flagSrc('DE'))
    expect(html).toContain('/assets/flags/de.svg')
    expect(html).toContain('2 records')
    expect(html).toContain('1 stale')
    const se = option.tooltip.formatter({ data: { code: 'SE', value: [18, 60, 3] } })
    expect(se).toContain('3 records')
    expect(se).not.toContain('stale')
    // A map polygon value is a scalar and a scatter value is a tuple; both
    // resolve through the same observed country, and neither invents a zero.
    expect(option.tooltip.formatter({ data: { code: 'DE', value: 2 } })).toContain('2 records')
    expect(option.tooltip.formatter({ data: { name: 'Unmatched', value: NaN } })).toBe('')
    expect(option.tooltip.formatter({ data: { code: 'ZZ', value: 0 } })).toBe('')
  })

  it('escapes HTML payloads in country names and rejects non-ISO2 codes in flag URLs', () => {
    const option = build({
      countries: [
        { code: 'DE', count: 1, staleCount: 0, point: { lon: 10, lat: 51 } },
        { code: '" onerror="alert(1)', count: 2, staleCount: 1, point: { lon: 0, lat: 0 } },
      ],
      labelFor: (code) => (code === 'DE' ? '<img src=x onerror=alert(1)>"\'&' : code),
    }) as {
      tooltip: { formatter: (params: unknown) => string }
    }

    const deHtml = option.tooltip.formatter({ data: { code: 'DE', value: [10, 51, 1] } })
    expect(deHtml).toContain('<img src="/assets/flags/de.svg"')
    expect(deHtml).not.toContain('<img src=x')
    expect(deHtml).toContain('&lt;img src=x onerror=alert(1)&gt;&quot;&#39;&amp;')

    const badCodeHtml = option.tooltip.formatter({
      data: { code: '" onerror="alert(1)', value: [0, 0, 2] },
    })
    expect(badCodeHtml).not.toContain('<img')
    expect(badCodeHtml).toContain('&quot; onerror=&quot;alert(1)')
  })

  it('switches palette with the theme and honours reduced motion', () => {
    expect(build({ dark: true }).series[0].itemStyle).toEqual({ areaColor: DARK_PALETTE.areaColor, borderColor: DARK_PALETTE.borderColor, borderWidth: 0.5 })
    expect(build({ dark: true }).tooltip.backgroundColor).toBe(DARK_PALETTE.tooltipBg)
    expect(build().animation).toBe(true)
    expect(build({ reducedMotion: true }).animation).toBe(false)
  })
})
