import { cleanup, render, within } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { afterEach, describe, expect, it } from 'vitest'
import type { PublicNetwork, PublicNode } from '../api/generated'
import { homeReturnState } from '../homeReturn'
import { HomeNodeList } from './HomeNodeList'

afterEach(cleanup)

const network: PublicNetwork = {
  networkKey: 'mainnet',
  displayName: 'PlatON Mainnet',
  geo: { state: 'disabled', scope: 'unavailable' },
  peers: { state: 'unsupported', freshness: 'unknown' },
  validators: [],
  validatorSummary: {
    blocks: { knownSum: '100', expectedCount: 1, valuedCount: 1, staleCount: 0, state: 'complete' },
    rewards: { knownSum: '10', expectedCount: 1, valuedCount: 1, staleCount: 0, state: 'complete' },
    eligibleValidatorCount: 1,
    linkedNodeCount: 1,
    unlinkedNodeCount: 1,
  },
  nodes: [],
}

const baseNode: PublicNode = {
  nodeId: 'node-1',
  displayName: 'Node 1',
  networkKey: 'mainnet',
  health: 'healthy',
  healthReason: 'RPC reachable',
  rpcState: 'ok',
  syncState: 'synced',
  consensusState: 'current',
  processState: 'running',
  resyncState: 'idle',
  currentHead: 123,
  latestBlockTransactionCount: 0,
  historicalHighWatermark: 120,
  networkReferenceHead: 123,
  networkReferenceConfidence: 'high',
  currency: 'current',
  resyncProgress: null,
  hostCpuPercent: 10,
  hostMemoryPercent: 20,
  processCpuPercent: 5,
  processMemoryPercent: 5,
  hostStoragePercent: 30,
  nodeDataDirectorySizeBytes: 100,
  nodeDataDirectoryCapacityBytes: 1000,
  hostNetworkRxBytesPerSec: 100,
  hostNetworkTxBytesPerSec: 100,
  peers: { state: 'ok', freshness: 'current', peerCount: 3 },
  peerCountries: { scope: 'unavailable', countries: [] },
  consensus: { state: 'ok', freshness: 'current' },
  validator: null,
}

describe('HomeNodeList', () => {
  it('renders Unknown for invalid or negative currentHead while preserving 0', () => {
    const records = [
      { network, node: { ...baseNode, nodeId: 'n-neg', displayName: 'Neg', currentHead: -5 } },
      { network, node: { ...baseNode, nodeId: 'n-nan', displayName: 'Nan', currentHead: Number.NaN } },
      { network, node: { ...baseNode, nodeId: 'n-zero', displayName: 'Zero', currentHead: 0 } },
    ]
    const search = new URLSearchParams()
    const { container } = render(
      <MemoryRouter>
        <HomeNodeList
          records={records}
          linkState={(nodeId, index, count) => homeReturnState(nodeId, search, index, count, 'tab-1')}
          registerRow={() => {}}
        />
      </MemoryRouter>,
    )

    const rows = container.querySelectorAll('tbody tr')
    expect(rows).toHaveLength(3)
    expect(within(rows[0] as HTMLElement).getByText('Unknown')).toBeTruthy()
    expect(rows[0]?.querySelector('[data-column="head"]')?.textContent).toBe('Unknown')
    expect(rows[1]?.querySelector('[data-column="head"]')?.textContent).toBe('Unknown')
    expect(rows[2]?.querySelector('[data-column="head"]')?.textContent).toBe('0')
  })
})
