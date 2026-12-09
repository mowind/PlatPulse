import type { ComponentProps, ComponentType } from 'react'
import { lazy, useState } from 'react'

/**
 * Lazy route components (issue #275) that the app preloads on demand.
 *
 * Admin pages, AdminLayout and LoginPage are split out so the public Home
 * screen does not download or parse them before its first paint. A plain
 * React.lazy boundary suspends on its first render even when the chunk is
 * already in the module cache, and React holds the Suspense fallback for at
 * least ~300ms, so every lazy page would flash "Loading…" on first visit.
 * Routes register into a named group ('default', 'auth', or 'admin') so
 * authenticated Owners can preload the Admin group when idle or on
 * hover/focus while anonymous Guests never download Admin chunks; a route
 * whose module has loaded renders directly without a Suspense boundary, and a
 * route visited before its module arrives still suspends and shares the
 * in-flight import.
 */

export type LazyRouteGroup = 'default' | 'auth' | 'admin'

type RouteModule<T> = { default: T }

const preloaders: Array<{ group: LazyRouteGroup; load: () => Promise<unknown> }> = []

// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function lazyRoute<T extends ComponentType<any>>(
  factory: () => Promise<RouteModule<T>>,
  group: LazyRouteGroup = 'default',
) {
  let loaded: T | null = null
  let pending: Promise<RouteModule<T>> | null = null

  const load = () => {
    pending ??= factory().then(
      (mod) => {
        loaded = mod.default
        return mod
      },
      (error: unknown) => {
        // A failed chunk (dropped connection, stale hash after a deploy) is
        // retried by the next visit rather than cached as a failure.
        pending = null
        throw error
      },
    )
    return pending
  }
  preloaders.push({ group, load })

  const Lazy = lazy(load)

  return function LazyRouteWrapper(props: ComponentProps<T>) {
    // Decided once per mount: a module that arrives while this route is
    // suspended keeps rendering through the lazy boundary instead of swapping
    // component types (which would remount the page and drop its state).
    const [Loaded] = useState<T | null>(() => loaded)
    if (Loaded) {
      return <Loaded {...props} />
    }
    return <Lazy {...props} />
  }
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function lazyNamed<T extends Record<string, any>, K extends keyof T>(
  factory: () => Promise<T>,
  name: K,
  group: LazyRouteGroup = 'default',
) {
  return lazyRoute(() => factory().then((mod) => ({ default: mod[name] })), group)
}

function selectPreloaders(group?: LazyRouteGroup) {
  return group === undefined
    ? preloaders
    : preloaders.filter((entry) => entry.group === group)
}

/** Load registered route modules (all or a specific group); rejects if any import fails. */
export function preloadLazyRoutes(group?: LazyRouteGroup): Promise<void> {
  return Promise.all(selectPreloaders(group).map((entry) => entry.load())).then(() => undefined)
}

/**
 * Preload route modules once the page has loaded and the browser is idle,
 * so they never compete with the first screen. Failures are left to the route
 * that needs the module: its own import retries and its error boundary reports.
 */
export function schedulePreloadLazyRoutes(target: Window = window, group?: LazyRouteGroup) {
  const preload = () => {
    void Promise.allSettled(selectPreloaders(group).map((entry) => entry.load()))
  }
  const whenIdle = () => {
    if (typeof target.requestIdleCallback === 'function') {
      target.requestIdleCallback(preload, { timeout: 2_000 })
    } else {
      target.setTimeout(preload, 200)
    }
  }
  if (target.document.readyState === 'complete') {
    whenIdle()
  } else {
    target.addEventListener('load', whenIdle, { once: true })
  }
}
