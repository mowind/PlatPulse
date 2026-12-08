import { useSyncExternalStore } from 'react'

const darkListeners = new Set<() => void>()
let darkObserver: MutationObserver | null = null

function readIsDark(): boolean {
  return typeof document !== 'undefined' && document.documentElement.classList.contains('dark')
}

function getServerIsDark(): boolean {
  return false
}

function subscribeIsDark(listener: () => void): () => void {
  darkListeners.add(listener)
  if (darkListeners.size === 1 && typeof document !== 'undefined' && typeof MutationObserver !== 'undefined') {
    const root = document.documentElement
    darkObserver = new MutationObserver(() => {
      for (const listener of darkListeners) listener()
    })
    darkObserver.observe(root, { attributes: true, attributeFilter: ['class'] })
  }
  return () => {
    darkListeners.delete(listener)
    if (darkListeners.size === 0 && darkObserver) {
      darkObserver.disconnect()
      darkObserver = null
    }
  }
}

/**
 * Whether the themed `.dark` class is on the document element right now.
 *
 * The theme is applied by ThemeProvider and by the pre-paint `theme-init.js`
 * script, so the class — not a React context — is the only source that is
 * already correct on the first render. A single shared MutationObserver keeps
 * every chart in step with a theme switch without remounting or duplicating
 * DOM observers.
 */
export function useIsDark(): boolean {
  return useSyncExternalStore(subscribeIsDark, readIsDark, getServerIsDark)
}
