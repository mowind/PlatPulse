import { Menu, LayoutDashboard, Cpu, Server, Network, BadgeCheck, Settings, PanelsTopLeft, ListChecks, SlidersHorizontal, TriangleAlert, BellOff, BellRing, CalendarClock, ClipboardList, Stethoscope, Archive, Hourglass } from 'lucide-react'
import BackgroundDecoration from '../components/BackgroundDecoration'
import { Suspense, useCallback, useEffect, useRef, useState, type KeyboardEvent } from 'react'
import { Link, NavLink, Outlet, useOutletContext } from 'react-router'
import { QueryClientProvider } from '@tanstack/react-query'
import SignOutButton from '../components/SignOutButton'
import ThemeToggle from '../components/ThemeToggle'
import { ServerOutageNotice } from '../components/ServerOutageNotice'
import { ServerStatusNotice } from '../components/ServerStatusNotice'
import { RealtimeNotice } from '../components/RealtimeNotice'
import {
  adminQueryClient,
  resetAdminCache,
  subscribeAdminAccessReset,
  useAdminRealtime,
} from '../api/admin'
import type { RealtimeState } from '../api/realtime'
import { useAuth } from '../auth/AuthContext'
import { Button } from '../components/ui/button'
import { useIsScrolled } from '../hooks/use-is-scrolled'
import { useMediaQuery } from '../hooks/use-media-query'
import { cn } from '../lib/utils'
import platpulseMark from '../../../assets/platpulse-mark.png'
import { RouteLoadingFallback } from '../components/RouteFallback'

/** Emerald navigation row: a quiet muteless link that lifts on hover and marks
 * the current page group through the accent surface. */
const NAV_LINK =
  'relative flex min-h-11 items-center gap-3 rounded-md px-3 py-2 text-sm text-muted-foreground transition-colors hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 lg:border-y-[4px] lg:border-transparent lg:bg-clip-padding lg:py-1.5'
const NAV_LINK_ACTIVE =
  'bg-emerald-500/12 font-semibold text-emerald-700 dark:bg-emerald-400/15 dark:text-emerald-300 before:pointer-events-none before:absolute before:inset-y-1.5 before:left-0 before:w-[3px] before:rounded-full before:bg-emerald-600 dark:before:bg-emerald-400'

/** The width at which the `lg:` classes below turn the drawer into the
 *  persistent sidebar: Tailwind's `lg` breakpoint (64rem; emerald.css does not
 *  override it). The drawer's modal behaviour reads this same query so the
 *  script never disagrees with the layout about which navigation is on screen. */
export const ADMIN_SIDEBAR_QUERY = '(min-width: 64rem)'

/**
 * Admin shell: Owner-only management layout with its own query cache and
 * SSE stream, structurally isolated from Public queries and events (webui.md
 * §6.2). Every access-generation change closes the old stream, aborts
 * in-flight Admin requests, clears the sensitive Admin cache, and opens a
 * fresh stream under the new authorization (webui.md §3.3).
 *
 * The chrome follows Emerald's shell: a sticky h-14 header that gains
 * backdrop-blur-xl only after the page scrolls, a shared sidebar/workspace header partition,
 * and the Admin page groups as a vertical list of min-h-11 rows on the
 * left. Navigation follows webui.md §10.1: a persistent sidebar on desktop, a
 * collapsible drawer on tablet and mobile that moves focus inside, traps
 * Tab, closes on Escape, restores focus to the opener, and locks body
 * scroll while open. Each page-group link carries a leading decorative glyph
 * that is `aria-hidden`, inherits the label color, and never carries status
 * meaning (webui.md §10.3).
 */
export default function AdminLayout() {
  const { generation, recheckSession } = useAuth()
  const [streamKey, setStreamKey] = useState(0)
  const [resetting, setResetting] = useState(false)
  const [navOpen, setNavOpen] = useState(false)
  const sidebar = useMediaQuery(ADMIN_SIDEBAR_QUERY)
  // Crossing into the sidebar layout ends the drawer session: the drawer is
  // gone from the screen, so its open state must not linger and reopen it
  // when the width shrinks again.
  if (sidebar && navOpen) setNavOpen(false)
  // Scroll lock, Tab containment, Escape and focus moves belong to the
  // drawer only while it is really open; the sidebar is ordinary navigation.
  const drawerOpen = navOpen && !sidebar
  const previousGeneration = useRef(generation)
  const streamKeyRef = useRef(0)
  const accessGenerationRef = useRef(generation)
  const navToggleRef = useRef<HTMLButtonElement>(null)
  const navRef = useRef<HTMLElement>(null)
  const scrolled = useIsScrolled()

  // Authorization transition: re-validate the Admin cache (the transition
  // itself already cleared it synchronously in AuthContext) and restart the
  // stream under the new authorization. The initial mount never clears:
  // queries are generation-keyed, so older-generation values cannot render.
  useEffect(() => {
    if (previousGeneration.current === generation) return
    previousGeneration.current = generation
    accessGenerationRef.current = generation
    resetAdminCache(generation)
    streamKeyRef.current += 1
    setStreamKey(streamKeyRef.current)
  }, [generation])

  const handleAccessReset = useCallback(() => {
    // Close the current stream and clear sensitive query data before the
    // session probe starts; the next stream opens only under a fresh key.
    setResetting(true)
    accessGenerationRef.current = Math.max(accessGenerationRef.current, generation) + 1
    resetAdminCache(accessGenerationRef.current)
    void recheckSession().then((recheck) => {
      // A refused session keeps the placeholder: the route guard is leaving
      // Admin. An unanswered one proves nothing about access, so the shell
      // renders again and lets each query and the Server notice report the
      // outage instead of parking on a placeholder that never resolves (#267).
      if (recheck !== 'signed_out') setResetting(false)
    })
  }, [generation, recheckSession])

  // Server-driven access resets (SSE `reset`, REST `auth_required`): the
  // reset handler performs close -> cancel/clear -> recheck synchronously.
  useEffect(() => subscribeAdminAccessReset(handleAccessReset), [handleAccessReset])

  const realtime = useAdminRealtime(
    generation,
    streamKey,
    handleAccessReset,
    !resetting && accessGenerationRef.current === generation,
  )

  const closeNav = useCallback(() => setNavOpen(false), [])

  // Body scroll lock while the mobile drawer is open. The cleanup restores
  // whatever overflow was set before, also when the drawer ends because the
  // viewport crossed into the sidebar layout.
  useEffect(() => {
    if (!drawerOpen) return
    const previousOverflow = document.body.style.overflow
    document.body.style.overflow = 'hidden'
    return () => {
      document.body.style.overflow = previousOverflow
    }
  }, [drawerOpen])

  // Drawer opening moves focus inside; closing restores focus to the opener
  // (webui.md §10.1). The initial mount never steals focus. A drawer that ends
  // because the sidebar took over leaves focus where it is: the focused link
  // is now in the visible sidebar, while the opener is hidden at that width.
  const wasDrawerOpen = useRef(false)
  useEffect(() => {
    if (drawerOpen) {
      wasDrawerOpen.current = true
      navRef.current?.querySelector<HTMLElement>('a[href]')?.focus()
    } else if (wasDrawerOpen.current) {
      wasDrawerOpen.current = false
      if (!sidebar) navToggleRef.current?.focus()
    }
  }, [drawerOpen, sidebar])

  // Escape closes the drawer; Tab is trapped inside while it is open. The
  // sidebar handles neither, so its keys behave like any other navigation.
  const onNavKeyDown = (event: KeyboardEvent<HTMLElement>) => {
    if (!drawerOpen || !navRef.current) return
    if (event.key === 'Escape') {
      event.stopPropagation()
      closeNav()
      return
    }
    if (event.key !== 'Tab') return
    const focusables = Array.from(
      navRef.current.querySelectorAll<HTMLElement>('a[href], button:not([disabled])'),
    )
    if (focusables.length === 0) return
    const first = focusables[0]
    const last = focusables[focusables.length - 1]
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault()
      last.focus()
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault()
      first.focus()
    }
  }

  return (
    <div className="relative isolate flex min-h-dvh flex-col bg-background [--admin-sidebar:13.5rem] [--admin-padding:1rem] lg:[--admin-padding:1.5rem]" data-slot="admin-shell">
      <BackgroundDecoration />
      <header
        data-slot="admin-header"
        className={cn(
          'sticky top-0 z-20 border-b border-transparent transition-all duration-200',
          scrolled ? 'bg-background/60 backdrop-blur-xl' : 'bg-background/60',
        )}
      >
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1 px-4 py-2 lg:grid lg:h-14 lg:grid-cols-[var(--admin-sidebar)_minmax(0,1fr)_auto] lg:gap-x-0 lg:px-0 lg:py-0">
          <Link
            to="/"
            data-slot="admin-brand"
            className="order-1 flex min-h-11 min-w-0 items-center gap-3 lg:px-4"
            aria-label="PlatPulse"
          >
            <img className="size-8 shrink-0 rounded-full" src={platpulseMark} alt="" />
            <span className="min-w-0 truncate text-lg font-semibold">PlatPulse</span>
          </Link>
          <div
            role="group"
            aria-label="Admin connection status"
            className="order-3 flex w-full min-w-0 flex-wrap items-center gap-2 [&_p]:m-0 lg:order-2 lg:w-auto lg:px-[var(--admin-padding)]"
          >
            <span className="text-xs font-medium tracking-wider text-muted-foreground">Realtime</span>
            {!resetting && <RealtimeNotice realtime={realtime} surface="admin" />}
            {resetting && (
              <span className="text-xs whitespace-nowrap text-muted-foreground">Checking access…</span>
            )}
          </div>
          <div className="order-2 ml-auto flex shrink-0 items-center gap-2 lg:order-3 lg:ml-0 lg:pr-[var(--admin-padding)]">
            <Button
              ref={navToggleRef}
              type="button"
              variant="ghost"
              size="sm"
              data-slot="admin-nav-toggle"
              className="lg:hidden"
              aria-expanded={drawerOpen}
              aria-controls="admin-nav"
              onClick={() => setNavOpen((value) => !value)}
            >
              <Menu size={16} aria-hidden="true" /> Menu
            </Button>
            <ThemeToggle />
            <div
              data-slot="admin-signout"
              className="flex items-center [&>button]:min-h-11 [&>button]:min-w-11 [&>button]:rounded-md [&>button]:px-3 [&>button]:text-sm [&>button]:font-medium [&>button]:text-muted-foreground [&>button]:transition-colors hover:[&>button]:bg-accent hover:[&>button]:text-foreground"
            >
              <SignOutButton />
            </div>
          </div>
        </div>
      </header>
      <div className="flex min-h-0 flex-1">
        <nav
          id="admin-nav"
          ref={navRef}
          data-slot="admin-nav"
          aria-label="Admin"
          className={cn(
            'fixed inset-y-0 left-0 z-40 flex w-[min(80vw,18rem)] flex-col gap-1 overflow-y-auto border-r border-border/60 bg-background/95 p-4 backdrop-blur-xl transition-transform duration-200 ease-out',
            drawerOpen ? 'visible translate-x-0' : 'hidden -translate-x-full lg:flex lg:visible lg:translate-x-0',
            'lg:sticky lg:top-14 lg:z-auto lg:h-[calc(100dvh-3.5rem)] lg:w-[var(--admin-sidebar)] lg:flex-none lg:visible lg:gap-0 lg:px-2.5 lg:py-2 lg:translate-x-0 lg:border-r lg:bg-background/60 lg:backdrop-blur-none',
          )}
          onKeyDown={onNavKeyDown}
        >
          <p className="px-3 pb-1 text-xs font-medium tracking-wider text-muted-foreground lg:pt-1 lg:pb-0.5 lg:text-[11px] lg:leading-4">
            Operations
          </p>
          <NavLink
            to="/admin"
            end
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <LayoutDashboard size={18} strokeWidth={2} data-icon="LayoutDashboard" />
            </span>
            Overview
          </NavLink>
          <NavLink
            to="/admin/agents"
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <Cpu size={18} strokeWidth={2} data-icon="Cpu" />
            </span>
            Agents
          </NavLink>
          <NavLink
            to="/admin/nodes"
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <Server size={18} strokeWidth={2} data-icon="Server" />
            </span>
            Nodes
          </NavLink>
          <NavLink
            to="/admin/networks"
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <Network size={18} strokeWidth={2} data-icon="Network" />
            </span>
            Networks
          </NavLink>
          <NavLink
            to="/admin/validators"
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <BadgeCheck size={18} strokeWidth={2} data-icon="BadgeCheck" />
            </span>
            Validators
          </NavLink>
          <NavLink
            to="/admin/operations"
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <ClipboardList size={18} strokeWidth={2} data-icon="ClipboardList" />
            </span>
            Tasks
          </NavLink>
          <NavLink
            to="/admin/doctor"
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <Stethoscope size={18} strokeWidth={2} data-icon="Stethoscope" />
            </span>
            Doctor
          </NavLink>
          <NavLink
            to="/admin/retention"
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <Hourglass size={18} strokeWidth={2} data-icon="Hourglass" />
            </span>
            Retention
          </NavLink>
          <NavLink
            to="/admin/backups"
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <Archive size={18} strokeWidth={2} data-icon="Archive" />
            </span>
            Backups
          </NavLink>
          <NavLink
            to="/admin/settings"
            end
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <Settings size={18} strokeWidth={2} data-icon="Settings" />
            </span>
            Settings
          </NavLink>
          <p className="px-3 pt-3 pb-1 text-xs font-medium tracking-wider text-muted-foreground lg:pt-2 lg:pb-0.5 lg:text-[11px] lg:leading-4">
            Alerts
          </p>
          <NavLink
            to="/admin/alerts/incidents"
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <TriangleAlert size={18} strokeWidth={2} data-icon="TriangleAlert" />
            </span>
            Incidents
          </NavLink>
          <NavLink
            to="/admin/alerts/rules"
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <SlidersHorizontal size={18} strokeWidth={2} data-icon="SlidersHorizontal" />
            </span>
            Rules
          </NavLink>
          <NavLink
            to="/admin/alerts/silences"
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <BellOff size={18} strokeWidth={2} data-icon="BellOff" />
            </span>
            Silences
          </NavLink>
          <NavLink
            to="/admin/alerts/maintenance"
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <CalendarClock size={18} strokeWidth={2} data-icon="CalendarClock" />
            </span>
            Maintenance
          </NavLink>
          <NavLink
            to="/admin/notifications"
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <BellRing size={18} strokeWidth={2} data-icon="BellRing" />
            </span>
            Notifications
          </NavLink>
          <p className="px-3 pt-3 pb-1 text-xs font-medium tracking-wider text-muted-foreground lg:pt-2 lg:pb-0.5 lg:text-[11px] lg:leading-4">
            Access
          </p>
          <NavLink
            to="/admin/access/sessions"
            end
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <PanelsTopLeft size={18} strokeWidth={2} data-icon="PanelsTopLeft" />
            </span>
            Sessions
          </NavLink>
          <NavLink
            to="/admin/access/audit"
            end
            onClick={closeNav}
            className={({ isActive }) => cn(NAV_LINK, isActive && NAV_LINK_ACTIVE)}
          >
            <span data-slot="admin-nav-icon" className="flex w-6 shrink-0 justify-center" aria-hidden="true">
              <ListChecks size={18} strokeWidth={2} data-icon="ListChecks" />
            </span>
            Audit
          </NavLink>
          {/* MVP Admin surface (issue #92): deferred groups (data/maintenance,
              people, transfer, enrollment/recovery/rotation)
              are not linked here. Validators (issue #218) is a routed entry:
              the Owner Validator list and detail pages show the automatic
              Network-scoped identity, the current staking verdict, and the
              last-good evidence behind it. Tasks and Doctor (issue #208) are the
              routed Operations entries, and Backups (issue #209) is the
              routed artifact surface. Incidents
              (issue #203), Rules (issue #204), Silences, and Maintenance
              Windows (issue #205), and Notifications (issue #206) are the
              routed Alerts entries. The single Notifications entry keeps the
              section inventory at one link while the event, delivery and
              channel pages stay reachable through that route. */}
        </nav>
        <div
          data-slot="admin-nav-scrim"
          className={cn(
            'fixed inset-0 z-30 bg-black/40 transition-opacity lg:hidden',
            drawerOpen ? 'visible opacity-100' : 'invisible opacity-0',
          )}
          onClick={closeNav}
          aria-hidden="true"
        />
        <QueryClientProvider client={adminQueryClient}>
          <main data-slot="admin-main" className="min-w-0 flex-1 px-[var(--admin-padding)] py-6">
            <div data-slot="admin-page" className="w-full min-w-0">
              <ServerOutageNotice />
              <ServerStatusNotice />
              {resetting ? (
                <p role="status" className="text-sm text-muted-foreground">
                  Revalidating Admin access…
                </p>
              ) : (
                <Suspense fallback={<RouteLoadingFallback />}>
                  <Outlet context={{ realtime }} />
                </Suspense>
              )}
            </div>
          </main>
        </QueryClientProvider>
      </div>
    </div>
  )
}

/** Realtime state shared with Admin pages through the Outlet context. */
export function useAdminRealtimeContext(): { realtime: RealtimeState } {
  return useOutletContext<{ realtime: RealtimeState }>()
}
