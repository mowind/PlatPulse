import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { onlineManager } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import App from './App'
import { adminQueryClient, resetAdminCache } from './api/admin'
import { applySiteAccessSettings, publicQueryClient, resetPublicCache, resetSiteAccessCache } from './api/public'
import { resetRealtimeCursors } from './api/transport'
import { client } from './api/generated/client.gen'
import type { PublicNode, PublicValidatorInsight } from './api/generated/types.gen'
import { METRIC_SERIES_COLORS } from './components/nodeMetricChartOption'

/**
 * ECharts paints through canvas text measurement and needs a laid-out box, so
 * the shell suite stubs it: what these tests read is the page's own chart
 * contract (container slot, runs, points, headings, legends, and the six-card
 * grid). The real chart geometry and tooltip text are asserted against real
 * ECharts in src/components/nodeMetricChart.test.ts, and the option encoding in
 * src/components/nodeMetricChartOption.test.ts.
 */
const chartMocks = vi.hoisted(() => ({
  init: vi.fn(),
  registerMap: vi.fn(),
  use: vi.fn(),
  setOption: vi.fn(),
  resize: vi.fn(),
  dispose: vi.fn(),
  dispatchAction: vi.fn(),
  on: vi.fn(),
}))

vi.mock('echarts/core', () => ({ init: chartMocks.init, registerMap: chartMocks.registerMap, use: chartMocks.use }))
vi.mock('echarts/charts', () => ({ MapChart: {}, ScatterChart: {}, LineChart: {}, BarChart: {} }))
vi.mock('echarts/components', () => ({ GeoComponent: {}, TooltipComponent: {}, GridComponent: {}, AxisPointerComponent: {}, LegendComponent: {} }))
vi.mock('echarts/renderers', () => ({ CanvasRenderer: {}, SVGRenderer: {} }))

/** A palette entry as the browser reports it back, so a colour assertion names
 *  the same constant the chart paints with instead of copying its digits. */
function paletteRgb(hex: string): string {
  const value = Number.parseInt(hex.replace('#', ''), 16)
  return `rgb(${(value >> 16) & 255}, ${(value >> 8) & 255}, ${value & 255})`
}

const OWNER_SESSION = {
  session: {
    userId: 'u1',
    username: 'admin',
    role: 'owner',
    createdAt: '2026-08-12T00:00:00Z',
    lastSeenAt: '2026-08-12T00:00:00Z',
    expiresAt: '2026-08-19T00:00:00Z',
  },
  csrfToken: 'csrf-token',
}

const VIEWER_SESSION = {
  ...OWNER_SESSION,
  session: { ...OWNER_SESSION.session, userId: 'u2', username: 'viewer1', role: 'viewer' },
}

/** One published Node, enough to read Home, open its detail, and come back. */
const PUBLIC_NODE: PublicNode = {
  nodeId: 'node-1',
  displayName: 'Validator A',
  networkKey: 'mainnet',
  health: 'healthy',
  healthReason: 'rpc reachable',
  currency: 'current',
  rpcState: 'ok',
  syncState: 'synced',
  consensusState: 'current',
  consensus: { state: 'ok', freshness: 'current' },
  peerCountries: { scope: 'unavailable', countries: [] },
  processState: 'running',
  resyncState: 'idle',
  currentHead: 123,
  historicalHighWatermark: 120,
  networkReferenceHead: 123,
  networkReferenceConfidence: 'high',
  hostCpuPercent: 42.5,
  resyncProgress: null,
  peers: { state: 'ok', freshness: 'current', peerCount: 3 },
  validator: null,
}

function jsonResponse(body: unknown, status: number): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      'Content-Type': 'application/json',
      'X-PlatPulse-Public-Realtime-Cursor': '0',
      'X-PlatPulse-Admin-Realtime-Cursor': '0',
    },
  })
}

function errorBody(code: string): Response {
  return jsonResponse({ error: { code, message: code, requestId: 'r1', fields: [] } }, 401)
}

type RouteHandler = (init?: RequestInit) => Response | Promise<Response>

/** Stub global fetch with per-URL handlers; `*`-suffixed keys match prefixes. */
const TEST_ORIGIN = 'http://platpulse.test'

function mockFetch(routes: Record<string, RouteHandler>) {
  const fetchMock = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
    // The generated client calls fetch with a `Request` object.
    const url = (input instanceof Request ? input.url : String(input)).replace(TEST_ORIGIN, '')
    for (const [pattern, handler] of Object.entries(routes)) {
      if (pattern.endsWith('*')) {
        if (url.startsWith(pattern.slice(0, -1))) return Promise.resolve(handler(init))
      } else if (url === pattern) {
        return Promise.resolve(handler(init))
      }
    }
    return Promise.resolve(jsonResponse({ error: { code: 'not_found' } }, 404))
  })
  vi.stubGlobal('fetch', fetchMock)
  return fetchMock
}

async function signIn(username = 'admin', password = 'correct horse battery') {
  fireEvent.change(screen.getByLabelText('Username'), { target: { value: username } })
  fireEvent.change(screen.getByLabelText('Password'), { target: { value: password } })
  fireEvent.click(screen.getByRole('button', { name: 'Sign in' }))
  await waitFor(() =>
    expect(screen.getByRole('region', { name: 'Home' })).toBeTruthy(),
  )
}

/** Navigate the in-memory router to /admin the way a browser back/forward
 * event would, so tests exercise the same route transition as the shell.
 * Wrapped in `act` so React flushes the navigation before assertions run. */
async function goToAdmin() {
  await act(async () => {
    window.history.pushState({}, '', '/admin')
    window.dispatchEvent(new PopStateEvent('popstate'))
    await Promise.resolve()
  })
}

/** Minimal EventSource stand-in so Admin SSE behavior is testable in jsdom. */
class FakeEventSource {
  static latest: FakeEventSource | null = null
  private handlers: Record<string, Array<(event: { data?: string }) => void>> = {}
  onopen: (() => void) | null = null
  onerror: (() => void) | null = null

  constructor(public url: string) {
    FakeEventSource.latest = this
  }

  addEventListener(type: string, handler: (event: { data?: string }) => void) {
    ;(this.handlers[type] ??= []).push(handler)
  }

  removeEventListener(type: string, handler: (event: { data?: string }) => void) {
    this.handlers[type] = (this.handlers[type] ?? []).filter((candidate) => candidate !== handler)
  }

  close() {
    if (FakeEventSource.latest === this) FakeEventSource.latest = null
  }

  emit(type: string, data?: string) {
    for (const handler of this.handlers[type] ?? []) handler({ data })
  }
}

beforeEach(() => {
  act(() => {
    window.history.replaceState({}, '', '/')
    window.dispatchEvent(new PopStateEvent('popstate'))
  })
  Object.defineProperty(window.navigator, 'onLine', { configurable: true, value: true })
  onlineManager.setOnline(true)
  // The generated fetch client builds `new Request(url)`; Node's undici
  // rejects relative URLs, so tests run against an absolute test origin.
  client.setConfig({ baseUrl: TEST_ORIGIN })
})

afterEach(() => {
  cleanup()
  Object.defineProperty(window.navigator, 'onLine', { configurable: true, value: true })
  onlineManager.setOnline(true)
  window.dispatchEvent(new Event('online'))
  vi.unstubAllGlobals()
  // The Admin QueryClient lives at module scope (like the router); drop its
  // values between tests so no cached REST data crosses test boundaries.
  adminQueryClient.clear()
  resetAdminCache(0)
  resetPublicCache(0)
  resetSiteAccessCache()
  resetRealtimeCursors()
  vi.useRealTimers()
})

describe('App shell with private Home', () => {
  it('hands each first SSE stream the cursor captured by its REST surface', async () => {
    vi.stubGlobal('EventSource', FakeEventSource)
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/access': () => jsonResponse({ mode: 'private', authorizationGeneration: 0 }, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
    })

    render(<App />)
    await screen.findByRole('region', { name: 'Home' })
    await waitFor(() => expect(FakeEventSource.latest?.url).toBe('/api/public/v1/events?after=0'))

    await goToAdmin()
    await screen.findByRole('heading', { level: 1, name: 'Overview' })
    await waitFor(() => expect(FakeEventSource.latest?.url).toBe('/api/admin/v1/events?after=0'))

    // Leave the module-level browser router at Home for the following shell
    // tests; unmounting RouterProvider alone does not reset its location.
    await act(async () => {
      window.history.pushState({}, '', '/')
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    await screen.findByRole('region', { name: 'Home' })
  })

  it.each([
    { name: 'omitted', size: undefined, capacity: undefined, freshness: 'unknown', usage: 'Unknown', bytes: 'Unknown' },
    { name: 'null', size: null, capacity: null, freshness: 'unknown', usage: 'Unknown', bytes: 'Unknown' },
    { name: 'non-zero', size: 2048, capacity: 8192, freshness: 'current', usage: '25.0%', bytes: '2.00 KiB / 8.00 KiB' },
    { name: 'zero size', size: 0, capacity: 8192, freshness: 'current', usage: '0.0%', bytes: '0 B / 8.00 KiB' },
    { name: 'zero capacity', size: 0, capacity: 0, freshness: 'current', usage: 'Unknown', bytes: '0 B / 0 B' },
    { name: 'retained last-good', size: 2048, capacity: 8192, freshness: 'stale', usage: '25.0%', bytes: '2.00 KiB / 8.00 KiB' },
    { name: 'size only', size: 2048, capacity: null, freshness: 'current', usage: 'Unknown', bytes: '2.00 KiB / —' },
    { name: 'capacity only', size: null, capacity: 8192, freshness: 'current', usage: 'Unknown', bytes: '— / 8.00 KiB' },
  ])('renders Node directory usage for $name observations without literal undefined', async ({ size, capacity, freshness, usage, bytes }) => {
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1': () => jsonResponse({
        nodeId: 'node-1',
        displayName: 'Validator A',
        networkKey: 'mainnet',
        health: 'unknown',
        healthReason: 'Observation unavailable',
        freshness,
        peers: { state: 'starting', freshness: 'unknown' },
        nodeDataDirectorySizeBytes: size,
        nodeDataDirectoryCapacityBytes: capacity,
      }, 200),
    })

    render(<App />)
    await screen.findByRole('region', { name: 'Home' })
    try {
      await act(async () => {
        window.history.pushState({}, '', '/nodes/node-1')
        window.dispatchEvent(new PopStateEvent('popstate'))
      })
      const process = await screen.findByRole('region', { name: 'PlatON process' })
      const unknownReason = screen.getByText('Observation unavailable')
      expect(unknownReason.className).toContain('text-warning-text')
      expect(unknownReason.className).not.toContain('text-destructive')
      expect(process.textContent).not.toMatch(/undefined|NaN/)
      expect(within(process).queryByText('Started', { exact: true })).toBeNull()
      if (bytes === 'Unknown') {
        expect(within(process).queryByText('Data directory', { exact: true })).toBeNull()
      } else {
        expect(within(process).getByText(bytes, { exact: true })).toBeTruthy()
      }
      if (usage === 'Unknown') {
        expect(within(process).queryByText('Data usage', { exact: true })).toBeNull()
        expect(within(process).queryByRole('progressbar')).toBeNull()
      } else {
        expect(within(process).getByText(usage, { exact: true })).toBeTruthy()
        expect(within(process).queryByRole('progressbar')).toBeNull()
      }
    } finally {
      await act(async () => {
        window.history.pushState({}, '', '/')
        window.dispatchEvent(new PopStateEvent('popstate'))
      })
      await screen.findByRole('region', { name: 'Home' })
    }
  })

  const notValidatorInsight = {
    validatorId: 'validator-2',
    validatorNodeId: '0x' + 'b'.repeat(128),
    nodeId: 'node-2',
    state: 'empty',
    freshness: 'current',
    source: 'platscan',
    activity: 'observing',
    activityState: 'current',
    currentValidatorStatus: 'not_validator',
    currentValidatorStatusState: 'current',
  }
  it.each([
    { label: 'no Node Validator Link', validator: undefined, observer: false },
    { label: 'an authoritative not_validator verdict', validator: notValidatorInsight, observer: true },
    { label: 'an unknown staking verdict', validator: { ...notValidatorInsight, state: 'fresh', currentValidatorStatus: 'unknown', currentValidatorStatusState: 'unknown' }, observer: false },
    { label: 'a stale negative verdict', validator: { ...notValidatorInsight, state: 'stale', freshness: 'stale', currentValidatorStatusState: 'stale' }, observer: false },
  ])('renders the shared Node Detail with $label and no Validator performance', async ({ validator: validatorInsight, observer }) => {
    window.history.replaceState({}, '', '/')
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-2': () => jsonResponse({
        nodeId: 'node-2',
        displayName: 'Sync One',
        networkKey: 'mainnet',
        health: 'healthy',
        healthReason: 'Observations current',
        currency: 'current', currencyAsOf: '2026-08-20T00:00:05Z',
        rpcState: 'ok',
        syncState: 'ok',
        consensusState: 'ok',
        processState: 'ok',
        resyncState: 'normal',
        networkReferenceConfidence: 'high',
        currentHead: 159_971_062,
        latestBlockTransactionCount: 1,
        networkReferenceHead: 159_971_063,
        processCpuPercent: 0.4,
        processMemoryPercent: 2.1,
        processStartedAt: '2026-08-19T22:20:00Z',
        processUptimeMs: 6_120_000,
        lastReportAt: '2026-08-20T00:00:05Z',
        nodeDataDirectorySizeBytes: 1_099_511_627_776,
        nodeDataDirectoryCapacityBytes: 2_000_000_000_000,
        hostCpuPercent: 3,
        hostMemoryPercent: 9.7,
        hostStoragePercent: 24.7,
        hostNetworkRxBytesPerSec: 121 * 1024,
        hostNetworkTxBytesPerSec: 271 * 1024,
        consensus: {
          state: 'ok',
          freshness: 'current',
          highestQcBlock: 159_971_064,
          highestLockBlock: 159_971_063,
          highestCommitBlock: 159_971_062,
        },
        peers: {
          state: 'ok',
          freshness: 'current',
          peerCount: 30,
          inboundCount: 10,
          outboundCount: 20,
          receivedAt: '2026-08-20T00:00:00Z',
        },
        geo: {
          state: 'disabled',
          scope: 'unavailable',
          countries: null,
          knownCountryCount: null,
          unknownCountryCount: null,
          availablePeerCount: null,
        },
        ...(validatorInsight ? { validator: validatorInsight } : {}),
      }, 200),
      '/api/public/v1/nodes/node-2/history?limit=2': () => jsonResponse([{
        nodeId: 'node-2',
        height: 159_971_062,
        blockTimeMs: 1_755_638_400_000,
        transactionCount: 1,
        observedAt: '2026-08-20T00:00:00Z',
      }, {
        nodeId: 'node-2',
        height: 159_971_061,
        blockTimeMs: 1_755_638_399_000,
        transactionCount: 1,
        observedAt: '2026-08-19T23:59:59Z',
      }], 200),
      '/api/public/v1/nodes/node-2/metrics': () => jsonResponse({
        from: '2026-08-19T23:59:00Z',
        to: '2026-08-20T00:00:00Z',
        windowSeconds: 60,
        processCpuPercent: [{ sampledAt: '2026-08-19T23:59:00Z', value: 0.3 }, { sampledAt: '2026-08-20T00:00:00Z', value: 0.4 }],
        processMemoryPercent: [{ sampledAt: '2026-08-19T23:59:00Z', value: 2 }, { sampledAt: '2026-08-20T00:00:00Z', value: 2.1 }],
        dataDirectoryPercent: [{ sampledAt: '2026-08-20T00:00:00Z', value: 55 }],
        networkRxBytesPerSec: [{ sampledAt: '2026-08-20T00:00:00Z', value: 121 * 1024 }],
        networkTxBytesPerSec: [{ sampledAt: '2026-08-20T00:00:00Z', value: 271 * 1024 }],
        peerInboundCount: [{ sampledAt: '2026-08-20T00:00:00Z', value: 10 }],
        peerOutboundCount: [{ sampledAt: '2026-08-20T00:00:00Z', value: 20 }],
        blockIntervalMs: [{ sampledAt: '2026-08-20T00:00:00Z', value: 1000 }],
        transactionCount: [{ sampledAt: '2026-08-20T00:00:00Z', value: 1 }],
      }, 200),
    })

    render(<App />)
    await screen.findByRole('region', { name: 'Home' })
    await act(async () => {
      window.history.pushState({}, '', '/nodes/node-2')
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })

    expect(await screen.findByRole('heading', { level: 1, name: 'Sync One' })).toBeTruthy()
    // Neither absent evidence nor a stale negative verdict proves Observer.
    const header = screen.getByRole('heading', { level: 1, name: 'Sync One' }).closest('header')!
    expect(within(header).queryByText('Observer') != null).toBe(observer)
    expect(within(header).queryByText('Validator', { exact: true })).toBeNull()
    expect(within(header).getByText('node-2', { exact: true })).toBeTruthy()
    expect(within(header).getByRole('button', { name: 'Copy full Node ID' })).toBeTruthy()
    expect(screen.queryByRole('region', { name: 'Validator performance' })).toBeNull()
    expect(screen.queryByRole('region', { name: 'Linked Validator' })).toBeNull()
    expect(screen.queryByText('Linked Validator')).toBeNull()
    expect(screen.queryByText('Not a Validator')).toBeNull()
    expect(screen.queryByText('Validator diagnostics')).toBeNull()
    expect(within(header).queryByText('Validator')).toBeNull()

    const summary = screen.getByRole('group', { name: 'Node key summary' })
    for (const label of ['Head', 'Sync collection', 'Peers', 'Uptime', 'Block interval', 'Transactions / block']) {
      expect(within(summary).getByText(label)).toBeTruthy()
    }
    expect(summary.querySelectorAll('[data-slot="node-summary-tile"]')).toHaveLength(6)
    expect(within(summary).getAllByText('1 block behind').length).toBeGreaterThan(0)
    expect(within(summary).getByText('10 inbound · 20 outbound')).toBeTruthy()

    const chainState = screen.getByRole('region', { name: 'Node chain state' })
    for (const label of ['QC Head', 'Locked Head', 'Committed Head', 'Observed Head', 'Network Head', 'Head lag']) {
      expect(within(chainState).getByText(label)).toBeTruthy()
    }
    expect(within(chainState).getByText('1 block behind')).toBeTruthy()
    expect(chainState.textContent).not.toContain('Unknown')

    const process = screen.getByRole('region', { name: 'PlatON process' })
    expect(within(process).getByText('Collection')).toBeTruthy()
    expect(within(process).getByText('Successful')).toBeTruthy()
    expect(within(process).queryByText('Current')).toBeNull()
    expect(within(process).queryByText('Running')).toBeNull()
    expect(process.textContent).toContain('UTC')
    expect(process.textContent).not.toContain('ago')
    // The data directory keeps its own name; its definition is on demand.
    expect(within(process).getByText('Data directory')).toBeTruthy()
    expect(within(process).queryByText('Storage')).toBeNull()
    expect(within(process).getByText('Data usage')).toBeTruthy()
    expect(process.textContent).not.toContain('not whole-Host disk usage')
    expect(process.textContent).not.toContain('not a live process status')
    expect(within(process).queryByText('CPU')).toBeNull()

    const host = screen.getByRole('region', { name: 'Shared Host resources' })
    expect(within(host).getByText('CPU')).toBeTruthy()
    expect(within(host).getByText('Network')).toBeTruthy()
    expect(within(host).getByText('↑ 271 KiB/s')).toBeTruthy()
    expect(within(host).getByText('↓ 121 KiB/s')).toBeTruthy()

    // Leave the module-level browser router at Home for the following tests.
    await act(async () => {
      window.history.pushState({}, '', '/')
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    await screen.findByRole('region', { name: 'Home' })
  })

  it('changes only the Validator region while navigating roles and preserves full Node ID copy', async () => {
    const validator: PublicValidatorInsight = {
      validatorId: 'validator-role', validatorNodeId: '0x' + 'c'.repeat(128),
      nodeId: 'role-validator', state: 'fresh', freshness: 'current', source: 'platscan',
      activity: 'active', activityState: 'current', currentValidatorStatus: 'validator',
      currentValidatorStatusState: 'current', blockCount: 0, rewardAmount: '0',
      blockRateState: 'unknown', counterState: 'normal', rankState: 'unknown', rankFreshness: 'unknown',
    }
    const cases = [
      { id: 'role-validator', validator, role: 'Validator', performance: true, process: 'ok', collection: 'Successful' },
      { id: 'role-observer', validator: { ...validator, currentValidatorStatus: 'not_validator', activity: 'observing' }, role: 'Observer', performance: false, process: 'error', collection: 'Error' },
      { id: 'role-unknown', validator: { ...validator, currentValidatorStatus: 'unknown', currentValidatorStatusState: 'unknown' }, role: null, performance: false, process: 'disabled', collection: 'Disabled' },
      { id: 'role-stale-positive', validator: { ...validator, state: 'stale', freshness: 'stale', currentValidatorStatusState: 'stale', activityState: 'stale' }, role: 'Validator', performance: true, process: 'unsupported', collection: 'Unsupported' },
      { id: 'role-stale-negative', validator: { ...validator, currentValidatorStatus: 'not_validator', currentValidatorStatusState: 'stale', activity: 'observing' }, role: null, performance: false, process: 'starting', collection: 'Starting' },
      { id: 'role-no-link', validator: null, role: null, performance: false, process: 'unknown', collection: 'Unknown' },
    ]
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
      ...Object.fromEntries(cases.map(entry => ['/api/public/v1/nodes/' + entry.id, () => jsonResponse({
        nodeId: entry.id, displayName: 'Shared node', networkKey: 'mainnet',
        health: 'healthy', healthReason: '', currency: 'current', currencyAsOf: '2026-08-20T00:00:00Z',
        rpcState: 'ok', syncState: 'ok', consensusState: 'ok', processState: entry.process,
        currentHead: 100, networkReferenceHead: 100, networkReferenceConfidence: 'high',
        consensus: { state: 'ok', freshness: 'current', highestQcBlock: 102, highestLockBlock: 101, highestCommitBlock: 100 },
        peers: { state: 'ok', freshness: 'current', peerCount: 0, inboundCount: 0, outboundCount: 0 },
        geo: { state: 'disabled', scope: 'unavailable', countries: null },
        validator: entry.validator, validatorIdentityReason: entry.role == null ? 'Staking validity has not been confirmed.' : null,
      }, 200)])),
    })
    const writeText = vi.fn().mockResolvedValue(undefined)
    const originalClipboard = Object.getOwnPropertyDescriptor(navigator, 'clipboard')
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } })
    render(<App />)
    await screen.findByRole('region', { name: 'Home' })
    let sharedShape: string | undefined
    try {
      for (const entry of cases) {
        await act(async () => {
          window.history.pushState({}, '', '/nodes/' + entry.id)
          window.dispatchEvent(new PopStateEvent('popstate'))
        })
        const heading = await screen.findByRole('heading', { name: 'Shared node', level: 1 })
        const header = heading.closest('header')!
        await waitFor(() => expect(within(header).getByText(entry.id, { exact: true })).toBeTruthy())
        expect(within(header).queryByText(/^Validator(?: \(.*\))?$/) != null).toBe(entry.role === 'Validator')
        expect(within(header).queryByText('Observer', { exact: true }) != null).toBe(entry.role === 'Observer')
        fireEvent.click(within(header).getByRole('button', { name: 'Copy full Node ID' }))
        await waitFor(() => expect(writeText).toHaveBeenLastCalledWith(entry.id))
        const performance = screen.queryByRole('region', { name: 'Validator performance' })
        expect(performance != null).toBe(entry.performance)
        expect(screen.queryByText('Validator diagnostics') != null).toBe(entry.performance)
        if (entry.id === 'role-stale-positive') {
          expect(performance?.textContent).toMatch(/stale|last confirmed|last successful/i)
        }
        const process = screen.getByRole('region', { name: 'PlatON process' })
        expect(within(process).getByText('Collection')).toBeTruthy()
        expect(within(process).getByText(entry.collection, { exact: true })).toBeTruthy()
        expect(within(process).queryByText('Started')).toBeNull()
        expect(within(process).queryByText('Running')).toBeNull()
        expect(within(process).queryByText('Current')).toBeNull()
        const summary = screen.getByRole('group', { name: 'Node key summary' })
        const shape = JSON.stringify({
          headerClass: header.className,
          tiles: Array.from(summary.querySelectorAll('[data-slot="node-summary-tile"]')).map(tile => ({ label: tile.querySelector('span')?.textContent, className: tile.className })),
          mapClass: document.querySelector('[data-slot="node-map"]')?.className,
          panels: Array.from(document.querySelectorAll('[data-slot="node-info-group"]')).map(panel => ({ title: panel.querySelector('h2')?.textContent, className: panel.className })),
          charts: Array.from(document.querySelectorAll('[data-slot="node-metric-card"] h3')).map(title => title.textContent),
        })
        if (sharedShape == null) sharedShape = shape
        else expect(shape).toBe(sharedShape)
        expect(summary.querySelectorAll('[data-slot="node-summary-tile"]')).toHaveLength(6)
        expect(document.querySelectorAll('[data-slot="node-metric-card"]')).toHaveLength(6)
      }
    } finally {
      if (originalClipboard) Object.defineProperty(navigator, 'clipboard', originalClipboard)
      else Reflect.deleteProperty(navigator, 'clipboard')
      await act(async () => {
        window.history.pushState({}, '', '/')
        window.dispatchEvent(new PopStateEvent('popstate'))
      })
      await screen.findByRole('region', { name: 'Home' })
    }
  })

  it('renders the production public Node Detail continuous reading contract', async () => {
    window.history.replaceState({}, '', '/')
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1': () => jsonResponse({
        nodeId: 'node-1',
        displayName: 'Validator A',
        networkKey: 'mainnet',
        health: 'unhealthy',
        healthReason: 'RPC observation failed',
        currency: 'stale',
        rpcState: 'error',
        syncState: 'unknown',
        consensusState: 'ok',
        processState: 'ok',
        resyncState: 'normal',
        networkReferenceConfidence: 'unknown',
        currentHead: 123,
        latestBlockTransactionCount: 4,
        historicalHighWatermark: 128,
        networkReferenceHead: null,
        processCpuPercent: 12.5,
        processMemoryPercent: 6.25,
        processStartedAt: '2026-08-19T22:58:00Z',
        processUptimeMs: 3_720_000,
        lastReportAt: '2026-08-20T00:00:05Z',
        nodeDataDirectorySizeBytes: 2_147_483_648,
        nodeDataDirectoryCapacityBytes: 8_589_934_592,
        hostCpuPercent: 16.4,
        hostMemoryPercent: 34.9,
        hostStoragePercent: 29.3,
        hostNetworkRxBytesPerSec: 4096,
        hostNetworkTxBytesPerSec: 2048,
        consensus: {
          state: 'ok',
          freshness: 'current',
          highestQcBlock: 122,
          highestLockBlock: 121,
          highestCommitBlock: 120,
          validator: true,
        },
        validator: {
          validatorId: 'validator-1',
          validatorNodeId: '0x' + 'a'.repeat(128),
          nodeId: 'node-1',
          state: 'fresh',
          freshness: 'fresh',
          source: 'platscan',
          activity: 'producing',
          activityState: 'current',
          currentValidatorStatus: 'validator',
          currentValidatorStatusState: 'current',
          blockRateState: 'unknown',
          counterState: 'normal',
          rankState: 'unknown',
          rankFreshness: 'unknown',
        } satisfies PublicValidatorInsight,
        peers: {
          state: 'error',
          freshness: 'stale',
          peerCount: 12,
          inboundCount: 8,
          outboundCount: 4,
          receivedAt: '2026-08-20T00:00:00Z',
          staleSince: '2026-08-20T00:05:00Z',
        },
        // Geo is Disabled in this fixture: the Node Peer Country View keeps
        // its track and states Home's honest Disabled notice. The Enabled,
        // stale, never-observed and unusable-basemap states are covered by
        // the map's own contract tests.
        geo: {
          state: 'disabled',
          scope: 'unavailable',
          countries: null,
          knownCountryCount: null,
          unknownCountryCount: null,
          availablePeerCount: null,
        },
      }, 200),
      '/api/public/v1/nodes/node-1/history?limit=2': () => jsonResponse([{
        nodeId: 'node-1',
        height: 123,
        blockTimeMs: 1_755_638_400_000,
        transactionCount: 4,
        observedAt: '2026-08-20T00:00:00Z',
      }, {
        nodeId: 'node-1',
        height: 122,
        blockTimeMs: 1_755_638_398_000,
        transactionCount: 3,
        observedAt: '2026-08-19T23:59:58Z',
      }, {
        nodeId: 'node-1',
        height: null,
        gapFromHeight: 120,
        gapToHeight: 121,
        gapKind: 'unrecoverable_backfill',
        gapReason: 'history interval unavailable',
        observedAt: '2026-08-20T00:01:00Z',
      }], 200),
      '/api/public/v1/nodes/node-1/metrics': () => jsonResponse({
        from: '2026-08-19T23:59:00Z',
        to: '2026-08-20T00:00:00Z',
        windowSeconds: 60,
        processCpuPercent: [{ sampledAt: '2026-08-19T23:59:00Z', value: 10 }, { sampledAt: '2026-08-20T00:00:00Z', value: 12.5 }],
        processMemoryPercent: [{ sampledAt: '2026-08-19T23:59:00Z', value: 20 }, { sampledAt: '2026-08-20T00:00:00Z', value: 25 }],
        dataDirectoryPercent: [{ sampledAt: '2026-08-19T23:59:00Z', value: 45 }, { sampledAt: '2026-08-20T00:00:00Z', value: 50 }],
        networkRxBytesPerSec: [{ sampledAt: '2026-08-19T23:59:00Z', value: 2048 }, { sampledAt: '2026-08-20T00:00:00Z', value: 4096 }],
        networkTxBytesPerSec: [{ sampledAt: '2026-08-19T23:59:00Z', value: 1024 }, { sampledAt: '2026-08-20T00:00:00Z', value: 2048 }],
        peerInboundCount: [{ sampledAt: '2026-08-19T23:59:00Z', value: 7 }, { sampledAt: '2026-08-20T00:00:00Z', value: 8 }],
        peerOutboundCount: [{ sampledAt: '2026-08-19T23:59:00Z', value: 3 }, { sampledAt: '2026-08-20T00:00:00Z', value: 4 }],
        blockIntervalMs: [{ sampledAt: '2026-08-19T23:59:00Z', value: 1800 }, { sampledAt: '2026-08-20T00:00:00Z', value: 2000 }],
        transactionCount: [{ sampledAt: '2026-08-19T23:59:00Z', value: 3 }, { sampledAt: '2026-08-20T00:00:00Z', value: 4 }],
      }, 200),
    })

    render(<App />)
    await screen.findByRole('region', { name: 'Home' })
    expect(screen.queryByRole('navigation', { name: 'Prototype variants' })).toBeNull()

    for (const variant of ['signal-stack', 'mission-control', 'evidence-ledger']) {
      await act(async () => {
        window.history.pushState({}, '', `/?variant=${variant}`)
        window.dispatchEvent(new PopStateEvent('popstate'))
        await Promise.resolve()
      })
      expect(screen.getByRole('region', { name: 'Home' })).toBeTruthy()
      expect(screen.queryByRole('navigation', { name: 'Prototype variants' })).toBeNull()
    }

    await act(async () => {
      window.history.pushState({}, '', '/nodes/node-1?variant=signal-stack')
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })

    expect(await screen.findByRole('heading', { level: 1, name: 'Validator A' })).toBeTruthy()
    expect(screen.getByRole('img', { name: 'Unhealthy' })).toBeTruthy()
    // Provider Activity remains independent of the unhealthy Node: the title
    // must not rename Producing to an inferred offline/observer role.
    expect(screen.queryByText('Node status')).toBeNull()
    const identity = screen.getByRole('heading', { level: 1, name: 'Validator A' }).closest('header')!
    expect(within(identity).getByText('Producing')).toBeTruthy()
    expect(within(identity).getByLabelText(/PlatScan status: Producing/)).toBeTruthy()
    expect(screen.getByText('Uptime')).toBeTruthy()
    expect(screen.getByText('1h 2m')).toBeTruthy()
    const chain = screen.getByRole('region', { name: 'Node chain state' })
    for (const label of ['QC Head', 'Locked Head', 'Committed Head', 'Observed Head']) {
      expect(within(chain).getByText(label)).toBeTruthy()
    }
    expect(within(chain).queryByText('Validator')).toBeNull()
    expect(within(chain).queryByText('Resync')).toBeNull()
    expect(screen.queryByText('True')).toBeNull()
    expect(screen.queryByText('False')).toBeNull()
    const healthReason = screen.getByText('RPC observation failed')
    expect(healthReason).toBeTruthy()
    expect(healthReason.className).toContain('text-destructive')
    expect(healthReason.className).not.toContain('text-warning-text')
    expect(within(identity).queryByText('Last report')).toBeNull()
    expect(within(identity).getByRole('button', { name: 'Copy full Node ID' })).toBeTruthy()
    expect(within(identity).getByText('node-1', { exact: true })).toBeTruthy()
    const performance = screen.getByRole('region', { name: 'Validator performance' })
    expect(within(performance.querySelector('header')!).queryByText('Producing')).toBeNull()
    expect(within(performance.querySelector('header')!).queryByText('Current', { exact: true })).toBeNull()
    // The diagnostics are their own region after the chart deck now, so
    // expanding them cannot displace the six monitoring charts.
    const diagnostics = screen.getByText('Validator diagnostics').closest('details')!
    expect(diagnostics.closest('[data-slot="linked-validator"]')).toBeNull()
    expect(performance.contains(diagnostics)).toBe(false)
    const summary = screen.getByLabelText('Node key summary')
    for (const label of ['Head', 'Sync collection', 'Peers', 'Uptime', 'Block interval', 'Transactions / block']) {
      expect(within(summary).getByText(label)).toBeTruthy()
    }
    const peerTile = within(summary).getByText('Peers', { exact: true }).closest('[data-slot="node-summary-tile"]')!
    expect(peerTile.textContent).toContain('Collection failed')
    expect(peerTile.textContent).toContain('Stale')
    expect(peerTile.textContent).toContain('8 inbound · 4 outbound')
    const processGroup = screen.getByRole('region', { name: 'PlatON process' })
    expect(within(processGroup).getByText('Collection')).toBeTruthy()
    expect(within(processGroup).getByText('Successful')).toBeTruthy()
    expect(within(processGroup).getByText('Started')).toBeTruthy()
    expect(processGroup.textContent).toContain('UTC')
    expect(processGroup.textContent).not.toContain('ago')
    for (const label of ['CPU', 'Memory', 'Current', 'Running']) {
      expect(within(processGroup).queryByText(label, { exact: true })).toBeNull()
    }
    // Process is static; CPU/memory tracks are not repeated above the charts.
    expect(processGroup.querySelectorAll('[data-slot="progress-thin"]')).toHaveLength(0)
    const nodeDataGroup = screen.getByLabelText('Node data directory')
    expect(processGroup.contains(nodeDataGroup)).toBe(true)
    expect(nodeDataGroup.textContent).toContain('Data usage')
    expect(nodeDataGroup.textContent).toContain('25.0%')
    expect(nodeDataGroup.textContent).toContain('2.00 GiB / 8.00 GiB')
    const hostGroup = screen.getByLabelText('Shared Host resources')
    expect(within(hostGroup).getByText('Network')).toBeTruthy()
    expect(hostGroup.textContent).toContain('↑ 2.00 KiB/s')
    expect(hostGroup.textContent).toContain('↓ 4.00 KiB/s')
    // The Agent-scope definition is an on-demand hint, not a standing note.
    expect(hostGroup.textContent).not.toContain('shared by every Node')
    const hostHint = within(hostGroup).getByRole('button', { name: 'About Host resources' })
    expect(hostHint.getAttribute('aria-expanded')).toBe('false')
    fireEvent.click(hostHint)
    expect(hostHint.getAttribute('aria-expanded')).toBe('true')
    expect(screen.getByRole('dialog', { name: 'About Host resources' }).textContent).toContain('shared by every Node')
    fireEvent.keyDown(document, { key: 'Escape' })
    expect(screen.queryByRole('dialog', { name: 'About Host resources' })).toBeNull()
    expect(hostHint.getAttribute('aria-expanded')).toBe('false')

    // The container contract is the accepted A calibration rather than the
    // earlier single-hero-card composition: an uncarded identity block, six
    // summary tiles, and three parallel observation panels.
    expect(document.querySelector('[data-slot="node-hero-card"]')).toBeNull()
    expect(summary.querySelectorAll('[data-slot="node-summary-tile"]')).toHaveLength(6)
    expect(document.querySelectorAll('[data-slot="node-info-group"]')).toHaveLength(3)
    // The first row pairs six tiles with the uncarded Node Peer Country
    // View. Below lg the map leads visually exactly as on Home, while the
    // tiles keep their earlier DOM order, and the Node scope names its own
    // unit so it cannot be read as Home's Network map.
    const overviewRow = document.querySelector('[data-slot="node-overview"]')
    if (!overviewRow) throw new Error('Node overview row is missing')
    expect(overviewRow.contains(summary)).toBe(true)
    const nodeMap = screen.getByRole('region', { name: 'Node Peer countries' })
    expect(nodeMap.getAttribute('data-state')).toBe('disabled')
    expect(nodeMap.getAttribute('data-scope')).toBe('unavailable')
    expect(nodeMap.getAttribute('data-network-filter')).toBeNull()
    expect(nodeMap.textContent).toContain('Peer countries · Disabled by server')
    const mapSlot = overviewRow.querySelector('[data-slot="node-map"]')
    expect(mapSlot?.className).toContain('order-first')
    expect(mapSlot?.className).toContain('aspect-[2/1]')
    expect(mapSlot?.contains(nodeMap)).toBe(true)
    expect(summary.compareDocumentPosition(nodeMap) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
    for (const title of ['Chain state', 'Process', /^Host resources/]) {
      expect(screen.getByRole('heading', { level: 2, name: title })).toBeTruthy()
    }
    // The final six-chart order is process CPU %, process memory %, shared
    // Host upload/download, Peer inbound/outbound, block interval, then
    // transactions per block; the first four are lines and the last two bars.
    // Card density rule: the current value is the header's right-hand side
    // and shares one row with the title, leaving at most one weak note.
    const metricsSection = screen.getByRole('heading', { level: 2, name: 'Latest 60 seconds' }).closest('section')
    if (!metricsSection) throw new Error('Latest 60 seconds section is missing')
    for (const heading of ['Process CPU', 'Process memory', 'Host network', 'Peer connections', 'Block interval', 'Transactions / block']) {
      const card = within(metricsSection).getByRole('heading', { level: 3, name: heading }).closest('[data-slot="node-metric-card"]')
      if (!card) throw new Error(heading + ' card is missing')
      const value = card.querySelector('[data-slot="node-metric-header"] [data-slot="node-metric-value"]')
      expect(value?.textContent?.trim(), heading).toBeTruthy()
    }
    // Copy is cut to the unit and the necessary legends: the repeated
    // explanation sentences and the redundant unit words are gone. The percent
    // cards' value already ends in "%" and the axis title names the unit, so no
    // separate "%" chip repeats it beside the title.
    expect(within(metricsSection).queryAllByText('%', { exact: true })).toHaveLength(0)
    expect(within(metricsSection).queryByText('PlatON process · current observation')).toBeNull()
    expect(within(metricsSection).queryByText('Transactions in each Block Summary')).toBeNull()
    expect(within(metricsSection).queryByText(/Host upload · download/)).toBeNull()
    expect(within(metricsSection).queryByText('count')).toBeNull()
    expect(within(metricsSection).queryByText('tx/block')).toBeNull()
    expect(screen.getAllByText('2.00 KiB/s').length).toBeGreaterThan(0)
    expect(within(hostGroup).getByText('↓ 4.00 KiB/s')).toBeTruthy()
    // The retained-sample explanation opposite the section label is gone; the
    // label row carries nothing visible but the left-aligned Metric Window
    // selector (webui.md §15.38), with Live selected by default. "Latest 60 seconds"
    // still names the section, for assistive technology only.
    expect(within(metricsSection).queryByText(/Real retained samples/)).toBeNull()
    const sectionTitle = metricsSection.querySelector('header h2')
    expect(sectionTitle?.textContent).toBe('Latest 60 seconds')
    expect(sectionTitle?.className).toBe('sr-only')
    const windowSelector = within(metricsSection).getByRole('radiogroup', { name: 'Metric window' })
    expect(metricsSection.querySelector('header')?.textContent).toBe('Latest 60 seconds' + windowSelector.textContent)
    expect(metricsSection.querySelector('header')?.className).not.toContain('justify-between')
    expect(within(windowSelector).getAllByRole('radio').map((radio) => radio.textContent)).toEqual(['Live', '1h', '6h', '24h', '7d'])
    expect(within(windowSelector).getByRole('radio', { checked: true }).textContent).toBe('Live')
    // The Host network header is Emerald's: upload then download on one row,
    // each behind a direction chevron in its curve's colour. The direction names
    // are spoken, not printed as small text under the numbers.
    const hostNetworkCard = within(metricsSection).getByRole('heading', { level: 3, name: 'Host network' }).closest('[data-slot="node-metric-card"]')
    if (!hostNetworkCard) throw new Error('Host network card is missing')
    expect(hostNetworkCard.querySelector('[data-slot="node-metric-header"] [data-slot="node-metric-value"]')?.textContent).toBe('2.00 KiB/s')
    expect(hostNetworkCard.querySelector('[data-slot="node-metric-header"] [data-slot="node-metric-value-secondary"]')?.textContent).toBe('4.00 KiB/s')
    const readings = Array.from(hostNetworkCard.querySelectorAll('[data-slot="node-metric-readings"] > [data-slot="node-metric-reading"]'))
    expect(readings.map((reading) => reading.getAttribute('data-direction'))).toEqual(['up', 'down'])
    expect(readings.map((reading) => reading.textContent)).toEqual(['Upload 2.00 KiB/s', 'Download 4.00 KiB/s'])
    for (const reading of readings) {
      expect(reading.querySelector('.sr-only')?.textContent?.trim()).toMatch(/^(Upload|Download)$/)
      const chevron = reading.querySelector('[data-slot="node-metric-direction"]') as SVGElement | null
      const expected = reading.getAttribute('data-direction') === 'up' ? METRIC_SERIES_COLORS.upload : METRIC_SERIES_COLORS.download
      expect(chevron?.style.color).toBe(paletteRgb(expected))
    }
    const peerCard = within(metricsSection).getByRole('heading', { level: 3, name: 'Peer connections' }).closest('[data-slot="node-metric-card"]')
    if (!peerCard) throw new Error('Peer connections card is missing')
    // Multi-series cards embed native ECharts legends inside the canvas matching Emerald,
    // so no separate DOM legend slots are rendered.
    for (const card of [hostNetworkCard, peerCard]) {
      const plot = card.querySelector('[data-slot="node-metric-chart"]')
      if (!plot) throw new Error('chart plot is missing')
      expect(card.querySelector('[data-slot="node-metric-legend"]')).toBeNull()
    }
    expect(screen.getAllByText('12.5%').length).toBeGreaterThan(0)
    expect(within(summary).getByText('2.00 s')).toBeTruthy()
    expect(screen.getByRole('heading', { level: 2, name: 'Latest 60 seconds' })).toBeTruthy()
    expect(screen.getAllByRole('img', { name: /line chart over the last 60 seconds/ })).toHaveLength(4)
    expect(screen.getAllByRole('img', { name: /bar chart over the last 60 seconds/ })).toHaveLength(2)
    // The window is named on each axis now, so the relative "60s … 0s" caption
    // under the plots is gone rather than duplicated beside it.
    expect(screen.queryByText('60s')).toBeNull()
    expect(screen.queryByText('0s')).toBeNull()
    // The accepted resource panels are now the only progress bars on the page,
    // and each one names the value it tracks. The removed bounded-history
    // widget's bar must stay gone.
    const tracks = screen.getAllByRole('progressbar')
    expect(tracks.length).toBeGreaterThan(0)
    for (const track of tracks) expect(track.getAttribute('aria-label')).toBeTruthy()
    expect(screen.queryByText('Bounded Block History')).toBeNull()
    expect(screen.queryByRole('button', { name: 'Export public history' })).toBeNull()
    expect(screen.queryByRole('navigation', { name: 'Prototype variants' })).toBeNull()

    for (const variant of ['mission-control', 'evidence-ledger']) {
      await act(async () => {
        window.history.pushState({}, '', `/nodes/node-1?variant=${variant}`)
        window.dispatchEvent(new PopStateEvent('popstate'))
        await Promise.resolve()
      })
      expect(screen.getByRole('heading', { level: 1, name: 'Validator A' })).toBeTruthy()
      expect(screen.queryByRole('navigation', { name: 'Prototype variants' })).toBeNull()
    }

    // Continuous reading replaces the Details/Network tabs. Validator
    // diagnostics remains the only page-level disclosure; the retired Peer
    // diagnostics region and the low-frequency technical details card are gone.
    expect(screen.queryByRole('tab')).toBeNull()
    expect(screen.queryByText('Peer diagnostics')).toBeNull()
    expect(screen.queryByRole('heading', { name: 'Peer history' })).toBeNull()
    expect(screen.queryByText('Identifiers and technical details')).toBeNull()
  })

  it('reports a measured gap, a never-observed series and an absence nobody can prove instead of inventing evidence', async () => {
    const at = (seconds: number) => new Date(Date.parse('2026-08-19T23:59:00Z') + seconds * 1000).toISOString()
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1': () => jsonResponse({
        nodeId: 'node-1', displayName: 'Validator A', networkKey: 'mainnet',
        health: 'healthy', healthReason: 'rpc reachable', currency: 'current',
        rpcState: 'ok', syncState: 'synced', consensusState: 'current', processState: 'running',
        currentHead: 123, historicalHighWatermark: 120, networkReferenceHead: 123,
        networkReferenceConfidence: 'high', resyncState: 'idle', resyncProgress: null,
        hostCpuPercent: 42.5, peers: { peerCount: 5, freshness: 'fresh', state: 'fresh' },
      }, 200),
      '/api/public/v1/nodes/node-1/history?limit=2': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1/metrics': () => jsonResponse({
        from: '2026-08-19T23:59:00Z', to: '2026-08-20T00:00:00Z', windowSeconds: 60,
        processCpuPercent: [5, 10, 15, 45, 50, 55].map((seconds) => ({ sampledAt: at(seconds), value: 20 })),
        processMemoryPercent: [], dataDirectoryPercent: [],
        networkRxBytesPerSec: [], networkTxBytesPerSec: [], peerInboundCount: [], peerOutboundCount: [],
        blockIntervalMs: [], transactionCount: [],
        series: [
          {
            metric: 'processCpuPercent', observed: true, neverObservedProven: true, observationCount: 6,
            firstObservedAt: at(5), lastObservedAt: at(55),
            cadenceSeconds: 5, gapThresholdSeconds: 15, coveredSeconds: 20, unobservedTailSeconds: 5,
            gaps: [{ from: at(15), to: at(45), seconds: 30, kind: 'collection_gap' }],
          },
          {
            // A series stored under a metric name has a ledger, so its absence
            // is proof that nobody ever reported it
            // (crates/platpulse-server/src/http/public.rs, metric_series_has_ledger).
            metric: 'processMemoryPercent', observed: false, neverObservedProven: true, observationCount: 0,
            firstObservedAt: null, lastObservedAt: null,
            cadenceSeconds: 0, gapThresholdSeconds: 0, coveredSeconds: 0, unobservedTailSeconds: 0, gaps: [],
          },
          {
            // The block series have no ledger, so once their rows expire the
            // Server can prove nothing about them and says so.
            metric: 'transactionCount', observed: false, neverObservedProven: false, observationCount: 0,
            firstObservedAt: null, lastObservedAt: null,
            cadenceSeconds: 0, gapThresholdSeconds: 0, coveredSeconds: 0, unobservedTailSeconds: 0, gaps: [],
          },
        ],
      }, 200),
    })
    vi.stubGlobal('EventSource', FakeEventSource)
    window.history.replaceState({}, '', '/nodes/node-1')

    render(<App />)
    await act(async () => {
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    expect(await screen.findByRole('heading', { level: 1, name: 'Validator A' })).toBeTruthy()
    const metricsSection = screen.getByRole('heading', { level: 2, name: 'Latest 60 seconds' }).closest('section')
    if (!metricsSection) throw new Error('Latest 60 seconds section is missing')

    const cpuCard = within(metricsSection).getByRole('heading', { level: 3, name: 'Process CPU' }).closest('[data-slot="node-metric-card"]')
    if (!cpuCard) throw new Error('Process CPU card is missing')
    // One measured silence splits the window in two stretches: the curve ends
    // at the last observation before the gap and resumes at the first one after
    // it, and nothing is drawn across the thirty seconds nobody observed. The
    // observations and the verdict are the ones the Server really derives from
    // them (crates/platpulse-server/src/http/public.rs,
    // public_metric_coverage_names_the_silence_of_a_recovered_series): five
    // second cadence, fifteen second threshold, and two more observations after
    // the gap that settle the rhythm again. The plot counts what it was handed
    // — six in-window observations, drawn as two runs — and the exact geometry
    // of those runs is asserted against real ECharts in
    // src/components/nodeMetricChart.test.ts.
    const plot = cpuCard.querySelector('[data-slot="node-metric-chart"]')
    expect(plot?.getAttribute('data-points')).toBe('6')
    expect(plot?.getAttribute('data-runs')).toBe('2')
    // The silence is not printed under the title any more: the card draws no
    // small print for it, and the chart's accessible description carries it.
    expect(cpuCard.querySelector('[data-slot="node-metric-coverage"]')).toBeNull()
    const description = cpuCard.querySelector('[id^="node-metric-chart-desc-"]')
    expect(description?.className).toBe('sr-only')
    expect(description?.textContent).toContain('1 gap in this window')
    expect(plot?.getAttribute('aria-describedby')).toBe(description?.getAttribute('id'))

    const memoryCard = within(metricsSection).getByRole('heading', { level: 3, name: 'Process memory' }).closest('[data-slot="node-metric-card"]')
    if (!memoryCard) throw new Error('Process memory card is missing')
    // A series the Server never observed says so instead of holding a flat line,
    // in the chart's own accessible description rather than as visible small print.
    expect(memoryCard.querySelector('[data-slot="node-metric-coverage"]')).toBeNull()
    expect(memoryCard.querySelector('[id^="node-metric-chart-desc-"]')?.textContent).toContain('No samples reported yet')

    const transactionCard = within(metricsSection).getByRole('heading', { level: 3, name: 'Transactions / block' }).closest('[data-slot="node-metric-card"]')
    if (!transactionCard) throw new Error('Transactions / block card is missing')
    // An absence the Server cannot prove is an unknown, not a claim that nobody
    // ever reported the series: the card says what the evidence supports.
    expect(transactionCard.querySelector('[data-slot="node-metric-coverage"]')).toBeNull()
    expect(transactionCard.querySelector('[id^="node-metric-chart-desc-"]')?.textContent).toContain('No retained observations')
    expect(transactionCard.querySelector('[data-slot="node-metric-chart-empty"]')?.textContent).toBe('No samples in the last minute')
    expect(transactionCard.querySelectorAll('[data-slot="node-metric-chart-bar"]')).toHaveLength(0)
  })

  it('guides an unauthenticated visitor to the login page', async () => {
    mockFetch({
      '/api/public/v1/session': () => errorBody('auth_required'),
      '/api/public/v1/access': () => jsonResponse({ mode: 'private', authorizationGeneration: 0 }, 200),
    })

    render(<App />)
    expect(
      await screen.findByRole('heading', { level: 1, name: 'Sign in to PlatPulse' }),
    ).toBeTruthy()
  })

  it('holds on ServerUnavailable and recovers to Home when transient /access 503 clears', async () => {
    vi.useFakeTimers()
    let accessCalls = 0
    mockFetch({
      '/api/public/v1/session': () => errorBody('auth_required'),
      '/api/public/v1/access': () => {
        accessCalls += 1
        if (accessCalls === 1) {
          return new Response('service unavailable', { status: 503 })
        }
        return jsonResponse({ mode: 'public', authorizationGeneration: 2 }, 200)
      },
      '/api/public/v1/networks': () => jsonResponse([], 200),
    })

    render(<App />)
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0)
    })
    expect(screen.getByText('The Server is temporarily unavailable. Retrying automatically.')).toBeTruthy()
    expect(document.querySelector('[data-slot="server-unavailable-card"]')).not.toBeNull()
    expect(screen.queryByRole('heading', { level: 1, name: 'Sign in to PlatPulse' })).toBeNull()

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000)
    })
    expect(screen.getByRole('region', { name: 'Home' })).toBeTruthy()
    expect(accessCalls).toBeGreaterThanOrEqual(2)
  })

  it('recovers immediately when authoritative site access arrives while retrying', async () => {
    mockFetch({
      '/api/public/v1/session': () => errorBody('auth_required'),
      '/api/public/v1/access': () => new Response('service unavailable', { status: 503 }),
      '/api/public/v1/networks': () => jsonResponse([], 200),
    })

    render(<App />)
    expect(
      await screen.findByText('The Server is temporarily unavailable. Retrying automatically.'),
    ).toBeTruthy()

    await act(async () => {
      applySiteAccessSettings({ mode: 'public', authorizationGeneration: 5 })
      await Promise.resolve()
    })
    expect(await screen.findByRole('region', { name: 'Home' })).toBeTruthy()
  })

  it('probes /access in parallel with /session and mounts HomeLayout once at the confirmed generation', async () => {
    let resolveSession!: (res: Response) => void
    let resolveAccess!: (res: Response) => void
    const networkGenerations: Array<string | null> = []

    const fetchMock = vi.fn((input: RequestInfo | URL) => {
      const request = input instanceof Request ? input : new Request(String(input))
      const url = request.url.replace(TEST_ORIGIN, '')
      if (url === '/api/public/v1/session') {
        return new Promise<Response>((resolve) => { resolveSession = resolve })
      }
      if (url === '/api/public/v1/access') {
        return new Promise<Response>((resolve) => { resolveAccess = resolve })
      }
      if (url === '/api/public/v1/networks') {
        networkGenerations.push(request.headers.get('X-PlatPulse-Access-Generation'))
        return Promise.resolve(jsonResponse([], 200))
      }
      return Promise.resolve(jsonResponse({ error: { code: 'not_found' } }, 404))
    })
    vi.stubGlobal('fetch', fetchMock)

    render(<App />)
    await waitFor(() => {
      const urls = fetchMock.mock.calls.map(([input]) =>
        (input instanceof Request ? input.url : String(input)).replace(TEST_ORIGIN, ''),
      )
      expect(urls).toContain('/api/public/v1/session')
      expect(urls).toContain('/api/public/v1/access')
    })

    await act(async () => {
      resolveSession(jsonResponse(OWNER_SESSION, 200))
      await Promise.resolve()
    })
    expect(networkGenerations).toEqual([])
    expect(screen.getByText('Checking access…')).toBeTruthy()

    await act(async () => {
      resolveAccess(jsonResponse({ mode: 'private', authorizationGeneration: 3 }, 200))
      await Promise.resolve()
    })
    expect(await screen.findByRole('region', { name: 'Home' })).toBeTruthy()
    await waitFor(() => expect(networkGenerations).toEqual(['3']))
  })

  it('renders the Home shell for an authenticated Owner', async () => {
    mockFetch({ '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200) })

    render(<App />)
    expect(await screen.findByRole('region', { name: 'Home' })).toBeTruthy()
    const brand = screen.getByRole('link', { name: 'PlatPulse' })
    expect(brand.querySelector('img')?.getAttribute('src')).toContain('platpulse-mark')
    expect(brand.textContent).toBe('PlatPulse')
    const adminLink = screen.getByRole('link', { name: 'Admin' })
    // Icon-only like the Emerald reference, but still named for assistive
    // technology and still a full-size target.
    expect(adminLink.textContent).toBe('')
    expect(adminLink.getAttribute('aria-label')).toBe('Admin')
    expect(adminLink.querySelector('svg')).toBeTruthy()
  })

  it('renders the unified Admin brand link and retained header actions', async () => {
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
    })

    render(<App />)
    await screen.findByRole('region', { name: 'Home' })
    await goToAdmin()
    await screen.findByRole('heading', { level: 1, name: 'Overview' })

    try {
      const brand = screen.getByRole('link', { name: 'PlatPulse' })
      expect(brand.getAttribute('href')).toBe('/')
      expect(brand.querySelector('img')?.getAttribute('src')).toContain('platpulse-mark')
      expect(brand.querySelector('img')?.getAttribute('alt')).toBe('')
      expect(screen.queryByRole('link', { name: 'Home' })).toBeNull()
      expect(screen.getByRole('button', { name: 'Sign out' })).toBeTruthy()
      expect(screen.getByRole('link', { name: 'Overview' }).getAttribute('aria-current')).toBe('page')
    } finally {
      await act(async () => {
        window.history.pushState({}, '', '/')
        window.dispatchEvent(new PopStateEvent('popstate'))
        await Promise.resolve()
      })
      await screen.findByRole('region', { name: 'Home' })
    }
  })

  it('signs in and returns to Home', async () => {
    mockFetch({
      '/api/public/v1/session': () => errorBody('auth_required'),
      '/api/public/v1/access': () => jsonResponse({ mode: 'private', authorizationGeneration: 0 }, 200),
      '/api/public/v1/login': () => jsonResponse(OWNER_SESSION, 200),
    })

    render(<App />)
    await screen.findByRole('heading', { level: 1, name: 'Sign in to PlatPulse' })
    await signIn()
    expect(screen.getByRole('link', { name: 'Admin' })).toBeTruthy()
  })

  it('shows the invalid-credentials error without navigating', async () => {
    mockFetch({
      '/api/public/v1/session': () => errorBody('auth_required'),
      '/api/public/v1/access': () => jsonResponse({ mode: 'private', authorizationGeneration: 0 }, 200),
      '/api/public/v1/login': () => errorBody('invalid_credentials'),
    })

    render(<App />)
    await screen.findByRole('heading', { level: 1, name: 'Sign in to PlatPulse' })
    fireEvent.change(screen.getByLabelText('Username'), { target: { value: 'admin' } })
    fireEvent.change(screen.getByLabelText('Password'), { target: { value: 'wrong' } })
    fireEvent.click(screen.getByRole('button', { name: 'Sign in' }))

    await screen.findByRole('alert')
    expect(screen.getByRole('alert').textContent).toContain('Invalid username or password')
    expect(screen.getByRole('heading', { level: 1, name: 'Sign in to PlatPulse' })).toBeTruthy()
  })

  it('signs out back to the login page', async () => {
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/logout': () => new Response(null, { status: 204 }),
    })

    render(<App />)
    await screen.findByRole('region', { name: 'Home' })
    await goToAdmin()
    await screen.findByRole('heading', { level: 1, name: 'Overview' })
    fireEvent.click(screen.getByRole('button', { name: 'Sign out' }))
    expect(
      await screen.findByRole('heading', { level: 1, name: 'Sign in to PlatPulse' }),
    ).toBeTruthy()
  })

  it('stays signed in when logout revocation fails', async () => {
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/logout': () =>
        jsonResponse(
          {
            error: {
              code: 'session_revocation_failed',
              message: 'could not revoke the session; try again',
              requestId: 'r2',
              fields: [],
            },
          },
          500,
        ),
    })

    render(<App />)
    await screen.findByRole('region', { name: 'Home' })
    await goToAdmin()
    await screen.findByRole('heading', { level: 1, name: 'Overview' })
    fireEvent.click(screen.getByRole('button', { name: 'Sign out' }))
    expect(await screen.findByText('Could not sign out. Try again.')).toBeTruthy()
    expect(screen.getByRole('heading', { level: 1, name: 'Overview' })).toBeTruthy()
  })

  it('allows a Viewer into Home, hides Admin, and refuses the Admin shell', async () => {
    mockFetch({ '/api/public/v1/session': () => jsonResponse(VIEWER_SESSION, 200) })

    render(<App />)
    await act(async () => {
      window.history.pushState({}, '', '/')
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    await screen.findByRole('region', { name: 'Home' })
    // Viewers are not offered an Admin entry point; the Server remains the
    // enforcement boundary for anyone who navigates there anyway.
    expect(screen.queryByRole('link', { name: 'Admin' })).toBeNull()
    window.history.pushState({}, '', '/admin')
    window.dispatchEvent(new PopStateEvent('popstate'))
    expect(
      await screen.findByRole('heading', { level: 1, name: 'Owner access required' }),
    ).toBeTruthy()
    expect(screen.getByRole('link', { name: 'Return to Home' }).getAttribute('href')).toBe('/')
    expect(screen.getByRole('link', { name: 'Sign in as Owner' }).getAttribute('href')).toBe('/login')
  })

  it('renders published Network and Node data on Home', async () => {
    const nodePayload = PUBLIC_NODE
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([{
        networkKey: 'mainnet',
        displayName: 'Mainnet',
        nodes: [nodePayload],
      }], 200),
      '/api/public/v1/nodes/node-1': () => jsonResponse(nodePayload, 200),
    })

    render(<App />)
    const homeLink = await screen.findByRole('link', { name: 'PlatPulse' })
    fireEvent.click(homeLink)
    expect(await screen.findByRole('region', { name: 'Home' })).toBeTruthy()
    // Node navigation is the stretched title link naming the Node; the card
    // body (Network, role, metrics, linked Validator) stays outside the anchor
    // so its own controls never trigger navigation. The Network stays plain text.
    const nodeCard = await screen.findByRole('link', { name: /Validator A/ })
    expect(nodeCard.getAttribute('href')).toBe('/nodes/node-1')
    const nodeArticle = nodeCard.closest('[data-slot="node-card"]')
    expect(nodeArticle?.textContent).toContain('Mainnet')
    expect(screen.queryByRole('link', { name: 'Mainnet' })).toBeNull()
    expect(screen.getByRole('img', { name: 'Healthy' })).toBeTruthy()
    fireEvent.click(nodeCard)
    expect(await screen.findByRole('heading', { level: 1, name: 'Validator A' })).toBeTruthy()
    // The same-tab return restores the reader's own reading (#224): the crumb
    // names its destination, the departure is rebuilt into an ordinary Home
    // URL, and the row the reader left from has focus again.
    const backHome = screen.getByRole('link', { name: /Back to Home/ })
    expect(backHome.getAttribute('href')).toBe('/')
    fireEvent.click(backHome)
    expect(await screen.findByRole('region', { name: 'Home' })).toBeTruthy()
    expect(window.location.search).toBe('')
    expect(document.activeElement).toBe(screen.getByRole('link', { name: /Validator A/ }))
  })

  it('gives a bare arrival at Home the top, and the reader their own Node back', async () => {
    const scrollTo = vi.fn()
    Object.defineProperty(document, 'scrollingElement', {
      configurable: true,
      writable: true,
      value: { scrollTo },
    })
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([{
        networkKey: 'mainnet',
        displayName: 'Mainnet',
        nodes: [PUBLIC_NODE],
      }], 200),
      '/api/public/v1/nodes/node-1': () => jsonResponse(PUBLIC_NODE, 200),
    })

    render(<App />)
    await act(async () => {
      window.history.pushState({}, '', '/')
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })

    // A bare arrival: the brand link leaves a scrolled Node detail for a Home
    // that inherits no reading, so it starts where a new reading starts.
    fireEvent.click(await screen.findByRole('link', { name: /Validator A/ }))
    expect(await screen.findByRole('heading', { level: 1, name: 'Validator A' })).toBeTruthy()
    fireEvent.click(screen.getByRole('link', { name: 'PlatPulse' }))
    expect(await screen.findByRole('region', { name: 'Home' })).toBeTruthy()
    await waitFor(() => expect(scrollTo).toHaveBeenCalledWith({ top: 0 }))

    // The same tab's own return is the one arrival that is not bare: Home owes
    // the reader the Node they left from, lands on it, and must not drag the
    // page back to the top underneath that landing (issue #224).
    scrollTo.mockClear()
    fireEvent.click(screen.getByRole('link', { name: /Validator A/ }))
    expect(await screen.findByRole('heading', { level: 1, name: 'Validator A' })).toBeTruthy()
    fireEvent.click(screen.getByRole('link', { name: /Back to Home/ }))
    await waitFor(() =>
      expect(document.activeElement).toBe(screen.getByRole('link', { name: /Validator A/ })),
    )
    expect(scrollTo).not.toHaveBeenCalled()
  })

  it('redirects the removed public Network route to Home', async () => {
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
    })

    render(<App />)
    await act(async () => {
      window.history.pushState({}, '', '/networks/mainnet')
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })

    expect(await screen.findByRole('region', { name: 'Home' })).toBeTruthy()
  })

  it('keeps the Public Node route and last-good detail during a failed live refresh', async () => {
    let nodeCalls = 0
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1': () => {
        nodeCalls += 1
        return nodeCalls === 1
          ? jsonResponse({
              nodeId: 'node-1', displayName: 'Validator A', networkKey: 'mainnet',
              health: 'healthy', healthReason: 'rpc reachable', currency: 'current',
              rpcState: 'ok', syncState: 'synced', consensusState: 'current', processState: 'running',
              currentHead: 123, historicalHighWatermark: 120, networkReferenceHead: 123,
              networkReferenceConfidence: 'high', resyncState: 'idle', resyncProgress: null,
              hostCpuPercent: 42.5, peers: { peerCount: 5, freshness: 'fresh', state: 'fresh' },
            }, 200)
          : jsonResponse({ error: { code: 'unavailable', message: 'refresh failed' } }, 503)
      },
      '/api/public/v1/nodes/node-1/history?limit=2': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1/metrics': () => jsonResponse({
        from: '2026-08-19T23:59:00Z', to: '2026-08-20T00:00:00Z', windowSeconds: 60,
        processCpuPercent: [], processMemoryPercent: [], dataDirectoryPercent: [],
        networkRxBytesPerSec: [], networkTxBytesPerSec: [], peerInboundCount: [], peerOutboundCount: [],
        blockIntervalMs: [], transactionCount: [],
      }, 200),
    })
    vi.stubGlobal('EventSource', FakeEventSource)
    window.history.replaceState({}, '', '/nodes/node-1')

    render(<App />)
    await act(async () => {
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    expect(await screen.findByRole('heading', { level: 1, name: 'Validator A' })).toBeTruthy()
    expect(screen.getAllByRole('img', { name: /line chart over the last 60 seconds/ })).toHaveLength(4)
    expect(screen.getAllByRole('img', { name: /bar chart over the last 60 seconds/ })).toHaveLength(2)
    expect(screen.getAllByText('No samples in the last minute')).toHaveLength(6)

    await act(async () => {
      expect(FakeEventSource.latest).toBeTruthy()
      FakeEventSource.latest?.emit(
        'invalidation',
        JSON.stringify({ version: 1, eventId: 3, resource: 'collection', revision: 3 }),
      )
      await Promise.resolve()
    })

    await waitFor(() => expect(nodeCalls).toBe(2))
    window.dispatchEvent(new Event('offline'))
    expect(await screen.findByText('You are offline')).toBeTruthy()
    expect(screen.getByRole('heading', { level: 1, name: 'Validator A' })).toBeTruthy()
    expect(screen.getByText(/last successful Node data/i)).toBeTruthy()
  })

  it('retains the last metric window with a light notice when a history refresh fails, then clears it', async () => {
    const sample = (from: string, to: string, values: [number, number]) => [{ sampledAt: from, value: values[0] }, { sampledAt: to, value: values[1] }]
    const metricWindow = (from: string, to: string) => ({
      from, to, windowSeconds: 60,
      processCpuPercent: sample(from, to, [10, 12]), processMemoryPercent: sample(from, to, [20, 25]), dataDirectoryPercent: [],
      networkRxBytesPerSec: sample(from, to, [2048, 4096]), networkTxBytesPerSec: [],
      peerInboundCount: sample(from, to, [7, 8]), peerOutboundCount: sample(from, to, [3, 4]),
      blockIntervalMs: sample(from, to, [1800, 2000]), transactionCount: sample(from, to, [3, 4]),
    })
    let metricsCalls = 0
    let historyCalls = 0
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1': () => jsonResponse({
        nodeId: 'node-1', displayName: 'Validator A', networkKey: 'mainnet',
        health: 'healthy', healthReason: 'rpc reachable', currency: 'current',
        rpcState: 'ok', syncState: 'ok', consensusState: 'current', processState: 'running',
        currentHead: 123, historicalHighWatermark: 120, networkReferenceHead: 123,
        networkReferenceConfidence: 'high', resyncState: 'idle', resyncProgress: null,
        hostCpuPercent: 42.5, peers: { peerCount: 5, freshness: 'fresh', state: 'fresh' },
      }, 200),
      '/api/public/v1/nodes/node-1/history?limit=2': () => {
        historyCalls += 1
        return historyCalls === 2
          ? jsonResponse({ error: { code: 'unavailable', message: 'refresh failed' } }, 503)
          : jsonResponse([
              { nodeId: 'node-1', height: 123, blockTimeMs: 1_755_638_400_000, transactionCount: 4, observedAt: '2026-08-20T00:00:00Z' },
              { nodeId: 'node-1', height: 122, blockTimeMs: 1_755_638_398_000, transactionCount: 3, observedAt: '2026-08-19T23:59:58Z' },
            ], 200)
      },
      '/api/public/v1/nodes/node-1/metrics': () => {
        metricsCalls += 1
        if (metricsCalls === 2) return jsonResponse({ error: { code: 'unavailable', message: 'refresh failed' } }, 503)
        return metricsCalls === 1
          ? jsonResponse(metricWindow('2026-08-19T23:59:00Z', '2026-08-20T00:00:00Z'), 200)
          : jsonResponse(metricWindow('2026-08-20T00:01:00Z', '2026-08-20T00:02:00Z'), 200)
      },
    })
    vi.stubGlobal('EventSource', FakeEventSource)
    window.history.replaceState({}, '', '/nodes/node-1')
    render(<App />)
    await act(async () => {
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    expect(await screen.findByRole('heading', { level: 2, name: 'Latest 60 seconds' })).toBeTruthy()
    // Normal state: no standing status line beside the window title.
    expect(document.querySelector('[data-slot="node-metrics-refresh-error"]')).toBeNull()
    expect(screen.queryByRole('button', { name: 'Retained window times' })).toBeNull()
    const invalidate = async (eventId: number) => {
      await act(async () => {
        FakeEventSource.latest?.emit('invalidation', JSON.stringify({ version: 1, eventId, resource: 'collection', revision: eventId }))
        await Promise.resolve()
      })
    }

    await invalidate(3)
    await waitFor(() => expect(metricsCalls).toBe(2))
    // The failed refresh keeps the last window and says so: the title no longer
    // claims "Latest", and the charts keep their own window.
    expect(await screen.findByText('History update failed · Showing previous window')).toBeTruthy()
    expect(screen.getByRole('heading', { level: 2, name: 'Retained 60-second window' })).toBeTruthy()
    expect(screen.queryByRole('heading', { level: 2, name: 'Latest 60 seconds' })).toBeNull()
    expect(screen.getAllByRole('img', { name: /chart over a retained 60-second window/ })).toHaveLength(6)
    expect(screen.queryAllByRole('img', { name: /over the last 60 seconds/ })).toHaveLength(0)
    expect(screen.queryByText('Metric history unavailable')).toBeNull()
    // The retained window keeps its own missing-direction semantics.
    expect(screen.getByText(/Upload unavailable in this window/)).toBeTruthy()
    expect(screen.getByRole('heading', { level: 1, name: 'Validator A' })).toBeTruthy()
    expect(screen.queryByText(/Node refresh failed/)).toBeNull()
    // The block history failure is stated beside the block history only.
    await waitFor(() => expect(historyCalls).toBe(2))
    expect(await screen.findByText(/Block history update failed/)).toBeTruthy()
    const windowHint = screen.getByRole('button', { name: 'Retained window times' })
    fireEvent.click(windowHint)
    const retained = screen.getByRole('dialog', { name: 'Retained window times' })
    expect(retained.querySelector('[data-slot="node-metrics-retained-window"]')?.textContent).toBe('From 19 Aug 2026, 23:59:00 UTC to 20 Aug 2026, 00:00:00 UTC')
    fireEvent.keyDown(document, { key: 'Escape' })
    expect(document.activeElement).toBe(windowHint)

    await invalidate(4)
    await waitFor(() => expect(metricsCalls).toBe(3))
    // Recovery clears the notice and the title reads Latest again.
    await waitFor(() => expect(screen.queryByText('History update failed · Showing previous window')).toBeNull())
    expect(screen.getByRole('heading', { level: 2, name: 'Latest 60 seconds' })).toBeTruthy()
    await waitFor(() => expect(screen.queryByText(/Block history update failed/)).toBeNull())
  })

  it('switches the Metric Window through the URL without ever drawing the previous window (#247)', async () => {
    const NODE_BODY = {
      nodeId: 'node-1', displayName: 'Validator A', networkKey: 'mainnet',
      health: 'healthy', healthReason: 'rpc reachable', currency: 'current',
      rpcState: 'ok', syncState: 'ok', consensusState: 'current', processState: 'running',
      currentHead: 123, historicalHighWatermark: 120, networkReferenceHead: 123,
      networkReferenceConfidence: 'high', resyncState: 'idle', resyncProgress: null,
      hostCpuPercent: 42.5, processCpuPercent: 12.5, peers: { peerCount: 5, freshness: 'fresh', state: 'fresh' },
    }
    const live = {
      from: '2026-08-19T23:59:00Z', to: '2026-08-20T00:00:00Z', windowSeconds: 60,
      processCpuPercent: [{ sampledAt: '2026-08-19T23:59:30Z', value: 10 }, { sampledAt: '2026-08-19T23:59:50Z', value: 12 }],
      processMemoryPercent: [], dataDirectoryPercent: [], networkRxBytesPerSec: [], networkTxBytesPerSec: [],
      peerInboundCount: [], peerOutboundCount: [], blockIntervalMs: [], transactionCount: [],
    }
    const bucket = (start: string, end: string, max: number, open = false) => ({
      sampledAt: start,
      value: max,
      bucket: { start, end, grainSeconds: 60, minValue: max - 5, maxValue: max, lastValue: max - 1, sampleCount: 12, firstObservedAt: start, lastObservedAt: start, open },
    })
    const sixHours = {
      from: '2026-08-19T18:00:00Z', to: '2026-08-20T00:00:30Z', windowSeconds: 21_600,
      processCpuPercent: [bucket('2026-08-19T23:58:00Z', '2026-08-19T23:59:00Z', 40), bucket('2026-08-19T23:59:00Z', '2026-08-20T00:00:00Z', 55), bucket('2026-08-20T00:00:00Z', '2026-08-20T00:01:00Z', 30, true)],
      processMemoryPercent: [], dataDirectoryPercent: [], networkRxBytesPerSec: [], networkTxBytesPerSec: [],
      peerInboundCount: [], peerOutboundCount: [],
      // The block tiers (#248): one bucket of each block series.
      blockIntervalMs: [bucket('2026-08-19T23:59:00Z', '2026-08-20T00:00:00Z', 3_000)],
      transactionCount: [{ ...bucket('2026-08-19T23:59:00Z', '2026-08-20T00:00:00Z', 9), bucket: { ...bucket('2026-08-19T23:59:00Z', '2026-08-20T00:00:00Z', 9).bucket, totalValue: 60 } }],
      series: [],
      metricWindow: { window: '6h', grain: '1m', grainSeconds: 60, unavailableSeries: [] },
    }
    const requests: string[] = []
    let releaseSixHours: (() => void) | null = null
    let sixHourCalls = 0
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1': () => jsonResponse(NODE_BODY, 200),
      '/api/public/v1/nodes/node-1/history?limit=2': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1/metrics': () => {
        requests.push('live')
        return jsonResponse(live, 200)
      },
      '/api/public/v1/nodes/node-1/metrics?window=6h': () => {
        requests.push('6h')
        sixHourCalls += 1
        if (sixHourCalls === 2) return jsonResponse({ error: { code: 'unavailable', message: 'failed' } }, 503)
        return new Promise<Response>((resolve) => { releaseSixHours = () => resolve(jsonResponse(sixHours, 200)) })
      },
      '/api/public/v1/nodes/node-1/metrics?window=7d': () => {
        requests.push('7d')
        return jsonResponse({ error: { code: 'unavailable', message: 'failed' } }, 503)
      },
    })
    vi.stubGlobal('EventSource', FakeEventSource)
    // A value outside the enum falls back to Live and is rewritten in place.
    window.history.replaceState({}, '', '/nodes/node-1?window=30d')
    const entries = window.history.length
    render(<App />)
    await act(async () => {
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    expect(await screen.findByRole('heading', { level: 2, name: 'Latest 60 seconds' })).toBeTruthy()
    await waitFor(() => expect(window.location.search).toBe(''))
    expect(window.history.length).toBe(entries)
    expect(requests).toEqual(['live'])
    expect(screen.getAllByRole('img', { name: /line chart over the last 60 seconds/ })).toHaveLength(4)

    // Selecting 6h writes the URL and never shows the Live answer meanwhile:
    // all six cards are loading, the two block cards included (#248).
    fireEvent.click(screen.getByRole('radio', { name: '6h' }))
    await waitFor(() => expect(window.location.search).toBe('?window=6h'))
    expect(await screen.findAllByText('Loading 6-hour window…')).toHaveLength(6)
    expect(screen.queryByText('Block charts show the Live window only')).toBeNull()
    expect(screen.queryAllByRole('img', { name: /over the last 60 seconds/ })).toHaveLength(0)
    expect(screen.getByRole('radio', { name: '6h' }).getAttribute('aria-checked')).toBe('true')
    await waitFor(() => expect(releaseSixHours).not.toBeNull())
    await act(async () => {
      releaseSixHours?.()
      await Promise.resolve()
    })
    expect(await screen.findByRole('heading', { level: 2, name: 'Latest 6 hours' })).toBeTruthy()
    expect(screen.getAllByRole('img', { name: /line chart over the last 6 hours/ })).toHaveLength(4)
    // The block cards keep their title and current value and draw their
    // buckets over the same window (#248).
    expect(screen.getAllByRole('img', { name: /bar chart over the last 6 hours/ })).toHaveLength(2)
    const blockCard = screen.getByRole('heading', { level: 3, name: 'Block interval' }).closest('[data-slot="node-metric-card"]')
    expect(blockCard?.querySelector('[data-slot="node-metric-value"]')?.textContent).toBeTruthy()
    expect(blockCard?.querySelector('[data-slot="node-metric-chart"]')?.getAttribute('data-points')).toBe('1')
    const cpuPlot = screen.getByRole('img', { name: 'Process CPU line chart over the last 6 hours' })
    expect(cpuPlot.getAttribute('data-points')).toBe('3')
    expect(document.getElementById(cpuPlot.getAttribute('aria-describedby') ?? '')?.textContent).toContain("drawn through each bucket's maximum")

    // A longer window refreshes on the clock, at most once per grain, and is
    // not woken by an Invalidation Event.
    const sixHourQuery = publicQueryClient.getQueryCache().findAll({ queryKey: ['public', 'node', 'node-1', 'metrics', '6h'] })[0]
    expect(sixHourQuery?.observers[0]?.options.refetchInterval).toBe(60_000)
    await act(async () => {
      FakeEventSource.latest?.emit('invalidation', JSON.stringify({ version: 1, eventId: 5, resource: 'collection', revision: 5 }))
      await new Promise((resolve) => setTimeout(resolve, 300))
    })
    expect(requests.filter((request) => request === '6h')).toHaveLength(1)

    // A failed refresh keeps the drawn window and names it.
    await act(async () => {
      await sixHourQuery?.fetch().catch(() => undefined)
    })
    expect(await screen.findByRole('heading', { level: 2, name: 'Retained 6-hour window' })).toBeTruthy()
    expect(screen.getByText('History update failed · Showing previous window')).toBeTruthy()
    expect(screen.getAllByRole('img', { name: /line chart over a retained 6-hour window/ })).toHaveLength(4)
    expect(screen.getAllByRole('img', { name: /bar chart over a retained 6-hour window/ })).toHaveLength(2)

    // Arrow keys move the one selection: Right from 6h is 24h... and End is 7d,
    // whose first failure is the unavailable state, never a retained window.
    const selected = screen.getByRole('radio', { name: '6h' })
    expect(selected.tabIndex).toBe(0)
    expect(screen.getByRole('radio', { name: 'Live' }).tabIndex).toBe(-1)
    fireEvent.keyDown(selected, { key: 'End' })
    await waitFor(() => expect(window.location.search).toBe('?window=7d'))
    expect(document.activeElement).toBe(screen.getByRole('radio', { name: '7d' }))
    expect(await screen.findAllByText('Metric history unavailable')).toHaveLength(6)
    expect(screen.queryByRole('heading', { level: 2, name: /Retained/ })).toBeNull()
    expect(screen.getByRole('heading', { level: 2, name: 'Latest 7 days' })).toBeTruthy()

    // Back to Live: no parameter, and Live is fetched again rather than drawn
    // from a cache it held before the switch.
    fireEvent.keyDown(screen.getByRole('radio', { name: '7d' }), { key: 'Home' })
    await waitFor(() => expect(window.location.search).toBe(''))
    await waitFor(() => expect(requests.filter((request) => request === 'live')).toHaveLength(2))
    expect(await screen.findByRole('heading', { level: 2, name: 'Latest 60 seconds' })).toBeTruthy()
  })

  it('keeps a first metric-history failure as the empty state rather than a retained window', async () => {
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1': () => jsonResponse({
        nodeId: 'node-1', displayName: 'Validator A', networkKey: 'mainnet',
        health: 'healthy', healthReason: 'rpc reachable', currency: 'current',
        rpcState: 'ok', syncState: 'ok', consensusState: 'current', processState: 'running',
        currentHead: 123, historicalHighWatermark: 120, networkReferenceHead: 123,
        networkReferenceConfidence: 'high', resyncState: 'idle', resyncProgress: null,
        hostCpuPercent: 42.5, peers: { peerCount: 5, freshness: 'fresh', state: 'fresh' },
      }, 200),
      '/api/public/v1/nodes/node-1/history?limit=2': () => jsonResponse({ error: { code: 'unavailable', message: 'failed' } }, 503),
      '/api/public/v1/nodes/node-1/metrics': () => jsonResponse({ error: { code: 'unavailable', message: 'failed' } }, 503),
    })
    vi.stubGlobal('EventSource', FakeEventSource)
    window.history.replaceState({}, '', '/nodes/node-1')
    render(<App />)
    await act(async () => {
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    expect(await screen.findByRole('heading', { level: 1, name: 'Validator A' })).toBeTruthy()
    await waitFor(() => expect(screen.getAllByText('Metric history unavailable')).toHaveLength(6))
    expect(screen.getByRole('heading', { level: 2, name: 'Latest 60 seconds' })).toBeTruthy()
    expect(screen.queryByText('History update failed · Showing previous window')).toBeNull()
    // Without a block history the interval is Unknown and says why, instead of
    // claiming two Block Summaries are missing.
    const summary = screen.getByRole('group', { name: 'Node key summary' })
    const intervalTile = within(summary).getByText('Block interval', { exact: true }).closest('[data-slot="node-summary-tile"]')!
    expect(intervalTile.textContent).toContain('Unknown')
    expect(intervalTile.textContent).toContain('Block history unavailable')
    expect(screen.queryByText(/Node refresh failed/)).toBeNull()
  })

  it('names the Sync collection tile and keeps its definition one tap or key away', async () => {
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1': () => jsonResponse({
        nodeId: 'node-1', displayName: 'Validator A', networkKey: 'mainnet',
        health: 'healthy', healthReason: 'rpc reachable', currency: 'current',
        rpcState: 'ok', syncState: 'ok', consensusState: 'current', processState: 'running',
        currentHead: 123, historicalHighWatermark: 120, networkReferenceHead: 123,
        networkReferenceConfidence: 'high', resyncState: 'idle', resyncProgress: null,
        hostCpuPercent: 42.5, peers: { peerCount: 5, freshness: 'fresh', state: 'fresh' },
      }, 200),
      '/api/public/v1/nodes/node-1/history?limit=2': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1/metrics': () => jsonResponse({ error: { code: 'unavailable', message: 'failed' } }, 503),
    })
    vi.stubGlobal('EventSource', FakeEventSource)
    window.history.replaceState({}, '', '/nodes/node-1')
    render(<App />)
    await act(async () => {
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    const summary = await screen.findByRole('group', { name: 'Node key summary' })
    const tile = within(summary).getByText('Sync collection', { exact: true }).closest('[data-slot="node-summary-tile"]')! as HTMLElement
    // The value stays the collection state; it is never renamed Synced.
    expect(within(tile).getByText('Current', { exact: true })).toBeTruthy()
    expect(tile.textContent).not.toMatch(/Synced|not chain sync/)
    const hint = within(tile).getByRole('button', { name: 'About Sync collection' })
    expect(hint.getAttribute('aria-expanded')).toBe('false')
    // Keyboard: the button is focusable, opens with Enter/Space (a click), closes with Escape.
    hint.focus()
    fireEvent.click(hint)
    const dialog = screen.getByRole('dialog', { name: 'About Sync collection' })
    expect(dialog.textContent).toContain('not a chain-sync verdict')
    // Opening moves focus onto the definition the button controls, so it is announced.
    const definition = dialog.querySelector('[data-slot="info-hint-content"]')!
    expect(hint.getAttribute('aria-controls')).toBe(definition.id)
    await waitFor(() => expect(document.activeElement).toBe(definition))
    fireEvent.keyDown(document, { key: 'Escape' })
    expect(screen.queryByRole('dialog', { name: 'About Sync collection' })).toBeNull()
    expect(document.activeElement).toBe(hint)
    // Touch: a tap opens it, a press outside closes it.
    fireEvent.click(hint)
    expect(screen.getByRole('dialog', { name: 'About Sync collection' })).toBeTruthy()
    fireEvent.pointerDown(document.body)
    expect(screen.queryByRole('dialog', { name: 'About Sync collection' })).toBeNull()
    // Focus moving on closes it, so no stale surface lingers behind the reader.
    fireEvent.click(hint)
    expect(screen.getByRole('dialog', { name: 'About Sync collection' })).toBeTruthy()
    fireEvent.blur(hint, { relatedTarget: document.body })
    expect(screen.queryByRole('dialog', { name: 'About Sync collection' })).toBeNull()
  })

  it('keeps an Unknown Sync collection reason visible while the definition stays on demand', async () => {
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1': () => jsonResponse({
        nodeId: 'node-1', displayName: 'Validator A', networkKey: 'mainnet',
        health: 'healthy', healthReason: 'rpc reachable', currency: 'current', currencyAsOf: '2026-08-20T00:00:00Z',
        rpcState: 'ok', syncState: 'unknown', consensusState: 'current', processState: 'error',
        currentHead: 123, historicalHighWatermark: 120, networkReferenceHead: 123,
        networkReferenceConfidence: 'low', resyncState: 'idle', resyncProgress: null,
        peers: { peerCount: 5, freshness: 'fresh', state: 'fresh' },
      }, 200),
      '/api/public/v1/nodes/node-1/history?limit=2': () => jsonResponse([], 200),
      '/api/public/v1/nodes/node-1/metrics': () => jsonResponse({ error: { code: 'unavailable', message: 'failed' } }, 503),
    })
    vi.stubGlobal('EventSource', FakeEventSource)
    window.history.replaceState({}, '', '/nodes/node-1')
    render(<App />)
    await act(async () => {
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    const summary = await screen.findByRole('group', { name: 'Node key summary' })
    const tile = within(summary).getByText('Sync collection', { exact: true }).closest('[data-slot="node-summary-tile"]')! as HTMLElement
    expect(within(tile).getByText('Unknown', { exact: true })).toBeTruthy()
    // The actual condition stays on the card as visible text, not only in the hint.
    expect(within(tile).getByText('Observed Network Head confidence low')).toBeTruthy()
    expect(within(tile).getByRole('button', { name: 'About Sync collection' })).toBeTruthy()
    const process = screen.getByRole('region', { name: 'PlatON process' })
    expect(within(process).getByText('Error', { exact: true })).toBeTruthy()
  })

  it('shows Checking access… before authorization resolves and never renders a session flash', async () => {
    let resolveSession: ((value: Response) => void) | null = null
    const sessionGate = new Promise<Response>((resolve) => {
      resolveSession = resolve
    })
    mockFetch({ '/api/public/v1/session': () => sessionGate })

    render(<App />)
    await goToAdmin()
    expect(await screen.findByText(/Checking access/)).toBeTruthy()
    expect(screen.queryByRole('heading', { level: 1, name: 'Overview' })).toBeNull()

    resolveSession!(jsonResponse(OWNER_SESSION, 200))
    expect(await screen.findByRole('heading', { level: 1, name: 'Overview' })).toBeTruthy()
  })

  it('refetches Admin REST after an SSE invalidation without remounting the page', async () => {
    let overviewCalls = 0
    const fetchMock = mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/admin/v1/overview': () => {
        overviewCalls += 1
        return jsonResponse(
          {
            generatedAt: '2026-08-12T00:00:00Z',
            summary: {
              agents: { total: 1, online: 1, offline: 0, unknown: 0 },
              nodes: { total: 1, active: 1, healthy: 1, unhealthy: 0, unknown: 0, retired: 0, published: 1 },
        networks: { total: 1, with_identity_mismatch: 0 },
            },
            attention: [],
          },
          200,
        )
      },
      '/api/admin/v1/agents': () => jsonResponse([], 200),
    })
    vi.stubGlobal('EventSource', FakeEventSource)

    render(<App />)
    await goToAdmin()
    await screen.findByRole('heading', { level: 1, name: 'Overview' })
    await waitFor(() => expect(overviewCalls).toBe(1))
    const overviewRequest = fetchMock.mock.calls
      .map(([input]) => input)
      .find((input): input is Request => input instanceof Request && input.url.includes('/api/admin/v1/overview'))
    expect(overviewRequest?.headers.get('X-PlatPulse-Access-Generation')).toBe('1')

    await act(async () => {
      FakeEventSource.latest?.emit(
        'invalidation',
        JSON.stringify({ version: 1, eventId: 2, resource: 'node', revision: 2 }),
      )
      await Promise.resolve()
    })
    await waitFor(() => expect(overviewCalls).toBe(2))
    // The heading and page survive the refetch.
    expect(screen.getByRole('heading', { level: 1, name: 'Overview' })).toBeTruthy()
  })

  it('refetches authoritative Admin REST after SSE reconnect without clearing the page', async () => {
    let overviewCalls = 0
    const fetchMock = mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/admin/v1/overview': () => {
        overviewCalls += 1
        return jsonResponse({
          generated_at: '2026-08-12T00:00:00Z',
          summary: {
            agents: { total: 0, online: 0, offline: 0, unknown: 0 },
            nodes: { total: 0, active: 0, healthy: 0, unhealthy: 0, unknown: 0, retired: 0, published: 0 },
            networks: { total: 0, with_identity_mismatch: 0 },
          },
          attention: [],
        }, 200)
      },
      '/api/admin/v1/nodes': () => jsonResponse([], 200),
      '/api/admin/v1/agents': () => jsonResponse([], 200),
    })
    vi.stubGlobal('EventSource', FakeEventSource)
    render(<App />)
    await goToAdmin()
    await screen.findByRole('heading', { level: 1, name: 'Overview' })
    await waitFor(() => expect(overviewCalls).toBe(1))
    const stream = FakeEventSource.latest
    expect(stream).toBeTruthy()

    await act(async () => stream?.onopen?.())
    await act(async () => stream?.onerror?.())
    expect(await screen.findByText('Live updates paused')).toBeTruthy()
    await act(async () => stream?.onopen?.())
    await waitFor(() => expect(overviewCalls).toBe(2))
    expect(screen.getByRole('heading', { level: 1, name: 'Overview' })).toBeTruthy()
    expect(fetchMock).toHaveBeenCalled()
  })

  it('refetches Network Registry surfaces and Overview after a Network invalidation', async () => {
    let overviewCalls = 0
    let networkCalls = 0
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/admin/v1/overview': () => {
        overviewCalls += 1
        return jsonResponse(
          {
            generated_at: '2026-08-12T00:00:00Z',
            summary: {
              agents: { total: 0, online: 0, offline: 0, unknown: 0 },
              nodes: { total: 0, active: 0, healthy: 0, unhealthy: 0, unknown: 0, retired: 0, published: 0 },
              networks: { total: 0, with_identity_mismatch: 0 },
            },
            attention: [],
          },
          200,
        )
      },
      '/api/admin/v1/nodes': () => jsonResponse([], 200),
      '/api/admin/v1/agents': () => jsonResponse([], 200),
      '/api/admin/v1/networks': () => {
        networkCalls += 1
        return jsonResponse([], 200)
      },
    })
    vi.stubGlobal('EventSource', FakeEventSource)

    render(<App />)
    await goToAdmin()
    await screen.findByRole('heading', { level: 1, name: 'Overview' })
    await waitFor(() => expect(overviewCalls).toBe(1))

    await act(async () => {
      window.history.pushState({}, '', '/admin/networks')
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    await screen.findByRole('heading', { level: 1, name: 'Networks' })
    await waitFor(() => expect(networkCalls).toBe(1))

    await act(async () => {
      FakeEventSource.latest?.emit(
        'invalidation',
        JSON.stringify({
          version: 1,
          eventId: 3,
          resource: 'network',
          resourceId: 'platon-mainnet',
          revision: 3,
        }),
      )
      await Promise.resolve()
    })
    await waitFor(() => expect(networkCalls).toBe(2))

    await goToAdmin()
    await screen.findByRole('heading', { level: 1, name: 'Overview' })
    await waitFor(() => expect(overviewCalls).toBe(2))
  })

  it('treats an SSE access reset as a session loss without leaking Admin data', async () => {
    let sessionActive = true
    const fetchMock = vi.fn((input: RequestInfo | URL) => {
      const url = String(input instanceof Request ? input.url : input).replace(TEST_ORIGIN, '')
      if (url === '/api/public/v1/session') {
        return Promise.resolve(
          sessionActive ? jsonResponse(OWNER_SESSION, 200) : errorBody('auth_required'),
        )
      }
      if (url === '/api/admin/v1/overview') {
        return Promise.resolve(
          jsonResponse(
            {
              generatedAt: '2026-08-12T00:00:00Z',
              summary: {
                agents: { total: 1, online: 1, offline: 0, unknown: 0 },
                nodes: { total: 1, active: 1, healthy: 1, unhealthy: 0, unknown: 0, retired: 0, published: 1 },
        networks: { total: 1, with_identity_mismatch: 0 },
              },
              attention: [],
            },
            200,
          ),
        )
      }
      if (url === '/api/admin/v1/agents') return Promise.resolve(jsonResponse([], 200))
      return Promise.resolve(jsonResponse({ error: { code: 'not_found' } }, 404))
    })
    vi.stubGlobal('fetch', fetchMock)
    vi.stubGlobal('EventSource', FakeEventSource)

    render(<App />)
    await goToAdmin()
    await screen.findByRole('heading', { level: 1, name: 'Overview' })

    sessionActive = false
    await act(async () => {
      FakeEventSource.latest?.emit('reset', JSON.stringify({ reset: true }))
      await Promise.resolve()
    })

    await screen.findByRole('heading', { level: 1, name: 'Sign in to PlatPulse' }, { timeout: 3000 })
    expect(screen.getByText(/expired or was revoked/)).toBeTruthy()
    expect(screen.queryByRole('heading', { level: 1, name: 'Overview' })).toBeNull()
  })

  it('refetches Admin REST for a reset on the invalidation stream without re-checking access', async () => {
    let overviewCalls = 0
    let sessionCalls = 0
    mockFetch({
      '/api/public/v1/session': () => {
        sessionCalls += 1
        return jsonResponse(OWNER_SESSION, 200)
      },
      '/api/admin/v1/overview': () => {
        overviewCalls += 1
        return jsonResponse({
          generated_at: '2026-08-12T00:00:00Z',
          summary: {
            agents: { total: 0, online: 0, offline: 0, unknown: 0 },
            nodes: { total: 0, active: 0, healthy: 0, unhealthy: 0, unknown: 0, retired: 0, published: 0 },
            networks: { total: 0, with_identity_mismatch: 0 },
          },
          attention: [],
        }, 200)
      },
      '/api/admin/v1/nodes': () => jsonResponse([], 200),
      '/api/admin/v1/agents': () => jsonResponse([], 200),
    })
    vi.stubGlobal('EventSource', FakeEventSource)
    render(<App />)
    await goToAdmin()
    await screen.findByRole('heading', { level: 1, name: 'Overview' })
    await waitFor(() => expect(overviewCalls).toBe(1))
    const sessionsBefore = sessionCalls

    await act(async () => {
      FakeEventSource.latest?.emit(
        'invalidation',
        JSON.stringify({ version: 1, eventId: 3, resource: 'collection', reset: true }),
      )
      await Promise.resolve()
    })

    await waitFor(() => expect(overviewCalls).toBe(2))
    expect(sessionCalls).toBe(sessionsBefore)
    expect(screen.getByRole('heading', { level: 1, name: 'Overview' })).toBeTruthy()
  })

  it('keeps Home reading through an unanswered access reset and resumes when the Server answers', async () => {
    const unavailable = () =>
      new Response('<html><body>502 Bad Gateway</body></html>', {
        status: 502,
        headers: { 'Content-Type': 'text/html' },
      })
    let answering = true
    mockFetch({
      '/api/public/v1/session': () =>
        answering ? jsonResponse(OWNER_SESSION, 200) : unavailable(),
      '/api/public/v1/access': () =>
        answering
          ? jsonResponse({ mode: 'private', authorizationGeneration: 0 }, 200)
          : unavailable(),
      '/api/public/v1/networks': () => jsonResponse([], 200),
      '/api/public/v1/reward-wallet': () =>
        answering
          ? jsonResponse(
              {
                address: 'lat1wallet',
                unit: 'LAT',
                state: 'current',
                lastGoodAt: '2026-08-12T00:00:00Z',
                lastAttemptAt: '2026-08-12T00:00:00Z',
              },
              200,
            )
          : unavailable(),
    })
    vi.stubGlobal('EventSource', FakeEventSource)

    render(<App />)
    await act(async () => {
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    await screen.findByRole('region', { name: 'Home' })
    await waitFor(() => expect(FakeEventSource.latest).toBeTruthy())

    answering = false
    await act(async () => {
      FakeEventSource.latest?.emit(
        'invalidation',
        JSON.stringify({ version: 1, eventId: 0, resource: 'collection', reset: true }),
      )
      await Promise.resolve()
    })

    // Neither the probe nor the access settings answered: Home must not park
    // on its placeholder for a Server that confirmed nothing, must keep the
    // reader's access, and must say the Server is unavailable (#267).
    expect(
      await screen.findByText('The Server cannot confirm your Session right now. Retrying automatically.'),
    ).toBeTruthy()
    expect(screen.queryByText('Revalidating Home access…')).toBeNull()
    expect(screen.getByRole('region', { name: 'Home' })).toBeTruthy()
    expect(screen.queryByRole('heading', { level: 1, name: 'Sign in to PlatPulse' })).toBeNull()

    // The Server answers again: the notice ends on its own, with nobody
    // touching the page.
    answering = true
    await waitFor(
      () =>
        expect(
          screen.queryByText('The Server cannot confirm your Session right now. Retrying automatically.'),
        ).toBeNull(),
      { timeout: 5000 },
    )
  })

  it('never flashes a previous session Admin cache after re-login', async () => {
    let session: unknown = OWNER_SESSION
    const pendingOverview: Array<{ resolve: (value: Response) => void; slot: 1 | 2 }> = []
    let overviewCalls = 0
    const attention = (label: string, message: string) => [
      {
        id: `node_unhealthy:node:${label}`,
        kind: 'node_unhealthy',
        severity: 'critical',
        subject_kind: 'node',
        subject_id: label,
        subject_label: label,
        message,
        observed_at: '2026-08-12T00:00:00Z',
      },
    ]
    const firstOverview = {
      generated_at: '2026-08-12T00:00:00Z',
      summary: {
        agents: { total: 1, online: 1, offline: 0, unknown: 0 },
        nodes: { total: 1, active: 1, healthy: 1, unhealthy: 0, unknown: 0, retired: 0, published: 1 },
        networks: { total: 1, with_identity_mismatch: 0 },
      },
      attention: attention('Node X', 'RPC collection failed'),
    }
    const secondOverview = {
      ...firstOverview,
      attention: attention('Node Y', 'sync collection failed'),
    }
    const fetchMock = vi.fn((input: RequestInfo | URL) => {
      const url = String(input instanceof Request ? input.url : input).replace(TEST_ORIGIN, '')
      if (url === '/api/public/v1/session') {
        return Promise.resolve(session ? jsonResponse(session, 200) : errorBody('auth_required'))
      }
      if (url === '/api/public/v1/login') {
        session = {
          ...OWNER_SESSION,
          session: { ...OWNER_SESSION.session, userId: 'u9', username: 'admin-b' },
        }
        return Promise.resolve(jsonResponse(session, 200))
      }
      if (url === '/api/admin/v1/overview') {
        overviewCalls += 1
        // Hold the fetch so the test can prove the panel starts from a clean
        // slate while the REST refetch is still in flight.
        return new Promise((resolve) => {
          pendingOverview.push({ resolve, slot: overviewCalls === 1 ? 1 : 2 })
        })
      }
      if (url === '/api/admin/v1/agents') return Promise.resolve(jsonResponse([], 200))
      return Promise.resolve(jsonResponse({ error: { code: 'not_found' } }, 404))
    })
    vi.stubGlobal('fetch', fetchMock)
    vi.stubGlobal('EventSource', FakeEventSource)

    render(<App />)
    await goToAdmin()
    await waitFor(() => expect(overviewCalls).toBe(1))
    // While the first fetch is held, the panel must show Starting, not a
    // previous session's data.
    expect(screen.getByText('Checking the Server for attention…')).toBeTruthy()
    pendingOverview.find((entry) => entry.slot === 1)?.resolve(jsonResponse(firstOverview, 200))
    await screen.findByText('Node X')

    // Session A is revoked while the Admin surface is open.
    session = null
    await act(async () => {
      FakeEventSource.latest?.emit(
        'reset',
        JSON.stringify({ version: 1, eventId: 0, resource: 'collection', reset: true }),
      )
      await Promise.resolve()
    })
    await screen.findByRole('heading', { level: 1, name: 'Sign in to PlatPulse' })
    expect(screen.queryByText('Node X')).toBeNull()

    // A different Owner signs in and re-enters Admin while the new REST
    // refetch is deliberately slow: neither the old session's data nor the
    // new payload may appear before the refetch completes.
    fireEvent.change(screen.getByLabelText('Username'), { target: { value: 'admin-b' } })
    fireEvent.change(screen.getByLabelText('Password'), { target: { value: 'pw' } })
    fireEvent.click(screen.getByRole('button', { name: 'Sign in' }))
    await waitFor(() =>
      expect(screen.getByRole('region', { name: 'Home' })).toBeTruthy(),
    )
    await goToAdmin()
    await waitFor(() => expect(overviewCalls).toBe(2))
    expect(screen.queryByText('Node X')).toBeNull()
    expect(screen.queryByText('Node Y')).toBeNull()

    pendingOverview.find((entry) => entry.slot === 2)?.resolve(jsonResponse(secondOverview, 200))
    expect(await screen.findByText('Node Y')).toBeTruthy()
    expect(screen.queryByText('Node X')).toBeNull()
  })

  it('refuses the Admin shell for a Viewer without rendering Admin data', async () => {
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(VIEWER_SESSION, 200),
      '/api/admin/v1/overview': () =>
        jsonResponse({ error: { code: 'owner_required' } }, 403),
    })

    render(<App />)
    // Settle the shared router at Home first (the Viewer session renders the
    // Home shell from any starting route), then navigate to the Admin route.
    await act(async () => {
      window.history.pushState({}, '', '/')
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    await screen.findByRole('region', { name: 'Home' })
    await goToAdmin()
    expect(
      await screen.findByRole('heading', { level: 1, name: 'Owner access required' }),
    ).toBeTruthy()
    expect(screen.getByRole('link', { name: 'Return to Home' }).getAttribute('href')).toBe('/')
    expect(screen.getByRole('link', { name: 'Sign in as Owner' }).getAttribute('href')).toBe('/login')
    expect(screen.queryByRole('heading', { level: 1, name: 'Overview' })).toBeNull()
    expect(screen.queryByText('Attention queue')).toBeNull()
  })

  it('keeps keyboard submission working on the login form', async () => {
    mockFetch({
      '/api/public/v1/session': () => errorBody('auth_required'),
      '/api/public/v1/access': () => jsonResponse({ mode: 'private', authorizationGeneration: 0 }, 200),
      '/api/public/v1/login': () => jsonResponse(OWNER_SESSION, 200),
    })

    render(<App />)
    // Settle the shared router at Home/root first: earlier tests left the
    // router on /admin, and an anonymous Guest there now gets the stable
    // Owner-required panel instead of a redirect (design §10.2).
    await act(async () => {
      window.history.pushState({}, '', '/')
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
    await screen.findByRole('heading', { level: 1, name: 'Sign in to PlatPulse' })
    fireEvent.change(screen.getByLabelText('Username'), { target: { value: 'admin' } })
    fireEvent.change(screen.getByLabelText('Password'), { target: { value: 'correct horse battery' } })
    const form = screen.getByLabelText('Password').closest('form')
    expect(form).toBeTruthy()
    fireEvent.submit(form!)
    await waitFor(() =>
      expect(screen.getByRole('region', { name: 'Home' })).toBeTruthy(),
    )
  })
})

describe('Admin MVP route inventory (issue #92)', () => {
  /** Navigate the shared in-memory router the way browser history does. */
  async function renderAt(path: string) {
    await act(async () => {
      window.history.pushState({}, '', path)
      window.dispatchEvent(new PopStateEvent('popstate'))
      await Promise.resolve()
    })
  }

  // Complete MVP Admin inventory (issues #92, #111, #203, #204, #205, #206,
  // #209, #218):
  // Overview, Agents, Agent Detail, Nodes, Node Detail, Networks, Network
  // Detail, Validators, Validator Detail, Operations, Operation Detail,
  // Doctor, Retention, Backups, Backup Artifact
  // Detail, Settings, Incidents,
  // Incident Detail, Alert Rules, Alert Rule Detail, Silences, Maintenance
  // Windows, Notification Overview, Events, Event Detail, Deliveries,
  // Delivery Detail, Channels, Sessions and Audit.
  // Each route renders its own
  // page shell under the Owner gate; the Server REST mock answers 404s so the
  // pages' headings are asserted without seeding page data. The two detail
  // routes therefore assert the parent noun only: an unknown id legitimately
  // resolves to the not-found heading, which names the same page group.
  const MVP_ROUTES: Array<[path: string, heading: RegExp]> = [
    ['/admin', /Overview/],
    ['/admin/agents', /Agents/],
    ['/admin/agents/agent-1', /Agent agent-1/],
    ['/admin/nodes', /Nodes/],
    ['/admin/nodes/node-1', /node-1/],
    ['/admin/networks', /Networks/],
    ['/admin/networks/mainnet', /mainnet/],
    ['/admin/networks/no-such-network', /Network unavailable/],
    ['/admin/validators', /Validators/],
    ['/admin/validators/no-such-validator', /Validator unavailable/],
    ['/admin/operations', /Operations/],
    ['/admin/operations/op-1', /Operation/],
    ['/admin/doctor', /Doctor/],
    ['/admin/retention', /Retention/],
    ['/admin/backups', /Backups/],
    ['/admin/backups/artifact-1', /Backup artifact not found/],
    ['/admin/settings', /Settings/],
    ['/admin/alerts/incidents', /Incidents/],
    ['/admin/alerts/incidents/i-1', /Incident/],
    ['/admin/alerts/rules', /Alert Rules/],
    ['/admin/alerts/rules/node.rpc_unreachable', /Alert Rule/],
    ['/admin/alerts/silences', /Silences/],
    ['/admin/alerts/maintenance', /Maintenance/],
    ['/admin/notifications', /Notifications/],
    ['/admin/notifications/events', /Notification Events/],
    ['/admin/notifications/events/event-1', /Notification Event/],
    ['/admin/notifications/deliveries', /Notification Deliveries/],
    ['/admin/notifications/deliveries/delivery-1', /Notification Delivery/],
    ['/admin/notifications/channels', /Notification Channels/],
    ['/admin/access/sessions', /Sessions/],
    ['/admin/access/audit', /Audit log/],
  ]

  // Rendering 30 Admin routes one after another is an integration-scale walk,
  // not a single page's unit test: it needs room on a loaded CI runner.
  it('reaches every MVP Admin page through the production router', { timeout: 30_000 }, async () => {
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/admin/v1/access-mode': () =>
        jsonResponse({ mode: 'private', authorizationGeneration: 0 }, 200),
    })
    render(<App />)
    await renderAt('/')
    await screen.findByRole('region', { name: 'Home' })
    await renderAt('/admin')
    await screen.findByRole('heading', { level: 1, name: 'Overview' })

    for (const [path, heading] of MVP_ROUTES) {
      await renderAt(path)
      await screen.findByRole('heading', { level: 1, name: heading })

      // Every retained Admin route shares the same accessible shell. Parent
      // collection links stay current on detail routes so navigation remains
      // oriented without coupling this contract to CSS classes.
      expect(screen.getByRole('main')).toBeTruthy()
      const adminNav = screen.getByRole('navigation', { name: 'Admin' })
      expect(within(adminNav).getAllByRole('link')).toHaveLength(17)
      const activeHref = path.startsWith('/admin/operations')
        ? '/admin/operations'
        : path.startsWith('/admin/doctor')
          ? '/admin/doctor'
          : path.startsWith('/admin/retention')
            ? '/admin/retention'
            : path.startsWith('/admin/backups')
            ? '/admin/backups'
            : path.startsWith('/admin/notifications')
        ? '/admin/notifications'
        : path.startsWith('/admin/agents')
        ? '/admin/agents'
        : path.startsWith('/admin/nodes')
          ? '/admin/nodes'
          : path.startsWith('/admin/networks')
            ? '/admin/networks'
            : path.startsWith('/admin/validators')
              ? '/admin/validators'
              : path.startsWith('/admin/alerts/rules')
                ? '/admin/alerts/rules'
              : path.startsWith('/admin/alerts/incidents')
                ? '/admin/alerts/incidents'
                : path.startsWith('/admin/alerts/silences')
                  ? '/admin/alerts/silences'
                  : path.startsWith('/admin/alerts/maintenance')
                    ? '/admin/alerts/maintenance'
                    : path.startsWith('/admin/access/sessions')
                  ? '/admin/access/sessions'
                  : path.startsWith('/admin/access/audit')
                    ? '/admin/access/audit'
                    : path === '/admin/settings'
                      ? '/admin/settings'
                      : '/admin'
      const activeLabel = {
        '/admin': 'Overview',
        '/admin/agents': 'Agents',
        '/admin/nodes': 'Nodes',
        '/admin/networks': 'Networks',
        '/admin/validators': 'Validators',
        '/admin/operations': 'Tasks',
        '/admin/doctor': 'Doctor',
        '/admin/retention': 'Retention',
        '/admin/backups': 'Backups',
        '/admin/settings': 'Settings',
        '/admin/alerts/rules': 'Rules',
        '/admin/alerts/incidents': 'Incidents',
        '/admin/alerts/silences': 'Silences',
        '/admin/alerts/maintenance': 'Maintenance',
        '/admin/notifications': 'Notifications',
        '/admin/access/sessions': 'Sessions',
        '/admin/access/audit': 'Audit',
      }[activeHref]
      expect(within(adminNav).getByRole('link', { name: activeLabel }).getAttribute('aria-current')).toBe(
        'page',
      )
    }
  })

  // Removed legacy/deferred routes (issue #92): People, the bare Alerts landing, Delivery/Channel,
  // Data/Retention, Backup/Restore, Node Transfer,
  // Node Visibility and Agent Enrollment/Recovery/Rotation. Direct
  // navigation must land on the safe Admin fallback — never on a legacy
  // page. `/admin/agents/enroll` is covered separately: it matches the
  // generic `agents/:agentId` detail route and resolves to the normal
  // unknown-Agent outcome instead of the removed enrollment page.
  const REMOVED_ROUTES: Array<[path: string, legacyHeading: RegExp]> = [
    ['/admin/history-window', /History Window/],
    ['/admin/site-access', /Site Access/],
    ['/admin/access/people', /People/],
    ['/admin/alerts', /Alerts/],
    ['/admin/alerts/deliveries', /Deliveries/],
    ['/admin/alerts/deliveries/d-1', /Deliveries/],
    ['/admin/alerts/channels', /Channels/],
    ['/admin/alerts/channels/c-1', /Channels/],
    ['/admin/data', /Data/],
    ['/admin/data/retention', /Retention/],
    ['/admin/data/retention/edit', /Retention/],
    ['/admin/data/backups', /Backups/],
    ['/admin/data/backups/create', /Backups/],
    ['/admin/data/backups/b-1', /Backups/],
    ['/admin/data/restore', /Restore/],
    ['/admin/data/doctor', /Doctor/],
    ['/admin/nodes/node-1/visibility', /Node visibility/],
    ['/admin/nodes/node-1/transfer', /Transfer Node ownership/],
    ['/admin/agents/agent-1/recover', /Recover Agent/],
    ['/admin/agents/agent-1/rotate', /Rotate credential/],
  ]

  it('resolves every removed legacy or deferred Admin route to the safe fallback', async () => {
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
    })
    render(<App />)
    await renderAt('/')
    await screen.findByRole('region', { name: 'Home' })
    await renderAt('/admin')
    await screen.findByRole('heading', { level: 1, name: 'Overview' })

    for (const [path, legacyHeading] of REMOVED_ROUTES) {
      await renderAt(path)
      await screen.findByRole('heading', { level: 1, name: 'Section not found' })
      expect(screen.queryByRole('heading', { level: 1, name: legacyHeading })).toBeNull()
    }

    // `/admin/agents/enroll` is the Add Agent workflow, not an Agent Detail
    // lookup for the literal id `enroll`.
    await renderAt('/admin/agents/enroll')
    await screen.findByRole('heading', { level: 1, name: 'Enroll a new Agent' })
  })

  it('exposes only the MVP page groups through Admin navigation', async () => {
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
    })
    render(<App />)
    await renderAt('/')
    await screen.findByRole('region', { name: 'Home' })
    await renderAt('/admin')
    await screen.findByRole('heading', { level: 1, name: 'Overview' })

    const adminNav = screen.getByRole('navigation', { name: 'Admin' })
    // Each retained page group carries one decorative leading SVG icon. The glyph
    // is aria-hidden, so the accessible name stays the page-group label while
    // the visible icon leads the text (webui.md §10.1).
    const expectedLinks = [
      { name: 'Overview', href: '/admin', glyph: 'LayoutDashboard' },
      { name: 'Agents', href: '/admin/agents', glyph: 'Cpu' },
      { name: 'Nodes', href: '/admin/nodes', glyph: 'Server' },
      { name: 'Networks', href: '/admin/networks', glyph: 'Network' },
      { name: 'Validators', href: '/admin/validators', glyph: 'BadgeCheck' },
      { name: 'Tasks', href: '/admin/operations', glyph: 'ClipboardList' },
      { name: 'Doctor', href: '/admin/doctor', glyph: 'Stethoscope' },
      { name: 'Retention', href: '/admin/retention', glyph: 'Hourglass' },
      { name: 'Backups', href: '/admin/backups', glyph: 'Archive' },
      { name: 'Settings', href: '/admin/settings', glyph: 'Settings' },
      { name: 'Incidents', href: '/admin/alerts/incidents', glyph: 'TriangleAlert' },
      { name: 'Rules', href: '/admin/alerts/rules', glyph: 'SlidersHorizontal' },
      { name: 'Silences', href: '/admin/alerts/silences', glyph: 'BellOff' },
      { name: 'Maintenance', href: '/admin/alerts/maintenance', glyph: 'CalendarClock' },
      { name: 'Notifications', href: '/admin/notifications', glyph: 'BellRing' },
      { name: 'Sessions', href: '/admin/access/sessions', glyph: 'PanelsTopLeft' },
      { name: 'Audit', href: '/admin/access/audit', glyph: 'ListChecks' },
    ]
    expect(within(adminNav).getAllByRole('link')).toHaveLength(expectedLinks.length)
    for (const { name, href, glyph } of expectedLinks) {
      const link = within(adminNav).getByRole('link', { name })
      expect(link.getAttribute('href')).toBe(href)
      expect(link.textContent?.trim()).toBe(name)
      const icon = link.querySelector('[data-slot="admin-nav-icon"]')
      expect(icon?.getAttribute('aria-hidden')).toBe('true')
      expect(icon?.querySelector('svg')?.getAttribute('data-icon')).toBe(glyph)
    }
    // Backups stopped being removed in issue #209, Retention in issue #210, and
    // Validators in issue #218: all three are routed Owner page groups now. The
    // legacy /admin/data/retention paths stay removed and resolve to the fallback.
    for (const removed of ['History Window', 'Site Access', 'People', 'Deliveries', 'Channels', 'Data', 'Restore', 'Enroll', 'Recover', 'Rotate']) {
      expect(
        Array.from(adminNav.querySelectorAll('a')).some((element) =>
          element.textContent?.includes(removed),
        ),
        'removed page ' + removed + ' must not be linked from Admin navigation',
      ).toBe(false)
    }
  })
})

describe('Theme lifecycle (issue #146)', () => {
  const THEME_KEY = 'platpulse.themeMode'
  let system: { matches: boolean; listeners: Set<() => void> }
  let storage: Storage

  /** jsdom in this setup has no localStorage; install a controllable one. */
  function installLocalStorage() {
    const map = new Map<string, string>()
    const fake = {
      get length() {
        return map.size
      },
      clear: () => map.clear(),
      getItem: (key: string) => (map.has(key) ? map.get(key)! : null),
      key: (index: number) => Array.from(map.keys())[index] ?? null,
      removeItem: (key: string) => {
        map.delete(key)
      },
      setItem: (key: string, value: string) => {
        map.set(key, value)
      },
    }
    Object.defineProperty(window, 'localStorage', { value: fake, configurable: true, writable: true })
    return fake as Storage
  }

  function installSystemTheme(initialDark: boolean) {
    system = { matches: initialDark, listeners: new Set() }
    vi.stubGlobal(
      'matchMedia',
      vi.fn(() => ({
        matches: system.matches,
        media: '(prefers-color-scheme: dark)',
        onchange: null,
        addEventListener: (_type: string, listener: () => void) => system.listeners.add(listener),
        removeEventListener: (_type: string, listener: () => void) => system.listeners.delete(listener),
        addListener: (listener: () => void) => system.listeners.add(listener),
        removeListener: (listener: () => void) => system.listeners.delete(listener),
        dispatchEvent: () => true,
      })),
    )
  }

  function changeSystemTheme(dark: boolean) {
    system.matches = dark
    for (const listener of [...system.listeners]) (listener as (e?: { matches: boolean }) => void)({ matches: dark })
  }

  function themeButton() {
    return screen.getByRole('button', { name: /^Theme: / })
  }

  async function renderLogin() {
    mockFetch({ '/api/public/v1/session': () => errorBody('auth_required') })
    render(<App />)
    await screen.findByRole('heading', { level: 1, name: 'Sign in to PlatPulse' })
  }

  beforeEach(() => {
    storage = installLocalStorage()
    // The Site Access cache lives at module scope; force the deterministic
    // private baseline so an unauthenticated render always reaches Login.
    applySiteAccessSettings({ mode: 'private', authorizationGeneration: 0 })
    // The router is created once at module scope; sync it back to Home so a
    // previous test's Admin route cannot leak into this one.
    act(() => {
      window.history.replaceState({}, '', '/')
      window.dispatchEvent(new PopStateEvent('popstate'))
    })
    document.documentElement.classList.remove('dark')
    document.documentElement.removeAttribute('data-theme-mode')
    document.documentElement.style.colorScheme = ''
    installSystemTheme(false)
  })

  it('shows the Login brand header without authenticated controls', async () => {
    await renderLogin()
    const header = screen.getByRole('banner')
    const brand = screen.getByRole('link', { name: 'PlatPulse' })
    expect(header.contains(brand)).toBe(true)
    expect(brand.getAttribute('href')).toBe('/')
    expect(brand.querySelector('img')?.getAttribute('src')).toContain('platpulse-mark')
    expect(brand.querySelector('img')?.getAttribute('alt')).toBe('')
    expect(header.contains(themeButton())).toBe(true)
    expect(screen.queryByRole('link', { name: /^Admin$/ })).toBeNull()
    expect(screen.getAllByRole('main')).toHaveLength(1)
  })

  it('cycles Auto → Light → Dark → Auto, paints the document, and persists', async () => {
    await renderLogin()
    expect(themeButton().getAttribute('aria-label')).toBe('Theme: Auto. Switch to Light')
    expect(document.documentElement.classList.contains('dark')).toBe(false)
    expect(document.documentElement.style.colorScheme).toBe('light')

    fireEvent.click(themeButton())
    expect(themeButton().getAttribute('aria-label')).toBe('Theme: Light. Switch to Dark')
    expect(storage.getItem(THEME_KEY)).toBe('light')

    fireEvent.click(themeButton())
    expect(themeButton().getAttribute('aria-label')).toBe('Theme: Dark. Switch to Auto')
    expect(document.documentElement.classList.contains('dark')).toBe(true)
    expect(document.documentElement.style.colorScheme).toBe('dark')
    expect(storage.getItem(THEME_KEY)).toBe('dark')

    fireEvent.click(themeButton())
    expect(themeButton().getAttribute('aria-label')).toBe('Theme: Auto. Switch to Light')
    expect(storage.getItem(THEME_KEY)).toBe('auto')
  })

  it('follows system changes in Auto and never overrides an explicit choice', async () => {
    await renderLogin()
    expect(document.documentElement.classList.contains('dark')).toBe(false)

    await act(async () => changeSystemTheme(true))
    expect(document.documentElement.classList.contains('dark')).toBe(true)

    await act(async () => changeSystemTheme(false))
    expect(document.documentElement.classList.contains('dark')).toBe(false)

    // An explicit Light choice ignores later system changes.
    fireEvent.click(themeButton())
    await act(async () => changeSystemTheme(true))
    expect(themeButton().getAttribute('aria-label')).toBe('Theme: Light. Switch to Dark')
    expect(document.documentElement.classList.contains('dark')).toBe(false)
  })

  it('defaults an invalid preference to Auto and still switches with unavailable storage', async () => {
    storage.setItem(THEME_KEY, 'sepia')
    await renderLogin()
    expect(themeButton().getAttribute('aria-label')).toBe('Theme: Auto. Switch to Light')

    const blocked = () => {
      throw new Error('storage blocked')
    }
    storage.getItem = blocked
    storage.setItem = blocked
    fireEvent.click(themeButton())
    expect(themeButton().getAttribute('aria-label')).toBe('Theme: Light. Switch to Dark')
    fireEvent.click(themeButton())
    expect(document.documentElement.classList.contains('dark')).toBe(true)
  })

  it('keeps the resolved theme across Home and Admin navigation', async () => {
    mockFetch({
      '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
      '/api/public/v1/networks': () => jsonResponse([], 200),
    })
    render(<App />)
    await screen.findByRole('region', { name: 'Home' })
    fireEvent.click(themeButton())
    fireEvent.click(themeButton())
    expect(document.documentElement.classList.contains('dark')).toBe(true)

    await goToAdmin()
    await screen.findByRole('heading', { level: 1, name: 'Overview' })
    expect(document.documentElement.classList.contains('dark')).toBe(true)
    expect(themeButton().getAttribute('aria-label')).toBe('Theme: Dark. Switch to Auto')
  })

  describe('Admin dual theme (issue #148)', () => {
    /** Every retained Admin route and the page heading that proves it rendered
     *  without depending on any route-specific fixture. */
    const ADMIN_ROUTES: Array<{ path: string; heading: string }> = [
      { path: '/admin', heading: 'Overview' },
      { path: '/admin/agents', heading: 'Agents' },
      { path: '/admin/nodes', heading: 'Nodes' },
      { path: '/admin/networks', heading: 'Networks' },
      { path: '/admin/settings', heading: 'Settings' },
      { path: '/admin/access/sessions', heading: 'Sessions' },
      { path: '/admin/access/audit', heading: 'Audit log' },
    ]

    async function navigateTo(path: string) {
      await act(async () => {
        window.history.pushState({}, '', path)
        window.dispatchEvent(new PopStateEvent('popstate'))
        await Promise.resolve()
      })
    }

    /** Sign in as Owner, resolve Dark through the production control, and
     *  land on the Admin Overview. */
    async function renderAdminInDark() {
      mockFetch({
        '/api/public/v1/session': () => jsonResponse(OWNER_SESSION, 200),
        '/api/public/v1/networks': () => jsonResponse([], 200),
      })
      render(<App />)
      await screen.findByRole('region', { name: 'Home' })
      fireEvent.click(themeButton())
      fireEvent.click(themeButton())
      expect(document.documentElement.classList.contains('dark')).toBe(true)
      await goToAdmin()
      await screen.findByRole('heading', { level: 1, name: 'Overview' })
    }

    it('keeps every retained Admin route on the resolved theme without the public decoration', async () => {
      await renderAdminInDark()

      // The workbench is quiet and undecorated: the Admin shell owns its own
      // navigation, and the public background grid/Home region never leak in.
      expect(document.querySelector('.background-decoration')).toBeNull()
      expect(screen.getByRole('navigation', { name: 'Admin' })).toBeTruthy()
      expect(screen.queryByRole('region', { name: 'Home' })).toBeNull()

      for (const route of ADMIN_ROUTES) {
        await navigateTo(route.path)
        expect(
          await screen.findByRole('heading', { level: 1, name: route.heading }),
        ).toBeTruthy()
        expect(
          document.documentElement.classList.contains('dark'),
          route.path + ' stays on the resolved theme',
        ).toBe(true)
        expect(document.querySelector('.background-decoration'), route.path).toBeNull()
        expect(document.querySelector('[data-slot="admin-shell"]'), route.path).not.toBeNull()
      }

      // One click from Dark reaches Auto, which resolves Light under the test
      // system preference; a second click selects explicit Light. The retained
      // route stays mounted and the workbench keeps no public grid.
      fireEvent.click(themeButton())
      expect(themeButton().getAttribute('aria-label')).toBe('Theme: Auto. Switch to Light')
      expect(document.documentElement.classList.contains('dark')).toBe(false)
      fireEvent.click(themeButton())
      expect(themeButton().getAttribute('aria-label')).toBe('Theme: Light. Switch to Dark')
      expect(document.documentElement.classList.contains('dark')).toBe(false)
      expect(screen.getByRole('heading', { level: 1, name: 'Audit log' })).toBeTruthy()
    })

    it('keeps the Owner-only boundary and Home isolation on the resolved theme', async () => {
      // A Viewer resolves the same theme but never enters the Admin shell.
      mockFetch({
        '/api/public/v1/session': () => jsonResponse(VIEWER_SESSION, 200),
        '/api/public/v1/networks': () => jsonResponse([], 200),
      })
      render(<App />)
      await screen.findByRole('region', { name: 'Home' })
      fireEvent.click(themeButton())
      fireEvent.click(themeButton())
      expect(document.documentElement.classList.contains('dark')).toBe(true)

      await goToAdmin()
      expect(
        await screen.findByRole('heading', { level: 1, name: 'Owner access required' }),
      ).toBeTruthy()
      expect(document.querySelector('[data-slot="admin-shell"]')).toBeNull()

      // Home keeps its single Admin entry link and never adopts the Admin nav.
      await navigateTo('/')
      await screen.findByRole('region', { name: 'Home' })
      expect(screen.queryByRole('link', { name: 'Admin' })).toBeNull()
      expect(screen.queryByRole('navigation', { name: 'Admin' })).toBeNull()
      expect(document.documentElement.classList.contains('dark')).toBe(true)
    })
  })
})
