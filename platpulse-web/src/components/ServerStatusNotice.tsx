import { useEffect, useState } from 'react'
import { live } from '../api/generated'

export type ServerStatus = 'checking' | 'live' | 'unavailable'

export function useServerStatus(): ServerStatus {
  const [status, setStatus] = useState<ServerStatus>('checking')
  useEffect(() => {
    let active = true
    let controller: AbortController | null = null
    let timer: number | null = null

    const check = async () => {
      if (!active) return
      controller?.abort()
      const current = new AbortController()
      controller = current
      try {
        const { data, error } = await live({ signal: current.signal })
        if (!active || current.signal.aborted) return
        setStatus(error || !data ? 'unavailable' : 'live')
      } catch (caught) {
        if (caught instanceof DOMException && caught.name === 'AbortError') return
        if (!active || current.signal.aborted) return
        setStatus('unavailable')
      }
    }

    const stopPolling = () => {
      if (timer !== null) {
        window.clearInterval(timer)
        timer = null
      }
      controller?.abort()
      controller = null
    }

    const startPolling = () => {
      void check()
      if (timer === null) {
        timer = window.setInterval(() => void check(), 15_000)
      }
    }

    const onVisibilityChange = () => {
      if (document.visibilityState === 'hidden') {
        stopPolling()
      } else {
        startPolling()
      }
    }

    if (document.visibilityState !== 'hidden') {
      startPolling()
    }
    document.addEventListener('visibilitychange', onVisibilityChange)

    return () => {
      active = false
      document.removeEventListener('visibilitychange', onVisibilityChange)
      stopPolling()
    }
  }, [])
  return status
}

export function ServerStatusNotice() {
  const status = useServerStatus()
  if (status !== 'unavailable') return null
  return (
    <p
      className="mx-4 mb-4 rounded-md border border-warning/40 bg-warning/10 px-4 py-3 text-sm text-warning-text"
      aria-live="polite"
    >
      Server is temporarily unavailable. Retrying automatically.
    </p>
  )
}
