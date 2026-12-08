import { describe, expect, it } from 'vitest'
import { formatObservedAt } from './StatusBadge'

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
