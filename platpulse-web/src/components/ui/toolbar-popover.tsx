import { useEffect, useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from 'react'
import { createPortal } from 'react-dom'

import { cn } from '../../lib/utils'

/** The clearance a floating surface keeps from the viewport's own edges. */
const VIEWPORT_MARGIN = 16
const TRIGGER_GAP = 8

/**
 * The small surface a toolbar control opens, anchored under that control (#232).
 *
 * This is not a modal: it hangs off its trigger, it closes on a press outside
 * itself or on Escape, and it takes focus only when the caller asks (the search
 * field focuses itself because typing is the reason it opened, while a panel of
 * choices leaves focus on the control the reader just used). The surface is
 * kept inside the viewport's width: a control near the right edge, or a phone
 * narrower than the surface, would otherwise push the page sideways, which
 * refuses to scroll back and is therefore a real defect rather than a cosmetic
 * one. The correction is measured after layout, so the surface never paints
 * outside the viewport in the first place.
 *
 * A control states which edge of itself the surface hangs from (align, #246).
 * A trigger whose own width can change while the surface is open - the Sort &
 * filter entry states the order in force inside itself - hangs its surface from
 * its end edge, because that edge is the one the toolbar pins: the surface then
 * stays exactly where it was while the trigger grows, instead of sliding out
 * from under the control the reader is looking at. An end-anchored surface is
 * corrected with a transform rather than an offset, so the clamp moves it
 * without taking the end edge away.
 *
 * The surface floats on the same soft, emerald-tinted glow the Home cards wear
 * (issue #246) rather than on a heavy drop shadow: the border does the
 * defining, so the surface reads as one more light layer of the page instead of
 * a dark slab laid over it, in either scheme.
 */
export function ToolbarPopover({
  open,
  onClose,
  label,
  trigger,
  returnFocusRef,
  className,
  align = 'start',
  portal = false,
  children,
}: {
  /** Whether the surface is showing. */
  open: boolean
  /** Close the surface: an outside press, Escape, or the trigger again. */
  onClose: () => void
  /** The surface's own name, which is how a reader reaches it by role. */
  label: string
  /** The control the surface hangs under; it owns its own ARIA state. */
  trigger: ReactNode
  /** Where Escape hands focus back: the control that opened the surface. */
  returnFocusRef?: RefObject<HTMLElement | null>
  className?: string
  /** Which edge of the trigger the surface hangs from: its start (the default) or its end. */
  align?: 'start' | 'end'
  /** Render the floating surface into document.body so overflow-clipping ancestors cannot crop it. */
  portal?: boolean
  children: ReactNode
}) {
  const wrapperRef = useRef<HTMLDivElement | null>(null)
  const surfaceRef = useRef<HTMLDivElement | null>(null)
  const appliedShift = useRef(0)
  const [shift, setShift] = useState(0)
  const [coords, setCoords] = useState<{ top: number; left: number }>({ top: 0, left: 0 })

  useLayoutEffect(() => {
    if (!open) {
      appliedShift.current = 0
      setShift(0)
      return
    }
    const place = () => {
      const surface = surfaceRef.current
      if (surface === null) return
      const viewport = document.documentElement.clientWidth
      if (portal) {
        const wrapper = wrapperRef.current
        if (wrapper === null) return
        const triggerRect = wrapper.getBoundingClientRect()
        const surfaceRect = surface.getBoundingClientRect()
        const top = triggerRect.bottom + TRIGGER_GAP
        const rawLeft = align === 'end' ? triggerRect.right - surfaceRect.width : triggerRect.left
        const left = viewport > 0
          ? Math.max(VIEWPORT_MARGIN, Math.min(rawLeft, viewport - VIEWPORT_MARGIN - surfaceRect.width))
          : rawLeft
        setCoords((prev) => (prev.top === top && prev.left === left ? prev : { top, left }))
        return
      }
      const rect = surface.getBoundingClientRect()
      const left = rect.left - appliedShift.current
      const next =
        left + rect.width > viewport - VIEWPORT_MARGIN
          ? viewport - VIEWPORT_MARGIN - rect.width - left
          : left < VIEWPORT_MARGIN
            ? VIEWPORT_MARGIN - left
            : 0
      appliedShift.current = next
      setShift(next)
    }
    place()
    window.addEventListener('resize', place)
    if (portal) window.addEventListener('scroll', place, true)
    return () => {
      window.removeEventListener('resize', place)
      if (portal) window.removeEventListener('scroll', place, true)
    }
  }, [open, align, portal])

  useEffect(() => {
    if (!open) return
    // A press outside closes the surface without moving focus: the reader is
    // already reaching for whatever they pressed. Escape is a keyboard retreat
    // from a surface that was opened from the keyboard, so it hands focus back
    // to the control that opened it.
    const onPointerDown = (event: PointerEvent) => {
      const wrapper = wrapperRef.current
      const surface = surfaceRef.current
      if (
        event.target instanceof Node &&
        ((wrapper !== null && wrapper.contains(event.target)) ||
          (surface !== null && surface.contains(event.target)))
      ) return
      onClose()
    }
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return
      onClose()
      returnFocusRef?.current?.focus()
    }
    document.addEventListener('pointerdown', onPointerDown, true)
    document.addEventListener('keydown', onKeyDown)
    return () => {
      document.removeEventListener('pointerdown', onPointerDown, true)
      document.removeEventListener('keydown', onKeyDown)
    }
  }, [onClose, open, returnFocusRef])

  const inlineStyle = align === 'end' ? { transform: `translateX(${shift}px)` } : { left: shift }
  const surface = open ? (
    <div
      ref={surfaceRef}
      role="dialog"
      aria-label={label}
      data-slot="toolbar-popover"
      className={cn(
        'z-30 max-w-[calc(100vw-2rem)] rounded-md border bg-popover p-3 text-popover-foreground shadow-[0_0_20px,0_0_0_1px] shadow-emerald-600/10 dark:shadow-emerald-500/10',
        portal ? 'fixed' : 'absolute top-full mt-2',
        !portal && align === 'end' && 'right-0',
        className,
      )}
      style={portal ? { top: coords.top, left: coords.left } : inlineStyle}
    >
      {children}
    </div>
  ) : null

  return (
    <div ref={wrapperRef} className="relative flex-none">
      {trigger}
      {surface && (portal && typeof document !== 'undefined' ? createPortal(surface, document.body) : surface)}
    </div>
  )
}
