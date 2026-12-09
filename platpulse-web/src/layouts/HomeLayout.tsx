import { Link, Outlet, useLocation, useNavigate, useNavigationType, useOutletContext } from 'react-router'
import { QueryClientProvider } from '@tanstack/react-query'
import { useCallback, useEffect, useRef, useState } from 'react'
import { useAuth } from '../auth/AuthContext'
import {
  getSiteAccessGeneration,
  publicQueryClient,
  revalidateSiteAccessSettings,
  resetPublicCache,
  subscribeSiteAccessGeneration,
  usePublicNetworks,
  usePublicRealtime,
} from '../api/public'
import { homeReturnTab, readHomeReturn } from '../homeReturn'
import { ServerOutageNotice } from '../components/ServerOutageNotice'
import { ServerStatusNotice } from '../components/ServerStatusNotice'
import BackgroundDecoration from '../components/BackgroundDecoration'
import AppFooter from '../components/AppFooter'
import ThemeToggle from '../components/ThemeToggle'
import { EmeraldActionIcon } from '../components/EmeraldActionIcon'
import { Alert, AlertDescription } from '../components/ui/alert'
import { DataTooltip } from '../components/ui/data-tooltip'
import { buttonVariants } from '../components/ui/button'
import { useIsScrolled } from '../hooks/use-is-scrolled'
import { preloadLazyRoutes, schedulePreloadLazyRoutes } from '../lazyRoute'
import { cn } from '../lib/utils'
import platpulseMark from '../../../assets/platpulse-mark.png'

/**
 * Home shell: reads only the Public Projection. Anonymous Guests may use
 * Home when the Owner enabled anonymous access; the Server enforces every
 * read, so this shell only decides whether to render Home or send Guests
 * to the login page. Authorization transitions arrive as Public `reset`
 * events: the shell re-checks the session and the Guest setting before any
 * cached projection can re-render (webui.md §3.3, §6.3).
 *
 * The chrome follows Emerald's shell: a sticky h-14 header that gains
 * backdrop-blur-xl only after the page scrolls, and a max-w-[1280px] content
 * column shared by every page.
 */
export type HomeRealtimeContext = {
  resetting: boolean
  generation: number
  networks: ReturnType<typeof usePublicNetworks>
  realtime: ReturnType<typeof usePublicRealtime>
}

export function useHomeRealtimeContext(): HomeRealtimeContext {
  return useOutletContext<HomeRealtimeContext>()
}

export default function HomeLayout() {
  return (
    <QueryClientProvider client={publicQueryClient}>
      <HomeLayoutContent />
    </QueryClientProvider>
  )
}

function HomeLayoutContent() {
  const { status, recheckSession } = useAuth()
  const navigate = useNavigate()
  const scrolled = useIsScrolled()
  const isOwner = status.state === 'authenticated' && status.session.role === 'owner'
  useEffect(() => {
    if (isOwner) schedulePreloadLazyRoutes(window, 'admin')
  }, [isOwner])
  const [generation, setGeneration] = useState(getSiteAccessGeneration() ?? 0)
  const [resetting, setResetting] = useState(false)
  const authRef = useRef(status)
  authRef.current = status

  useEffect(() => {
    const unsubscribe = subscribeSiteAccessGeneration(setGeneration)
    // The first render read the generation before this subscription existed.
    // A Site Access answer that landed in between notified nobody, and the
    // shell would key every Public read by the fallback while Invalidation
    // Events address the Server's generation, so none would ever refetch the
    // page. Read it again now that later answers are heard.
    const current = getSiteAccessGeneration()
    if (current !== null) setGeneration(current)
    return unsubscribe
  }, [])

  useEffect(() => {
    // A fresh Home shell must fetch an authoritative Public Projection after
    // returning from Admin. The first Public SSE stream starts from the REST
    // cursor captured for that projection, so retaining this cache across the
    // shell boundary could otherwise preserve a pre-mutation snapshot.
    return () => resetPublicCache(getSiteAccessGeneration() ?? 0)
  }, [])

  const networksQuery = usePublicNetworks(generation, !resetting)

  const handleReset = useCallback(() => {
    // A Public reset means an authorization transition: revoke, expiry,
    // role change, Guest disable, or a Public privacy reset. The current
    // projection is cleared BEFORE any recheck so prior data can never
    // flash while the new authorization resolves (webui.md §3.3).
    setResetting(true)
    resetPublicCache(generation + 1)
    void Promise.all([recheckSession(), revalidateSiteAccessSettings()])
      .then(([recheck, { mode, authorizationGeneration }]) => {
        // The Server refused the session: the route guard owns the departure,
        // so the placeholder stays until it navigates away.
        if (recheck === 'signed_out') return
        const current = authRef.current
        if (mode !== 'public' && current.state !== 'authenticated') {
          navigate('/login', { replace: true })
          return
        }
        // The shell may leave the placeholder, but an unanswered re-check
        // proves no new authorization: keep the current generation rather than
        // re-keying the cache for access that was never confirmed, and let the
        // failing queries and the Server notice report the outage (#267).
        setResetting(false)
        if (recheck === 'confirmed') setGeneration(authorizationGeneration)
      })
      .catch(() => {
        // Either reconciliation failed outright; both are reads of a Server
        // that is not answering. The placeholder is the one thing the shell
        // must not keep: the access generation is unchanged, so Home resumes
        // under the authorization it already held and each failing query, and
        // the session probe's own retry, report the outage until it ends
        // (#267).
        setResetting(false)
      })
  }, [generation, navigate, recheckSession])

  // The reading token is bound to the reader at the authentication boundary
  // (AuthContext), which outlives this shell: a sign-out and sign-in happens
  // while Home is unmounted, so a rotation kept here would never see it.

  // A fresh arrival at Home carries no departure, and it inherits no reading
  // position either: the header brand link leaves a scrolled Node detail for a
  // bare Home, and that arrival starts where a new reading starts. Back and
  // Forward are the browser's own history and keep their own position.
  //
  // The reader's own return is the one arrival this does not move: Home owes
  // them the Node they left from, and lands on it, so the two would otherwise
  // race over the same scroll - the child's reveal runs first and this reset
  // then erases it. One owner per arrival: a bare Home starts at the top, a
  // return to a known Node is placed on that Node (webui.md §15.25).
  const here = useLocation()
  const navigationType = useNavigationType()
  const previousPath = useRef(here.pathname)
  useEffect(() => {
    const arrivedFresh =
      previousPath.current !== here.pathname && here.pathname === '/' && navigationType === 'PUSH'
    previousPath.current = here.pathname
    const returning = readHomeReturn(here.state, homeReturnTab()) !== null
    // The scrolling box, not a window method jsdom only stubs out.
    if (arrivedFresh && !returning) document.scrollingElement?.scrollTo({ top: 0 })
  }, [here.pathname, here.state, navigationType])

  const realtime = usePublicRealtime(handleReset, !resetting, generation)
  return (
    <div data-slot="home-shell" className="flex min-h-screen flex-col">
      <BackgroundDecoration />
      {/* The header outranks everything Home paints under it: an open toolbar
          surface lifts its own wrapper to md:z-30 (webui.md §15.27), so a row or a
          surface scrolled into the header band has to pass under it. The Radix
          dialog tier (z-50) still covers both. */}
      <header
        data-slot="app-header"
        className={cn(
          'sticky top-0 z-40 border-b border-transparent transition-all duration-200',
          scrolled ? 'backdrop-blur-xl' : 'bg-transparent',
        )}
      >
        <div className="mx-auto flex h-14 max-w-[1280px] items-center justify-between px-4">
          <Link to="/" data-slot="app-brand" className="flex min-h-11 items-center gap-3" aria-label="PlatPulse">
            <img className="size-8 shrink-0 rounded-full" src={platpulseMark} alt="" />
            {here.pathname === '/'
              ? <h1 className="m-0 text-lg font-semibold">PlatPulse</h1>
              : <span className="m-0 text-lg font-semibold">PlatPulse</span>}
          </Link>
          <div className="flex items-center gap-2">
            <ThemeToggle />
            {isOwner && (
              <DataTooltip
                content="Open Admin dashboard"
                placement="bottom-end"
                contentClassName="whitespace-nowrap text-[11px] px-2"
                touch={false}
              >
                <Link
                  to="/admin"
                  aria-label="Admin"
                  data-slot="admin-action"
                  onPointerEnter={() => void preloadLazyRoutes('admin').catch(() => {})}
                  onFocus={() => void preloadLazyRoutes('admin').catch(() => {})}
                  className={cn(buttonVariants({ variant: 'ghost', size: 'icon-sm' }), 'border-[6px] border-transparent bg-clip-padding p-0')}
                >
                  <EmeraldActionIcon name="setting" />
                </Link>
              </DataTooltip>
            )}
          </div>
        </div>
      </header>
      <main className="flex-1">
        <div className="mx-auto max-w-[1280px]">
          <ServerOutageNotice />
          <ServerStatusNotice />
          {networksQuery.data && networksQuery.isRefetchError && (
            <div className="px-4">
              <Alert>
                <AlertDescription role="status">
                  Partial: showing the last successful Home data while refresh is unavailable.
                </AlertDescription>
              </Alert>
            </div>
          )}
          {resetting ? (
            <p role="status" className="p-4 text-sm text-muted-foreground">
              Revalidating Home access…
            </p>
          ) : (
            <Outlet context={{ resetting, generation, networks: networksQuery, realtime }} />
          )}
        </div>
      </main>
      <AppFooter />
    </div>
  )
}
