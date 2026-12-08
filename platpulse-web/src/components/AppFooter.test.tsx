import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import AppFooter from './AppFooter'

afterEach(cleanup)

describe('AppFooter', () => {
  it('renders PlatPulse and tagline cleanly without a stray separator dot', () => {
    const { container } = render(<AppFooter />)
    expect(screen.getByText('PlatPulse')).toBeTruthy()
    expect(screen.getByText('Server-Agent-WebUI monitoring')).toBeTruthy()
    expect(container.textContent).not.toContain('·')
  })
})
