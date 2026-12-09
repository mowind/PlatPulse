import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { ToolbarPopover } from './toolbar-popover'
import { InfoHint } from '../InfoHint'

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
})

describe('ToolbarPopover', () => {
  it('portals into document.body with fixed positioning and z-30, keeps inside clicks open, and repositions on scroll', () => {
    let triggerTop = 100
    vi.spyOn(document.documentElement, 'clientWidth', 'get').mockReturnValue(800)
    vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (this: HTMLElement) {
      if (this.getAttribute('data-slot') === 'toolbar-popover') {
        return { top: triggerTop + 32, bottom: triggerTop + 132, left: 40, right: 240, width: 200, height: 100, x: 40, y: triggerTop + 32, toJSON: () => ({}) } as DOMRect
      }
      return { top: triggerTop, bottom: triggerTop + 24, left: 40, right: 120, width: 80, height: 24, x: 40, y: triggerTop, toJSON: () => ({}) } as DOMRect
    })

    const onClose = vi.fn()
    render(
      <div className="overflow-x-auto" data-testid="scroller">
        <ToolbarPopover
          open
          portal
          onClose={onClose}
          label="Table hint"
          trigger={<button type="button">Open</button>}
        >
          <button type="button">Inside action</button>
        </ToolbarPopover>
      </div>,
    )

    const scroller = screen.getByTestId('scroller')
    const popover = document.body.querySelector('[data-slot="toolbar-popover"]') as HTMLElement | null
    expect(popover).not.toBeNull()
    expect(scroller.contains(popover)).toBe(false)
    expect(popover!.parentElement).toBe(document.body)
    expect(popover!.className).toContain('fixed')
    expect(popover!.className).toContain('z-30')
    expect(popover!.style.top).toBe('132px')

    fireEvent.pointerDown(screen.getByRole('button', { name: 'Inside action' }))
    expect(onClose).not.toHaveBeenCalled()

    act(() => {
      triggerTop = 60
      fireEvent.scroll(scroller)
    })
    expect(popover!.style.top).toBe('92px')

    fireEvent.pointerDown(document.body)
    expect(onClose).toHaveBeenCalledTimes(1)
  })

  it('renders inline inside its wrapper by default when portal is omitted', () => {
    render(
      <div data-testid="wrapper">
        <ToolbarPopover
          open
          onClose={vi.fn()}
          label="Inline popover"
          trigger={<button type="button">Open</button>}
        >
          <span>Inline content</span>
        </ToolbarPopover>
      </div>,
    )

    const wrapper = screen.getByTestId('wrapper')
    const popover = wrapper.querySelector('[data-slot="toolbar-popover"]') as HTMLElement | null
    expect(popover).not.toBeNull()
    expect(popover!.className).toContain('absolute')
  })
})

describe('InfoHint with portaled popover', () => {
  it('stays open when focus moves into portaled content and closes when focus leaves', () => {
    render(
      <div>
        <div className="overflow-x-auto">
          <InfoHint label="About Reporting">
            <p>Detailed reporting explanation.</p>
          </InfoHint>
        </div>
        <button type="button">Outside control</button>
      </div>,
    )

    const trigger = screen.getByRole('button', { name: 'About Reporting' })
    fireEvent.click(trigger)
    const content = document.body.querySelector('[data-slot="info-hint-content"]') as HTMLElement | null
    expect(content).not.toBeNull()

    fireEvent.blur(trigger, { relatedTarget: content })
    expect(document.body.querySelector('[data-slot="info-hint-content"]')).not.toBeNull()

    const outside = screen.getByRole('button', { name: 'Outside control' })
    fireEvent.blur(content!, { relatedTarget: outside })
    expect(document.body.querySelector('[data-slot="info-hint-content"]')).toBeNull()
  })
})
