import { Check, X, Clock, CircleHelp, Ban, TriangleAlert, CircleMinus, Ellipsis, Pause, RotateCw, ArrowRight, Circle, Globe, Lock, type LucideIcon } from 'lucide-react'
import type { NodeCurrencyState } from '../api/generated'
import { cn } from '../lib/utils'
import { Badge } from './ui/badge'

// Status display with text plus icon (webui.md §2.1, §10.3): color is
// supplementary, never the only channel. WebUI-owned dimensions map onto the
// fixed vocabulary; Server-owned summary words (Node Health severity,
// attention severity) are presented as the Server sends them (webui.md §5.4).

const STATUS_ICONS: Record<string, LucideIcon> = {
  Starting: Ellipsis,
  Current: Check,
  Stale: Clock,
  Error: X,
  Unknown: CircleHelp,
  Disabled: Ban,
  Unsupported: TriangleAlert,
  Empty: CircleMinus,
  'Evaluation unavailable': CircleHelp,
  'Connecting to live updates': Ellipsis,
  'Live updates paused': Pause,
  'Peer data current': Check,
  'You are offline': X,
  // Server-owned words are presented as the Server sends them (webui.md
  // §5.4): the positive realtime state, the Node Health Summary severity,
  // the attention severity, Operation states (webui.md §5.5), and Doctor check
  // states are not WebUI dimensions.
  Connected: Check,
  Healthy: Check,
  Unhealthy: X,
  Critical: X,
  Warning: TriangleAlert,
  healthy: Check,
  unhealthy: X,
  // Operation states (webui.md §5.5); SucceededWithWarnings is never
  // displayed as plain Success.
  Queued: Ellipsis,
  Running: RotateCw,
  Succeeded: Check,
  'Succeeded with warnings': TriangleAlert,
  Failed: X,
  Cancelled: Ban,
  // Doctor check statuses are Server-owned words shown as sent.
  Pass: Check,
  Fail: X,
  'Not configured': CircleMinus,
  Skipped: ArrowRight,
  // Restore validation (issue #51): a short-circuited check was never
  // reached and is never presented as a passing result.
  'Not checked': CircleMinus,
  'Checking…': Ellipsis,
  // Backup artifact verification states (issue #209, webui.md §15.12): a
  // recorded outcome, an artifact that was never checked, and a state the
  // WebUI does not recognize are three different statements.
  Verified: Check,
  'Verification failed': X,
  'Not verified': Clock,
  Matched: Check,
  Mismatched: TriangleAlert,
  Active: Check,
  Retired: Ban,
  Enabled: Check,
  Revoked: Ban,
  Acknowledged: Check,
  'Awaiting acknowledgment': Clock,
  Open: TriangleAlert,
  Ended: CircleMinus,
  Public: Globe,
  Private: Lock,
  Expired: Clock,
  Partial: TriangleAlert,
  Loading: Ellipsis,
  'Never observed': CircleHelp,
  'Not read back': Clock,
  'Outcome unknown': CircleHelp,
  Pending: Ellipsis,
  Resolved: Check,
  Silenced: Pause,
  Scheduled: Clock,
  'In progress': RotateCw,
  Completed: Check,
  Unavailable: CircleHelp,
  'Current identity': Check,
}

/** Server component states map onto the WebUI collection vocabulary. */
export function componentStateLabel(state: string | null | undefined): string {
  switch (state) {
    case 'ok':
      return 'Current'
    case 'error':
      return 'Error'
    case 'starting':
      return 'Starting'
    case 'disabled':
      return 'Disabled'
    case 'unsupported':
      return 'Unsupported'
    default:
      return 'Unknown'
  }
}

/**
 * Agent liveness maps onto the WebUI value vocabulary (webui.md §2.1 bans
 * generic `Online` labels): reporting is `Current`, stopped reporting is
 * `Error` with last-good evidence, never observed is `Unknown`.
 */
export function livenessLabel(liveness: string | null | undefined): string {
  switch (liveness) {
    case 'online':
      return 'Current'
    case 'offline':
      return 'Error'
    default:
      return 'Unknown'
  }
}

/** Server freshness dimension maps onto the WebUI freshness vocabulary. */
export function freshnessLabel(freshness: string | null | undefined): string {
  switch (freshness) {
    case 'current':
      return 'Current'
    case 'stale':
      return 'Stale'
    default:
      return 'Unknown'
  }
}

/** Server Node Currency maps onto the WebUI vocabulary. */
export function currencyLabel(currency: NodeCurrencyState): string {
  switch (currency) {
    case 'current':
      return 'Current'
    case 'stale':
      return 'Stale'
    case 'never_observed':
      return 'Never observed'
  }
}

/** Compact UTC rendering of Server timestamps; never derives freshness. */
export function formatObservedAt(timestamp: string | null | undefined): string {
  const trimmed = typeof timestamp === 'string' ? timestamp.trim() : ''
  if (!trimmed) return 'Never observed'
  if (!/(Z|[+-]\d{2}:?\d{2})$/i.test(trimmed)) return 'Unknown'
  const parsed = new Date(trimmed)
  if (Number.isNaN(parsed.getTime())) return 'Unknown'
  return `${parsed.toISOString().slice(0, 19).replace('T', ' ')} UTC`
}

/** Format a display-only age without changing Server-owned freshness policy. */
export function formatRelativeTime(value: Date, now: Date = new Date()): string {
  const seconds = Math.round((value.getTime() - now.getTime()) / 1000)
  const absoluteSeconds = Math.abs(seconds)
  const formatter = new Intl.RelativeTimeFormat('en', { numeric: 'auto' })
  if (absoluteSeconds < 60) return formatter.format(seconds, 'second')
  if (absoluteSeconds < 3_600) return formatter.format(Math.round(seconds / 60), 'minute')
  if (absoluteSeconds < 86_400) return formatter.format(Math.round(seconds / 3_600), 'hour')
  return formatter.format(Math.round(seconds / 86_400), 'day')
}

/** Format a Server timestamp as a complete, locale-independent UTC value. */
export function formatUtcDateTime(value: Date | string | null | undefined): string {
  const date = value instanceof Date ? value : value ? new Date(value) : null
  if (!date || Number.isNaN(date.getTime())) return 'Unknown'
  return new Intl.DateTimeFormat('en-GB', {
    dateStyle: 'medium',
    timeStyle: 'long',
    timeZone: 'UTC',
  }).format(date)
}

const STATUS_BADGE_TONE_CLASS = {
  ok: 'border-emerald-600/20 bg-emerald-600/8 text-emerald-700 dark:border-emerald-400/25 dark:bg-emerald-400/10 dark:text-emerald-400',
  warning: 'border-amber-600/25 bg-amber-500/10 text-warning-text dark:border-amber-400/25 dark:bg-amber-400/10',
  error: 'border-destructive/25 bg-destructive/10 text-destructive-text dark:border-destructive/30 dark:bg-destructive/15',
  neutral: 'border-border/70 bg-muted/45 text-muted-foreground',
} as const

/**
 * Emerald chip: the Badge primitive with a leading status glyph. Text carries
 * the meaning and colour only supplements it (webui.md §2.1, §10.3).
 */
export function StatusBadge({
  status,
  tone,
}: {
  status: string
  tone?: 'ok' | 'warning' | 'error' | 'neutral'
}) {
  const Icon = STATUS_ICONS[status] ?? Circle
  const resolvedTone = tone ?? 'neutral'
  return (
    <Badge
      data-slot="status-badge"
      data-tone={resolvedTone}
      variant="outline"
      className={cn('gap-1', STATUS_BADGE_TONE_CLASS[resolvedTone])}
    >
      <Icon size={12} strokeWidth={2} aria-hidden="true" />
      <span>{status}</span>
    </Badge>
  )
}

/** The three Server-owned Node Health words the WebUI presents as sent. */
export function nodeHealthLabel(value: string | null | undefined): 'Healthy' | 'Unhealthy' | 'Unknown' {
  const health = typeof value === 'string' ? value.trim().toLowerCase() : undefined
  switch (health) {
    case 'healthy':
      return 'Healthy'
    case 'unhealthy':
      return 'Unhealthy'
    default:
      return 'Unknown'
  }
}

/** The three Node health marker tones, each drawn from Emerald's own tokens
 * (ADR 0002). Healthy keeps the brand green; Unhealthy takes the error tone
 * because the Server confirmed a failed observation; and Unknown takes the
 * warning tone, because missing, stale, or never-observed evidence is not a
 * confirmed failure and must never be painted as one. The marker's accessible
 * name carries the same word, so the state is never colour-only. */
const NODE_HEALTH_MARKER_TONES = {
  healthy: 'node-health-marker-healthy bg-emerald-600',
  unhealthy: 'node-health-marker-unhealthy bg-destructive',
  unknown: 'node-health-marker-unknown bg-warning',
} as const

/**
 * Three-state Node health marker (issue #141, round 2). The Server-owned health
 * word is the marker's accessible name, so removing the text badge leaves
 * Healthy, Unhealthy, and Unknown in the accessibility tree. The three tones
 * are distinct: Unknown reads as a warning, never as Offline, and the
 * exceptional Server reason stays visible as text on each surface. PlatScan
 * Validator Activity is a separate dimension and keeps its own badge.
 */
export function NodeHealthMarker({ health }: { health: string | null | undefined }) {
  const label = nodeHealthLabel(health)
  const tone = label === 'Healthy' ? 'healthy' : label === 'Unhealthy' ? 'unhealthy' : 'unknown'
  return (
    <span
      data-slot="node-health-marker"
      data-tone={tone}
      className={`relative inline-flex size-2 shrink-0 rounded-full ${NODE_HEALTH_MARKER_TONES[tone]}`}
      role="img"
      aria-label={label}
    >
      {label === 'Healthy' && (
        <span className="animate-ping absolute inset-0 rounded-full bg-emerald-600 opacity-50" aria-hidden="true" />
      )}
    </span>
  )
}
