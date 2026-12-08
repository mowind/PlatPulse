import { describe, expect, it } from 'vitest'
import { SURFACE_CARD, SURFACE_CARD_DISCLOSURE, SURFACE_CARD_INTERACTIVE, SURFACE_CARD_STATIC, SURFACE_CARD_SUMMARY } from './surface'

const opacity = (recipe: string) => {
  const match = recipe.match(/bg-background\/(\d+)/)
  if (!match) throw new Error(`Missing bg-background opacity in ${recipe}`)
  return Number(match[1])
}

describe('card surface intent', () => {
  it('keeps every read-only card translucent with subtle hairline definition and no hover state', () => {
    for (const recipe of [SURFACE_CARD_SUMMARY, SURFACE_CARD_STATIC, SURFACE_CARD_DISCLOSURE]) {
      expect(recipe).toMatch(/^bg-background\/\d+\b/)
      expect(recipe).toContain('ring-1')
      expect(recipe).toContain('ring-border/55')
      expect(recipe).toContain('dark:ring-white/[0.06]')
      expect(recipe).not.toContain('hover:')
    }
  })

  it('orders the read-only tiers from the most to the least authoritative', () => {
    expect(opacity(SURFACE_CARD_SUMMARY)).toBeGreaterThan(opacity(SURFACE_CARD_STATIC))
    expect(opacity(SURFACE_CARD_STATIC)).toBeGreaterThan(opacity(SURFACE_CARD_DISCLOSURE))
  })

  it('retains the hover opacity transition and resting hairline for clickable cards', () => {
    expect(SURFACE_CARD_INTERACTIVE).toContain('bg-background/60')
    expect(SURFACE_CARD_INTERACTIVE).toContain('ring-1')
    expect(SURFACE_CARD_INTERACTIVE).toContain('hover:bg-background')
    expect(SURFACE_CARD).toBe(SURFACE_CARD_INTERACTIVE)
  })
})
