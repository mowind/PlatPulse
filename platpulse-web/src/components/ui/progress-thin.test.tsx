import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { ProgressThin } from './progress-thin'

afterEach(cleanup)

describe('ProgressThin', () => {
  it.each([null, undefined, -1, -0.5, Number.NaN, Number.POSITIVE_INFINITY])(
    'keeps unknown value %p without a fill or aria-valuenow',
    (percentage) => {
      const { container } = render(<ProgressThin percentage={percentage} label="CPU" />)
      const bar = screen.getByRole('progressbar', { name: 'CPU' })
      expect(bar.getAttribute('aria-valuenow')).toBeNull()
      expect(container.querySelector('[data-slot="progress-thin-fill"]')).toBeNull()
    },
  )

  it('renders an authoritative zero percentage with fill and aria-valuenow=0', () => {
    const { container } = render(<ProgressThin percentage={0} label="CPU" />)
    const bar = screen.getByRole('progressbar', { name: 'CPU' })
    expect(bar.getAttribute('aria-valuenow')).toBe('0')
    expect(container.querySelector('[data-slot="progress-thin-fill"]')?.getAttribute('style')).toContain('0%')
  })
})
