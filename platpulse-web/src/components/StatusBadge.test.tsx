import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { StatusBadge, formatObservedAt } from './StatusBadge'

afterEach(cleanup)

describe('formatObservedAt', () => {
  it('returns Never observed for null, undefined, or blank input', () => {
    expect(formatObservedAt(null)).toBe('Never observed')
    expect(formatObservedAt(undefined)).toBe('Never observed')
    expect(formatObservedAt('   ')).toBe('Never observed')
  })

  it('normalizes UTC and offset timestamps to UTC', () => {
    expect(formatObservedAt('2026-08-12T10:15:30Z')).toBe('2026-08-12 10:15:30 UTC')
    expect(formatObservedAt('2026-08-12T10:15:30.456Z')).toBe('2026-08-12 10:15:30 UTC')
    expect(formatObservedAt('2026-08-12T10:15:30+08:00')).toBe('2026-08-12 02:15:30 UTC')
    expect(formatObservedAt('2026-08-12T22:15:30-04:00')).toBe('2026-08-13 02:15:30 UTC')
  })

  it('returns Unknown when timezone offset is missing or input is invalid', () => {
    expect(formatObservedAt('2026-08-12T10:15:30')).toBe('Unknown')
    expect(formatObservedAt('not-a-timestamp')).toBe('Unknown')
  })
})

describe('StatusBadge', () => {
  it('renders soft semantic tinted capsules across ok, warning, error, and neutral', () => {
    const { container } = render(
      <>
        <StatusBadge status="Current" tone="ok" />
        <StatusBadge status="Stale" tone="warning" />
        <StatusBadge status="Failed" tone="error" />
        <StatusBadge status="Unknown" tone="neutral" />
      </>,
    )

    const badges = Array.from(container.querySelectorAll('[data-slot="status-badge"]'))
    expect(badges).toHaveLength(4)

    expect(badges[0]?.className).toContain('text-emerald-700')
    expect(badges[1]?.className).toContain('text-warning-text')
    expect(badges[2]?.className).toContain('text-destructive-text')
    expect(badges[2]?.className).not.toContain('bg-destructive ')
    expect(badges[3]?.className).toContain('text-muted-foreground')
  })

  it.each([
    'Matched',
    'Mismatched',
    'Active',
    'Retired',
    'Enabled',
    'Revoked',
    'Acknowledged',
    'Awaiting acknowledgment',
    'Open',
    'Ended',
    'Public',
    'Private',
    'Expired',
    'Partial',
    'Loading',
    'Never observed',
    'Not read back',
    'Outcome unknown',
  ])('maps status %s to an explicit semantic glyph instead of generic Circle', (status) => {
    const { container } = render(<StatusBadge status={status} tone="ok" />)
    expect(screen.getByText(status)).toBeTruthy()
    const icon = container.querySelector('svg')
    expect(icon).toBeTruthy()
    expect(icon?.classList.contains('lucide-circle')).toBe(false)
  })
})
