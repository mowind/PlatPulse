import type { EChartsOption } from 'echarts'

/** Upstream's scatter sizes: 8px for a single record, 14px once a numeral prints. */
export const MAP_DOT_SINGLE = 8
export const MAP_DOT_MULTIPLE = 14

export type MapCountry = {
  code: string
  /** Server-provided representative point; null when the country has none. */
  point: { lat: number; lon: number } | null
  count: number
  staleCount: number
}

export type MapPalette = {
  areaColor: string
  borderColor: string
  hoverBorderColor: string
  activeAreaColor: string
  offlineAreaColor: string
  activeBorderColor: string
  offlineBorderColor: string
  dotEmerald: string
  dotYellow: string
  text: string
  textSecondary: string
  tooltipBg: string
  tooltipShadow: string
}

/**
 * Upstream's map palette, copied literally from
 * komari-theme-emerald@c2c5e88 src/components/NodeEarthMaps.vue.
 *
 * PlatPulse substitution: upstream tints a country by "has online servers" and
 * "has offline servers". A Peer country has no online/offline dimension — it
 * has observed records and stale records — so the emerald fill means "has Peer
 * records in scope" and the yellow fill means "some of those records are
 * stale". No count is invented and no state is added.
 */
export const LIGHT_PALETTE: MapPalette = {
  areaColor: 'rgba(15, 23, 42, 0.06)',
  borderColor: 'rgba(15, 23, 42, 0.06)',
  hoverBorderColor: 'rgba(5, 150, 105, 0.85)',
  activeAreaColor: 'rgba(16, 185, 129, 0.36)',
  offlineAreaColor: 'rgba(202, 138, 4, 0.22)',
  activeBorderColor: 'rgba(5, 150, 105, 0.92)',
  offlineBorderColor: 'rgba(202, 138, 4, 0.88)',
  dotEmerald: 'rgba(5, 150, 105, 0.9)',
  dotYellow: 'rgba(202, 138, 4, 0.9)',
  text: 'rgba(0, 0, 0, 0.85)',
  textSecondary: 'rgba(0, 0, 0, 0.55)',
  tooltipBg: 'rgba(255, 255, 255, 0.8)',
  tooltipShadow: 'rgba(0, 0, 0, 0.06)',
}

export const DARK_PALETTE: MapPalette = {
  areaColor: 'rgba(255, 255, 255, 0.08)',
  borderColor: 'rgba(255, 255, 255, 0.06)',
  hoverBorderColor: 'rgba(16, 185, 129, 0.9)',
  activeAreaColor: 'rgba(16, 185, 129, 0.52)',
  offlineAreaColor: 'rgba(234, 179, 8, 0.32)',
  activeBorderColor: 'rgba(16, 185, 129, 0.95)',
  offlineBorderColor: 'rgba(234, 179, 8, 0.8)',
  dotEmerald: 'rgba(16, 185, 129, 0.92)',
  dotYellow: 'rgba(234, 179, 8, 0.92)',
  text: 'rgba(255, 255, 255, 0.85)',
  textSecondary: 'rgba(255, 255, 255, 0.55)',
  tooltipBg: 'rgba(40, 40, 40, 0.95)',
  tooltipShadow: 'rgba(0, 0, 0, 0.4)',
}

const ISO2_COUNTRY_CODE = /^[a-z]{2}$/i

function escapeHtml(value: string): string {
  return value
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&#39;')
}

/** Flag paths are lowercased on the wire; the vendored set is flag-icons. */
export const flagSrc = (code: string) => '/assets/flags/' + encodeURIComponent(code.toLowerCase()) + '.svg'

export type MapOptionInput = {
  mapName: string
  /** ISO2 to the ECharts region name, so a datum matches the right polygon. */
  regionNameByCode: Map<string, string>
  countries: MapCountry[]
  /** Localized country name for tooltips; never a fabricated place. */
  labelFor: (code: string) => string
  dark: boolean
  reducedMotion: boolean
}

/**
 * The ECharts option, mirroring upstream's `chartOption` literal: a silent,
 * transparent `geo` used only as the scatter's coordinate system; a `map`
 * series that paints the polygons; a `scatter` with upstream's symbol, 1px
 * white ring and 10px white aggregate numeral; and upstream's tooltip box.
 *
 * Both layers fill the whole track box (`left/top/width/height` are all set),
 * so the world is never cropped at any band. Upstream sets only
 * `left/top/width` and lets each layer derive its own height from the map's
 * natural aspect ratio (ECharts' default `aspectScale`), which gives this
 * geometry a 1.94:1 world. Because the phone and tablet track below xl is a
 * 2:1 box — flatter than 1.94:1 — that derived height overflowed the track and
 * the canvas sliced the poles off the top and bottom. Filling the track instead
 * scales the world by the ~3% those two ratios differ, which is invisible, keeps
 * every coastline whole, and holds at the fixed 22rem desktop band too.
 * `preserveAspect` stays at ECharts' default: a contain fit would letterbox the
 * world away from the track edges.
 * The `map` series keeps its polygons silent (`tooltip.show: false`): only the
 * scatter marker answers, which is what upstream does.
 */
export function mapChartOption({
  mapName,
  regionNameByCode,
  countries,
  labelFor,
  dark,
  reducedMotion,
}: MapOptionInput): EChartsOption {
  const colors = dark ? DARK_PALETTE : LIGHT_PALETTE
  // Both coordinate systems use the same fit, independent of data.
  const layout = { left: 'center' as const, top: 'center' as const, width: '100%' as const, height: '100%' as const }
  const byCode = new Map(countries.map(country => [country.code, country]))

  // One datum per country, matching ECharts' region name. A datum whose
  // polygon is absent from the asset simply does not paint; its Peer count
  // still reaches the user through the accessible country list.
  const mapData = countries.flatMap((country) => {
    const name = regionNameByCode.get(country.code)
    if (!name) return []
    const stale = country.staleCount > 0
    return [{
      name,
      code: country.code,
      value: country.count,
      itemStyle: {
        areaColor: stale ? colors.offlineAreaColor : colors.activeAreaColor,
        borderColor: stale ? colors.offlineBorderColor : colors.activeBorderColor,
        borderWidth: 0.5,
      },
      emphasis: {
        itemStyle: {
          areaColor: stale ? colors.offlineAreaColor : colors.activeAreaColor,
          borderColor: stale ? colors.offlineBorderColor : colors.activeBorderColor,
          borderWidth: 0.5,
        },
      },
    }]
  })

  const scatterData = countries.flatMap((country) => {
    if (!country.point) return []
    const stale = country.staleCount > 0
    return [{
      name: labelFor(country.code),
      code: country.code,
      value: [country.point.lon, country.point.lat, country.count],
      symbolSize: country.count <= 1 ? MAP_DOT_SINGLE : MAP_DOT_MULTIPLE,
      label: { show: country.count > 1 },
      itemStyle: { color: stale ? colors.dotYellow : colors.dotEmerald },
    }]
  })

  return {
    animation: !reducedMotion,
    animationDurationUpdate: 300,
    animationEasingUpdate: 'cubicOut',
    tooltip: {
      trigger: 'item',
      confine: true,
      backgroundColor: colors.tooltipBg,
      borderColor: 'transparent',
      borderWidth: 0,
      borderRadius: 6,
      textStyle: { color: colors.text, fontSize: 12, lineHeight: 20 },
      extraCssText:
        'padding: 3px 6px;backdrop-filter: blur(5px);z-index:9;box-shadow:0 0 0 0.5px ' +
        colors.tooltipShadow + ', 0 0 16px ' + colors.tooltipShadow,
      formatter: (params) => {
        const single = Array.isArray(params) ? params[0] : params
        const data = (single as unknown as { data?: { code?: string } } | undefined)?.data
        const country = data?.code ? byCode.get(data.code) : undefined
        // Map values are scalars, scatter values are tuples. Resolve both via
        // the same observed country; an unmatched region is NOT zero records.
        if (!country) return ''
        const { code, count } = country
        const flag = ISO2_COUNTRY_CODE.test(code)
          ? '<img src="' + flagSrc(code) + '" style="width:16px;height:16px;vertical-align:middle;margin-right:2px" />'
          : ''
        const dot = (color: string, label: string) =>
          '<span style="display:flex;gap:4px;align-items:center"><span style="display:inline-block;width:6px;height:6px;border-radius:50%;background:' +
          color + '"></span> ' + escapeHtml(label) + '</span>'
        const stale = country && country.staleCount > 0
          ? dot(colors.dotYellow, String(country.staleCount) + ' stale')
          : ''
        return (
          '<div style="line-height:1.4"><span style="display:flex;gap:2px;align-items:center;">' +
          flag + escapeHtml(labelFor(code)) +
          '</span><div style="display:flex;gap:8px;align-items:center;color:' + colors.textSecondary + '">' +
          dot(colors.dotEmerald, String(count) + ' records') + stale +
          '</div></div>'
        )
      },
    },
    geo: {
      map: mapName,
      roam: false,
      ...layout,
      silent: true,
      itemStyle: { areaColor: 'transparent', borderColor: 'transparent' },
      emphasis: {
        itemStyle: { areaColor: 'transparent', borderColor: 'transparent' },
        label: { show: false },
      },
      label: { show: false },
    },
    series: [
      {
        type: 'map',
        map: mapName,
        roam: false,
        selectedMode: false,
        ...layout,
        // Upstream keeps the polygons silent: the marker is the only tooltip.
        tooltip: { show: false },
        emphasis: {
          label: { show: false },
          itemStyle: { areaColor: colors.borderColor, borderColor: colors.hoverBorderColor, borderWidth: 0.5 },
        },
        itemStyle: { areaColor: colors.areaColor, borderColor: colors.borderColor, borderWidth: 0.5 },
        data: mapData,
        label: { show: false },
      },
      {
        type: 'scatter',
        coordinateSystem: 'geo',
        data: scatterData,
        symbol: 'circle',
        itemStyle: { color: colors.dotEmerald, borderColor: '#ffffff', borderWidth: 1 },
        label: {
          fontSize: 10,
          color: '#ffffff',
          // The locked reference theme draws this numeral as a plain white 10px
          // glyph (komari-theme-emerald@c2c5e88 NodeEarthMaps.vue, `fontSize: 10`,
          // `color: '#ffffff'`), which on the emerald or amber disc falls just
          // under the 4.5:1 ordinary-text contrast. PlatPulse keeps the glyph,
          // its size and its wording and adds one thin dark halo, so the
          // aggregate stays readable on either fill in both themes (#240)
          // without a new colour, a border or a second label.
          textBorderColor: 'rgba(6, 78, 59, 0.55)',
          textBorderWidth: 2,
          formatter: (params: { value?: unknown }) => {
            const value = params.value
            if (!Array.isArray(value)) return '0'
            const total = value[2]
            return String(typeof total === 'number' ? total : 0)
          },
        },
        emphasis: { scale: 1.3 },
      },
    ],
  }
}
