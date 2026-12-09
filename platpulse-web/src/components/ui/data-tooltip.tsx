import { cloneElement, isValidElement, useEffect, useId, useLayoutEffect, useRef, useState } from 'react'
import type * as React from 'react'

import { cn } from '../../lib/utils'

export type Placement =
  | 'top'
  | 'bottom'
  | 'left'
  | 'right'
  | 'bottom-end'
  | 'bottom-start'
  | 'top-end'
  | 'top-start'

const PLACEMENT: Record<Placement, string> = {
  top: 'bottom-full left-1/2 mb-2 -translate-x-1/2',
  bottom: 'top-full left-1/2 mt-2 -translate-x-1/2',
  left: 'top-1/2 right-full mr-2 -translate-y-1/2',
  right: 'top-1/2 left-full ml-2 -translate-y-1/2',
  'bottom-end': 'top-full right-0 mt-2',
  'bottom-start': 'top-full left-0 mt-2',
  'top-end': 'bottom-full right-0 mb-2',
  'top-start': 'bottom-full left-0 mb-2',
}

/**
 * DataTooltip, ported from komari-theme-emerald @ c2c5e88
 * src/components/ui/data-tooltip/DataTooltip.vue.
 *
 * Upstream implements its own tooltip rather than a shadcn one, and it is
 * deliberately touch-capable: a coarse pointer toggles the bubble on
 * pointerdown, the following synthetic click is swallowed so the trigger's own
 * action does not fire, an outside pointerdown or Escape closes it, and
 * keyboard focus opens it too. That behaviour is ported unchanged — a
 * hover-only tooltip would fail the PlatPulse accessibility requirement.
 */
export function DataTooltip({
  content,
  contentNode,
  placement = 'top',
  width,
  height,
  as: As = 'div',
  className,
  contentClassName,
  touch = true,
  children,
}: {
  content?: string
  contentNode?: React.ReactNode
  placement?: Placement
  width?: number | string
  height?: number | string
  as?: React.ElementType
  className?: string
  contentClassName?: string
  touch?: boolean
  children?: React.ReactNode
}) {
  const rootRef = useRef<HTMLElement | null>(null)
  const tooltipRef = useRef<HTMLSpanElement | null>(null)
  const appliedShiftX = useRef(0)
  const [open, setOpen] = useState(false)
  const [hoverOpen, setHoverOpen] = useState(false)
  const [shiftX, setShiftX] = useState(0)
  const lastTouchOpenAt = useRef(0)
  const stopNextClick = useRef(false)
  const tooltipId = useId()

  const hasTooltip = Boolean(content || contentNode)
  const isVisible = hasTooltip && (open || hoverOpen)

  useEffect(() => {
    if (!open && !hoverOpen) return
    const onPointerDown = (event: PointerEvent) => {
      const root = rootRef.current
      if (!root || !event.target || root.contains(event.target as Node)) return
      setOpen(false)
      setHoverOpen(false)
    }
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return
      setOpen(false)
      setHoverOpen(false)
    }
    document.addEventListener('pointerdown', onPointerDown, true)
    document.addEventListener('keydown', onKeyDown)
    return () => {
      document.removeEventListener('pointerdown', onPointerDown, true)
      document.removeEventListener('keydown', onKeyDown)
    }
  }, [open, hoverOpen])

  useEffect(() => {
    if (hasTooltip) return
    setOpen(false)
    setHoverOpen(false)
  }, [hasTooltip])

  useLayoutEffect(() => {
    if (!isVisible) {
      appliedShiftX.current = 0
      setShiftX(0)
      return
    }
    const clamp = () => {
      const tip = tooltipRef.current
      const viewport = document.documentElement.clientWidth
      if (!tip || viewport <= 0) return
      const rect = tip.getBoundingClientRect()
      const left = rect.left - appliedShiftX.current
      const margin = 8
      const next =
        left + rect.width > viewport - margin
          ? viewport - margin - rect.width - left
          : left < margin
            ? margin - left
            : 0
      appliedShiftX.current = next
      setShiftX((prev) => (prev === next ? prev : next))
    }
    clamp()
    window.addEventListener('resize', clamp)
    return () => window.removeEventListener('resize', clamp)
  }, [isVisible, placement, content, contentNode])

  const sizeStyle: React.CSSProperties = {}
  if (width != null) sizeStyle.width = typeof width === 'number' ? width + 'px' : width
  if (height != null) sizeStyle.height = typeof height === 'number' ? height + 'px' : height
  if (shiftX !== 0) sizeStyle.transform = `translateX(${shiftX}px)`

  let triggerNode = children
  let wrapperDescribedBy: string | undefined = isVisible ? tooltipId : undefined
  if (isValidElement<{ 'aria-describedby'?: string }>(children)) {
    const existing = children.props['aria-describedby']
    if (isVisible) {
      const merged = [existing, tooltipId].filter(Boolean).join(' ')
      triggerNode = cloneElement(children, { 'aria-describedby': merged })
      wrapperDescribedBy = undefined
    } else {
      wrapperDescribedBy = undefined
    }
  }

  return (
    <As
      ref={rootRef}
      data-slot="data-tooltip"
      data-state={open ? 'open' : 'closed'}
      aria-describedby={wrapperDescribedBy}
      className={cn('group/data-tooltip relative inline-block', className)}
      onPointerDownCapture={(event: React.PointerEvent) => {
        if (!hasTooltip || !touch) return
        const coarse =
          typeof window !== 'undefined' &&
          typeof window.matchMedia === 'function' &&
          window.matchMedia('(hover: none), (pointer: coarse)').matches
        if (event.pointerType === 'mouse' && !coarse) return
        lastTouchOpenAt.current = Date.now()
        stopNextClick.current = true
        setOpen((value) => !value)
      }}
      onPointerEnter={() => hasTooltip && setHoverOpen(true)}
      onPointerLeave={() => setHoverOpen(false)}
      onFocus={() => hasTooltip && setHoverOpen(true)}
      onBlur={() => setHoverOpen(false)}
      onClick={(event: React.MouseEvent) => {
        if (!touch) return
        if (stopNextClick.current && Date.now() - lastTouchOpenAt.current < 800) {
          event.stopPropagation()
        }
        stopNextClick.current = false
      }}
    >
      {triggerNode}
      {isVisible && (
        <span
          ref={tooltipRef}
          id={tooltipId}
          role="tooltip"
          className={cn(
            'pointer-events-none absolute z-20 hidden max-w-[calc(100vw-1rem)] rounded bg-foreground/80 p-1 text-[10px] leading-none text-background shadow-lg group-hover/data-tooltip:block group-focus-within/data-tooltip:block whitespace-normal break-words',
            open && 'block',
            PLACEMENT[placement],
            contentClassName,
          )}
          style={sizeStyle}
        >
          {contentNode ?? content}
        </span>
      )}
    </As>
  )
}
