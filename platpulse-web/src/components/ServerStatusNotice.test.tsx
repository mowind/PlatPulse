import { act, cleanup, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ServerStatusNotice } from './ServerStatusNotice'

const liveMock = vi.fn()

vi.mock('../api/generated', () => ({
  live: (options?: { signal?: AbortSignal }) => liveMock(options),
}))

function setVisibility(state: DocumentVisibilityState) {
  Object.defineProperty(document, 'visibilityState', {
    configurable: true,
    value: state,
  })
  document.dispatchEvent(new Event('visibilitychange'))
}

beforeEach(() => {
  vi.useFakeTimers()
  Object.defineProperty(document, 'visibilityState', {
    configurable: true,
    value: 'visible',
  })
  liveMock.mockReset()
})

afterEach(() => {
  cleanup()
  vi.useRealTimers()
})

describe('ServerStatusNotice', () => {
  it('renders nothing while the initial probe is checking and renders only when unavailable', async () => {
    let resolveFirst!: (value: { data?: unknown; error?: unknown }) => void
    liveMock.mockImplementationOnce(() => new Promise((resolve) => { resolveFirst = resolve }))

    const { container } = render(<ServerStatusNotice />)
    expect(container.textContent).toBe('')
    expect(screen.queryByText('Checking server status…')).toBeNull()

    await act(async () => {
      resolveFirst({ error: { code: 'unavailable' } })
      await Promise.resolve()
    })
    expect(screen.getByText('Server is temporarily unavailable. Retrying automatically.')).toBeTruthy()
  })

  it('passes AbortSignal to live, pauses/aborts when hidden, and resumes immediately when visible', async () => {
    const signals: AbortSignal[] = []
    liveMock.mockImplementation((options?: { signal?: AbortSignal }) => {
      if (options?.signal) signals.push(options.signal)
      return Promise.resolve({ data: { status: 'ok' } })
    })

    const view = render(<ServerStatusNotice />)
    await act(async () => {
      await Promise.resolve()
    })
    expect(liveMock).toHaveBeenCalledTimes(1)
    expect(signals[0]).toBeInstanceOf(AbortSignal)
    expect(signals[0].aborted).toBe(false)

    act(() => {
      setVisibility('hidden')
    })
    expect(signals[0].aborted).toBe(true)

    await act(async () => {
      await vi.advanceTimersByTimeAsync(45_000)
    })
    expect(liveMock).toHaveBeenCalledTimes(1)

    await act(async () => {
      setVisibility('visible')
      await Promise.resolve()
    })
    expect(liveMock).toHaveBeenCalledTimes(2)
    expect(signals[1]).toBeInstanceOf(AbortSignal)
    expect(signals[1].aborted).toBe(false)

    view.unmount()
    expect(signals[1].aborted).toBe(true)
  })
})
