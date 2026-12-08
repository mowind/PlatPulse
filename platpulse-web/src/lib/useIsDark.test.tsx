import { act, cleanup, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { useIsDark } from './useIsDark'

function Consumer({ id }: { id: number }) {
  const dark = useIsDark()
  return <span data-testid={`consumer-${id}`}>{String(dark)}</span>
}

afterEach(() => {
  cleanup()
  document.documentElement.classList.remove('dark')
  vi.restoreAllMocks()
})

describe('useIsDark', () => {
  it('shares one MutationObserver across consumers, stays subscribe-then-read, and cleans up on last unmount', () => {
    const disconnectSpies: Array<ReturnType<typeof vi.fn>> = []
    let createdCount = 0
    const NativeMutationObserver = globalThis.MutationObserver

    class TrackingMutationObserver extends NativeMutationObserver {
      constructor(callback: MutationCallback) {
        createdCount += 1
        super(callback)
      }

      override disconnect(): void {
        const spy = vi.fn()
        disconnectSpies.push(spy)
        spy()
        super.disconnect()
      }
    }

    vi.stubGlobal('MutationObserver', TrackingMutationObserver)

    document.documentElement.classList.add('dark')
    const first = render(
      <>
        {[0, 1, 2, 3, 4, 5, 6].map((id) => (
          <Consumer key={id} id={id} />
        ))}
      </>,
    )

    // Subscribe-then-read catches initial `.dark` synchronously with only 1 observer.
    expect(createdCount).toBe(1)
    for (let id = 0; id < 7; id += 1) {
      expect(screen.getByTestId(`consumer-${id}`).textContent).toBe('true')
    }

    // Remove one consumer -> observer stays active until the final consumer unmounts.
    const extra = render(<Consumer id={99} />)
    expect(createdCount).toBe(1)
    extra.unmount()
    expect(disconnectSpies).toHaveLength(0)

    act(() => {
      document.documentElement.classList.remove('dark')
    })

    return Promise.resolve().then(() => {
      for (let id = 0; id < 7; id += 1) {
        expect(screen.getByTestId(`consumer-${id}`).textContent).toBe('false')
      }

      first.unmount()
      expect(disconnectSpies).toHaveLength(1)
      vi.unstubAllGlobals()
    })
  })
})
