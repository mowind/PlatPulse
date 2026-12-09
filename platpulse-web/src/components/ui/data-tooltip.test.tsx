import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { DataTooltip } from './data-tooltip'

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
})

describe('DataTooltip', () => {
  it('renders children and opens tooltip on focus with aria-describedby', () => {
    render(
      <DataTooltip content="Helper text" placement="bottom-end">
        <button type="button" aria-describedby="existing-desc">Trigger</button>
      </DataTooltip>,
    )

    const button = screen.getByRole('button', { name: 'Trigger' })
    expect(screen.queryByRole('tooltip')).toBeNull()
    expect(button.getAttribute('aria-describedby')).toBe('existing-desc')

    fireEvent.focus(button)
    const tooltip = screen.getByRole('tooltip')
    expect(tooltip).toBeDefined()
    expect(tooltip.id).toBeTruthy()
    expect(button.getAttribute('aria-describedby')).toBe(`existing-desc ${tooltip.id}`)
    expect(tooltip.textContent).toBe('Helper text')
    expect(tooltip.className).toContain('top-full right-0 mt-2')

    fireEvent.blur(button)
    expect(screen.queryByRole('tooltip')).toBeNull()
    expect(button.getAttribute('aria-describedby')).toBe('existing-desc')
  })

  it('closes on Escape key press when open', () => {
    render(
      <DataTooltip content="Escape test">
        <button type="button">Trigger</button>
      </DataTooltip>,
    )

    const button = screen.getByRole('button', { name: 'Trigger' })
    fireEvent.focus(button)
    expect(screen.getByRole('tooltip')).toBeDefined()

    fireEvent.keyDown(document, { key: 'Escape' })
    expect(screen.queryByRole('tooltip')).toBeNull()
  })

  it('clamps horizontal viewport overflow without altering placement classes', () => {
    vi.spyOn(document.documentElement, 'clientWidth', 'get').mockReturnValue(360)
    vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (this: HTMLElement) {
      if (this.getAttribute('role') === 'tooltip') {
        return { left: 260, right: 380, top: 20, bottom: 50, width: 120, height: 30, x: 260, y: 20, toJSON: () => ({}) } as DOMRect
      }
      return { left: 260, right: 300, top: 0, bottom: 20, width: 40, height: 20, x: 260, y: 0, toJSON: () => ({}) } as DOMRect
    })

    render(
      <DataTooltip content="Clamped tooltip" placement="top">
        <button type="button">Edge Trigger</button>
      </DataTooltip>,
    )

    fireEvent.focus(screen.getByRole('button', { name: 'Edge Trigger' }))
    const tooltip = screen.getByRole('tooltip')
    expect(tooltip.className).toContain('bottom-full left-1/2 mb-2 -translate-x-1/2')
    expect(tooltip.className).toContain('max-w-[calc(100vw-1rem)]')
    expect(tooltip.style.transform).toBe('translateX(-28px)')
  })
})
