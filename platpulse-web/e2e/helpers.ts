import { expect, type APIResponse, type Locator, type Page, type Route } from '@playwright/test'

/** Password provisioned by e2e/start-server.sh via stdin (never argv). */
export const E2E_PASSWORD = 'platpulse-e2e-admin-2026'

/** Viewer credentials provisioned by e2e/start-server.sh via stdin. */
export const E2E_VIEWER_USERNAME = 'viewer'
export const E2E_VIEWER_PASSWORD = 'platpulse-e2e-viewer-2026'

/** Sign in through the real login flow and land on the Home shell. */
export async function loginAs(
  page: Page,
  username = 'admin',
  password = E2E_PASSWORD,
) {
  await page.goto('/')
  // The Guest-access e2e (access.spec.ts) enables anonymous Home for a
  // short window; a fresh anonymous context then renders Home instead of
  // the login page. Retry until the protected login flow is reachable
  // again instead of misreading the Guest surface as a session.
  await expect(async () => {
    if (!page.url().endsWith('/login')) {
      await page.goto('/')
    }
    await expect(page).toHaveURL(/\/login$/, { timeout: 1_000 })
  }).toPass({ timeout: 30_000 })
  await page.getByLabel('Username').fill(username)
  await page.getByLabel('Password', { exact: true }).fill(password)
  await page.getByRole('button', { name: 'Sign in' }).click()
  await expect(page.getByRole('region', { name: 'Home' })).toBeVisible()
}

/** The Home Node grid's minimum track (#238): the card's own 22.5rem content
 *  switch — 360px at the default 16px root — so no auto-filled card is ever
 *  narrower than the row layout it can hold. */
export const HOME_NODE_TRACK = 360

/**
 * Auto-fill track count for the Home Node grid at a measured content width.
 * The grid's minimum track is that 22.5rem content switch, and the column count
 * is auto-fill floor division with no viewport guard: two tracks plus the 12px
 * gap already need 732px, which is wider than the content column at the `sm`
 * breakpoint, so below it the formula resolves to one column just as
 * `grid-cols-1` does. A content column narrower than one track floors to zero,
 * and CSS Grid treats a zero auto-fill repetition count as one, so the result is
 * clamped to one.
 */
export function homeNodeColumns(gridWidth: number, gap: number): number {
  return Math.max(1, Math.floor((gridWidth + gap) / (HOME_NODE_TRACK + gap)))
}

/**
 * Issue #232: Home keeps one toolbar row — the Network pills, the Sort & filter
 * entry, the card/list choice, and the search control — and the controls behind
 * the Sort & filter entry are not in the row and not in the tab walk until the
 * reader opens the surface that holds them. These helpers open a surface, and
 * every spec that reads or changes a control behind one uses them first.
 * Issue #241 gave that search control its own two shapes, so the helpers below
 * also read and open the one the toolbar in front of them shows.
 */
export const homeFilterEntry = (page: Page) => page.getByRole('button', { name: /^Sort & filter/ })
export const homeSearchEntry = (page: Page) => page.getByRole('button', { name: 'Search Active Nodes' })
export const homeFilterSurface = (page: Page) => page.getByRole('dialog', { name: 'Sort and filters' })
export const homeSearchSurface = (page: Page) => page.getByRole('dialog', { name: 'Search Active Nodes' })

/**
 * Issue #241: the row's own search field — the compact field Home shows where
 * the toolbar has the width for one, with the same Clear search action beside
 * it. It is in the DOM at every width; what a narrower toolbar displays instead
 * is the entry that opens that same field, so a spec reads the shape in force
 * from the DOM rather than restating the stylesheet's own breakpoint. Exactly
 * one shape is ever displayed, which is why the shared role query below still
 * matches one field.
 */
export const homeSearchInline = (page: Page) => page.locator('[data-slot="home-search-field"]')

/** The slot the row keeps for that control: one flex item of its own width, which
 *  takes whatever the controls beside it leave over and shrinks to what is left
 *  where the row is narrower than the four of them need. */
export const homeSearchSlot = (page: Page) => page.locator('[data-slot="home-search-slot"]')

/**
 * Issue #241: the least room that shape can be read in — the field's readable
 * 13rem plus its 44px Clear search action and the 4px between them. emerald.css
 *  states it once as the 16rem its width query asks for; a spec that works the
 *  row's own room out for itself uses this to say which shape that room has
 *  earned.
 */
export const HOME_SEARCH_TRACK = 16 * 16

/** Which of the row's two search shapes this toolbar gives a reader. */
export const homeToolbarShowsField = (page: Page) => homeSearchInline(page).isVisible()

/** The reader's field, whichever shape this toolbar shows: the row's own field,
 *  or — opening the entry first — the field that entry holds. */
export async function homeSearchField(page: Page) {
  // Which shape the row gives is a question about a laid-out row, so this read
  // waits for the row's search control to be on screen first: straight after a
  // navigation the toolbar may not be painted yet, and a shape read from that
  // frame would send the reader to an entry this row is not showing.
  await expect(homeSearchSlot(page)).toBeVisible()
  if (await homeToolbarShowsField(page)) return homeSearchInline(page)
  const surface = homeSearchSurface(page)
  if (!(await surface.isVisible())) await homeSearchEntry(page).click()
  await expect(surface).toBeVisible()
  return surface.getByRole('searchbox', { name: 'Search Active Nodes' })
}

/** Open the Sort & filter surface if it is closed and return it. */
export async function openHomeFilters(page: Page) {
  const surface = homeFilterSurface(page)
  await expect(homeFilterEntry(page)).toBeVisible()
  if (!(await surface.isVisible())) await homeFilterEntry(page).click()
  await expect(surface).toBeVisible()
  return surface
}

/** The Home search field: the row's own field where the toolbar shows one, and
 *  otherwise the field inside the entry this opens. */
export async function openHomeSearch(page: Page) {
  return homeSearchField(page)
}

/** The Sort order, read from the surface the entry holds. */
export async function openHomeSort(page: Page) {
  return (await openHomeFilters(page)).getByRole('combobox', { name: 'Sort', exact: true })
}

/** The Server Health filter, read from the surface the entry holds. */
export async function openHomeHealth(page: Page) {
  return (await openHomeFilters(page)).getByRole('combobox', { name: 'Health filter' })
}

/** The Server Validator status filter, read from the surface the entry holds. */
export async function openHomeValidator(page: Page) {
  return (await openHomeFilters(page)).getByRole('combobox', { name: 'Validator status filter' })
}

/** Close an open toolbar surface the way a keyboard reader does. */
export async function closeHomeSurface(page: Page) {
  await page.keyboard.press('Escape')
}

/** The document must never overflow the viewport horizontally. */
export async function expectNoHorizontalOverflow(page: Page) {
  const { overflow, offenders } = await page.evaluate(() => {
    const vw = document.documentElement.clientWidth || window.innerWidth
    const offenders: string[] = []
    let overflow = Math.max(0, document.documentElement.scrollWidth - vw)
    const navToggle = document.querySelector<HTMLElement>('[data-slot="admin-nav-toggle"]')
    const mobileAdminDrawerClosed = Boolean(
      navToggle &&
      getComputedStyle(navToggle).display !== 'none' &&
      navToggle.getAttribute('aria-expanded') !== 'true',
    )
    for (const el of document.querySelectorAll<HTMLElement>('*')) {
      const style = getComputedStyle(el)
      const rect = el.getBoundingClientRect()
      if (style.display === 'none' || style.visibility === 'hidden' || rect.width === 0 || rect.height === 0) continue
      if (mobileAdminDrawerClosed && el.closest('[data-slot="admin-nav"]')) continue
      let clippedByAncestor = false
      for (let parent = el.parentElement; parent; parent = parent.parentElement) {
        const overflowX = getComputedStyle(parent).overflowX
        if (overflowX === 'auto' || overflowX === 'scroll' || overflowX === 'hidden' || overflowX === 'clip') {
          clippedByAncestor = true
          break
        }
      }
      if (clippedByAncestor) continue
      const leftOverflow = Math.max(0, -rect.left)
      const rightOverflow = Math.max(0, rect.right - vw)
      if (leftOverflow > 0.5 || rightOverflow > 0.5) {
        overflow = Math.max(overflow, leftOverflow, rightOverflow)
        offenders.push(
          `${el.tagName.toLowerCase()}.${String(el.className).slice(0, 60)} ` +
            `[left=${Math.round(rect.left)} width=${Math.round(rect.width)}] ` +
            `"${(el.textContent ?? '').trim().replace(/\s+/g, ' ').slice(0, 60)}"`,
        )
      }
    }
    return {
      overflow,
      offenders: offenders.slice(0, 10),
    }
  })
  expect(
    overflow,
    `page must not overflow horizontally: ${offenders.join(' | ')}`,
  ).toBeLessThanOrEqual(0)
}

/** Every metric row inside a surface keeps the muted label and the value on one
 *  line, with the value's right edge meeting the row's right edge. A progress
 *  track always spans the full row (issue #140). Returns the offending rows as
 *  the failure payload. */
export async function expectMetricRowsAligned(scope: Locator) {
  const offenders = await scope.locator('[data-slot="metric-row"]').evaluateAll((rows) =>
    rows.flatMap((row) => {
      const label = row.querySelector('[data-slot="metric-row-label"]')
      const value = row.querySelector('[data-slot="metric-row-value"]')
      if (!label || !value) return ['a metric row is missing its label or value']
      const labelBox = label.getBoundingClientRect()
      const valueBox = value.getBoundingClientRect()
      const rowBox = row.getBoundingClientRect()
      const progress = row.querySelector('[data-slot="progress-thin"]')
      const progressFullWidth = progress === null || Math.abs(progress.getBoundingClientRect().width - rowBox.width) <= 1.5
      const sameLine = Math.abs(labelBox.top - valueBox.top) <= 8
      const valueRightAligned = Math.abs(valueBox.right - rowBox.right) <= 1.5
      const valueRightOfLabel = valueBox.left >= labelBox.right - 1
      return sameLine && valueRightAligned && valueRightOfLabel && progressFullWidth
        ? []
        : [`"${(row.textContent ?? '').replace(/\s+/g, ' ').trim()}" sameLine=${sameLine} rightAligned=${valueRightAligned} rightOfLabel=${valueRightOfLabel} fullTrack=${progressFullWidth}`]
    }),
  )
  expect(offenders, 'every metric row keeps its label and value on one aligned line without overflow').toEqual([])
}

/** Home's three resource columns (#237) keep the muted short label at the left
 *  of their cell and the tabular value flush with the cell's right edge. A value
 *  too wide to share its label's line (an unattested one, or a very long ratio)
 *  takes its own right-aligned line instead of overflowing, clipping or being
 *  shrunk, so the geometry is checked as an ordered, right-aligned, unclipped
 *  pair rather than as a single line. Returns the offending cells as the
 *  failure payload. */
export async function expectResourceColumnsAligned(scope: Locator) {
  const offenders = await scope.locator('[data-slot="resource-cell"]').evaluateAll((cells) =>
    cells.flatMap((cell) => {
      const label = cell.querySelector('[data-slot="resource-label"]')
      const value = cell.querySelector('[data-slot="resource-value"]')
      if (!label || !value) return ['a resource cell is missing its label or value']
      const labelBox = label.getBoundingClientRect()
      const valueBox = value.getBoundingClientRect()
      const cellBox = cell.getBoundingClientRect()
      const sameLine = Math.abs(labelBox.top - valueBox.top) <= 8
      const labelLeft = Math.abs(labelBox.left - cellBox.left) <= 1.5
      const valueRightAligned = Math.abs(valueBox.right - cellBox.right) <= 1.5
      const ordered = sameLine ? valueBox.left >= labelBox.right - 1 : valueBox.top > labelBox.top
      const unclipped = value.scrollWidth <= value.clientWidth + 1 && label.scrollWidth <= label.clientWidth + 1
      return labelLeft && valueRightAligned && ordered && unclipped
        ? []
        : [`"${(cell.textContent ?? '').replace(/\s+/g, ' ').trim()}" labelLeft=${labelLeft} rightAligned=${valueRightAligned} ordered=${ordered} unclipped=${unclipped} sameLine=${sameLine}`]
    }),
  )
  expect(offenders, 'every resource column keeps its label and value ordered, right-aligned and unclipped').toEqual([])
}

/** Home's three resource columns (#237) read inside the region that owns them:
 *  one short label per column (the full source name stays the label's title and
 *  the bar's accessible name) and, when the caller knows the fixture, the
 *  right-aligned values the columns publish. */
export async function expectResourceColumns(scope: Locator, values?: string[]) {
  const region = scope.locator('[data-slot="node-resource-region"]')
  await expect(region.locator('[data-slot="resource-label"]')).toHaveText(['CPU', 'Mem', 'Disk'])
  if (values) await expect(region.locator('[data-slot="resource-value"]')).toHaveText(values)
}

/** Wait until every finite animation and transition on the page has finished.
 *
 * Geometry contracts (44px targets, row heights, track counts) describe the
 * page at rest. The Home Node cards play a staggered entrance (issue #278:
 * `translateY(8px) scale(0.985)` -> none, up to 250ms delay + 220ms) whenever
 * the grid mounts or a Network/filter/Sort change remounts it, so a box read
 * during that entrance is a transient frame, not the layout under test (a 44px
 * link reads 43.3px at the first keyframe). Infinite animations (spinners,
 * pulses) never finish and are ignored. Polled every animation frame, so a
 * remount that starts a fresh entrance is waited for too. */
export async function waitForAnimationsToSettle(page: Page) {
  await page.waitForFunction(() => document.getAnimations().every((animation) => {
    if (animation.playState !== 'running' && !animation.pending) return true
    return animation.effect?.getComputedTiming().endTime === Infinity
  }))
}

/** Wait until Home has finished starting, so its layout no longer moves.
 *
 * Three startup lines sit above the overview and leave once their answer
 * arrives: "Starting Home…" (the first Networks read), "Checking server
 * status…" (the first liveness probe, 46px) and "Connecting to live updates"
 * (the SSE stream, 24px). Together they shift everything below by about 100px
 * up to ~350ms after load, later on a loaded CI runner, so a geometry read or a
 * pointer target taken before they leave lands on a different layout from the
 * next one (issues #297, #299). Then waits for animations to settle. */
export async function waitForHomeStarted(page: Page) {
  await expect(page.getByText('Starting Home…', { exact: true })).toHaveCount(0)
  await expect(page.getByText('Checking server status…', { exact: true })).toHaveCount(0)
  await expect(page.locator('[data-realtime-status="connected"]')).toHaveCount(1)
  await waitForAnimationsToSettle(page)
}

/** Every visible control in a fixed-viewport scenario must remain a usable
 * 44px touch target. The selector is intentionally limited to native
 * interactive elements; it does not depend on component implementation
 * classes or private state. Measured at rest (see waitForAnimationsToSettle),
 * and re-read until it holds: a debounced search remounts the Node grid up to
 * 150ms after the keystroke that precedes this check, so its entrance can
 * start after the first settle. A genuinely undersized target never recovers
 * and still fails with the controls it lists. */
export async function expectVisibleInteractiveTargets(page: Page) {
  await expect.poll(async () => {
    await waitForAnimationsToSettle(page)
    return undersizedInteractiveTargets(page)
  }, { message: 'visible interactive controls must have hit-tested targets of at least 44px' }).toEqual([])
}

function undersizedInteractiveTargets(page: Page) {
  return page.locator('a[href],button,input,select,textarea,summary').evaluateAll((elements) =>
    elements.flatMap((element) => {
      const html = element as HTMLElement
      const style = getComputedStyle(html)
      const rect = html.getBoundingClientRect()
      if (
        style.display === 'none' ||
        style.visibility === 'hidden' ||
        rect.width === 0 ||
        rect.height === 0 ||
        (html instanceof HTMLInputElement && html.type === 'hidden')
      ) return []
      let hitHeight = rect.height
      if (html.matches('.compact-tabs [data-slot="tabs-trigger"]')) {
        const pseudo = getComputedStyle(html, '::before')
        const top = rect.top + parseFloat(pseudo.top)
        const bottom = rect.bottom - parseFloat(pseudo.bottom)
        // Horizontal tab scrolling intentionally clips offscreen controls;
        // measure the visible part and require it to hit the actual trigger.
        const scroller = html.closest('.overflow-x-auto')!.getBoundingClientRect()
        const left = Math.max(rect.left, scroller.left)
        const right = Math.min(rect.right, scroller.right)
        // Partially scrolled-out tabs are exercised after scrollIntoView in
        // emerald-refinement.spec.ts, not counted as fully exposed targets.
        if (right - left < rect.width - 1) return []
        // The viewport is the second edge a padded band can run past: the
        // toolbar row sits close to the fold on a 360x800 phone, where the band
        // loses its last pixel and the probe below reads whatever is behind it.
        // A control the viewport clips is not fully exposed here either, and the
        // same row is measured in full once the page is scrolled to it. Only a
        // band that already declares the 44px its control promises is excused:
        // one that is genuinely too short still falls through and fails below.
        if (bottom - top >= 44 && (top < 0 || bottom > window.innerHeight)) return []
        const x = (left + right) / 2
        if (html.contains(document.elementFromPoint(x, top + 1)) && html.contains(document.elementFromPoint(x, bottom - 1))) hitHeight = bottom - top
      }
      // Chromium reports getBoundingClientRect() through float32, so an exact
      // 44px box can read as 43.999996. Round to whole pixels before comparing:
      // a genuinely undersized target loses whole pixels, not fractions of one.
      return Math.round(rect.width) < 44 || Math.round(hitHeight) < 44
        ? [`${html.tagName.toLowerCase()} ${html.textContent?.trim() || html.getAttribute('aria-label') || ''} (${rect.width.toFixed(1)}x${rect.height.toFixed(1)}, hit ${hitHeight.toFixed(1)})`]
        : []
    }),
  )
}

/** Simulate browser zoom by applying its equivalent reduced CSS viewport. */
export async function setPageZoom(page: Page, factor: number) {
  const viewport = page.viewportSize()
  if (!viewport || factor <= 0) throw new Error('a positive viewport and zoom factor are required')
  const minimumReflowWidth = 320
  await page.setViewportSize({
    width: Math.max(minimumReflowWidth, Math.floor(viewport.width / factor)),
    height: Math.max(minimumReflowWidth, Math.floor(viewport.height / factor)),
  })
  // A canvas resizes through ResizeObserver after layout, rather than in the
  // viewport command itself. Wait for that actual rendering cycle before the
  // caller measures reflow; persistent overflow still fails its assertion.
  await page.evaluate(() => new Promise<void>(resolve => {
    requestAnimationFrame(() => requestAnimationFrame(() => resolve()))
  }))
}

/** Assert the currently focused element has a visible focus indicator. */
export async function expectFocusedElementHasVisibleFocus(page: Page) {
  const focus = await page.evaluate(() => {
    const element = document.activeElement
    if (!(element instanceof HTMLElement)) return null
    const style = getComputedStyle(element)
    return {
      focusVisible: element.matches(':focus-visible'),
      outlineWidth: parseFloat(style.outlineWidth),
    }
  })
  expect(focus, 'an element must be focused').not.toBeNull()
  expect(focus!.focusVisible, 'focused element must match :focus-visible').toBe(true)
  expect(focus!.outlineWidth, 'focus must be visibly outlined').toBeGreaterThan(0)
}

/**
 * Compare a computed colour by value rather than by notation.
 *
 * Chrome preserves the specified colour space, so an expectation written as
 * rgba(255, 255, 255, 0.6) and a value derived from Emerald's oklch token
 * (bg-background/60) come back as oklab(1 0 0 / 0.6): the same colour, spelled
 * differently, which toHaveCSS reports as a mismatch. Both sides are resolved to
 * sRGB components through a 1x1 canvas here, so the assertion still pins the
 * exact colour and alpha. A notation the canvas rejects samples as
 * [-1, -1, -1, -1] and fails loudly rather than passing by accident.
 */
export async function expectComputedColor(locator: Locator, property: string, expected: string) {
  // Poll rather than read once: these surfaces transition (150ms on the card
  // surface), and a single read catches the interpolated value mid-transition
  // exactly the way toHaveCSS would not.
  try {
    await expect
    .poll(
      async () => {
        const actual = await locator.evaluate(
          (element, prop) => getComputedStyle(element).getPropertyValue(prop).trim(),
          property,
        )
        return locator.evaluate(
    (_element, pair) => {
      const sample = (input: string): number[] => {
        const canvas = document.createElement('canvas')
        canvas.width = 1
        canvas.height = 1
        const context = canvas.getContext('2d')
        if (!context) return [-1, -1, -1, -1]
        context.fillStyle = '#010203'
        context.fillStyle = input
        if (context.fillStyle === '#010203' && input.trim().toLowerCase() !== '#010203') {
          return [-1, -1, -1, -1]
        }
        context.clearRect(0, 0, 1, 1)
        context.fillRect(0, 0, 1, 1)
        return Array.from(context.getImageData(0, 0, 1, 1).data)
      }
      // Canonicalise every colour token in the value, not just whole-value
      // colours, so a box-shadow written with rgba() and the same shadow
      // derived from an oklch token compare equal while the geometry (offsets,
      // blur, spread) still has to match exactly. A token the canvas rejects is
      // left as written, so an unknown notation fails instead of passing.
      const canonical = (input: string) =>
        input.replace(
          /(?:rgba?|oklab|oklch|hsla?|hwb|lab|lch|color)\([^()]*\)|#[0-9a-fA-F]{3,8}\b/g,
          (token) => {
            const px = sample(token)
            return px.some((component) => component < 0) ? token : 'rgba(' + px.join(',') + ')'
          },
        )
      const left = canonical(pair[0])
      const right = canonical(pair[1])
      if (left === right) return true
      // Fall back to component comparison for a bare colour with rounding. The
      // canvas stores premultiplied alpha, so an identical colour written in two
      // notations can come back two units apart in RGB (oklab(1 0 0 / 0.5) reads
      // 253 while rgba(255,255,255,0.5) reads 255). Two of 255 still pins the
      // colour far tighter than any real surface regression.
      const leftPx = sample(pair[0])
      const rightPx = sample(pair[1])
      return (
        leftPx.length === rightPx.length &&
        leftPx.every((component, index) => Math.abs(component - rightPx[index]) <= 2)
      )
    },
    [actual, expected] as [string, string],
  )
      },
      { timeout: 5000 },
    )
    .toBe(true)
  } catch {
    // Say what the element actually painted: without this the caller cannot tell
    // which card, or which surface tier, regressed.
    const detail = await locator.evaluate(
      (element, prop) => element.tagName.toLowerCase()
        + (element.getAttribute('data-slot') ? '[data-slot=' + element.getAttribute('data-slot') + ']' : '')
        + ' ' + prop + ' = ' + getComputedStyle(element).getPropertyValue(prop).trim(),
      property,
    )
    throw new Error(detail + ', expected ' + expected)
  }
}

/**
 * Assert a hover lift by its effect rather than by its mechanism. Tailwind v4
 * expresses translate-* through the individual 'translate' property, while v3
 * emitted a transform matrix; both are a 2px lift. The vertical offset is read
 * from whichever mechanism is in play, so the assertion still pins the exact
 * distance.
 */
export async function expectLiftedUp(locator: Locator, pixels: number) {
  await expect
    .poll(
      async () =>
        locator.evaluate((element, expected) => {
          const style = getComputedStyle(element)
          const matrix = style.transform.match(/^matrix\(([^)]+)\)$/)
          const matrixY = matrix ? Number(matrix[1].split(',')[5]) : null
          if (matrixY != null && Number.isFinite(matrixY)) return Math.abs(matrixY + expected) < 0.5
          const translate = style.translate.match(/^(-?[\d.]+)px(?:\s+(-?[\d.]+)px)?$/)
          if (translate) {
            const y = translate[2] == null ? 0 : Number(translate[2])
            return Math.abs(y + expected) < 0.5
          }
          return false
        }, pixels),
      { message: () => 'the element is lifted by ' + pixels + 'px on hover', timeout: 5000 },
    )
    .toBe(true)
}

/** Fetch a route's upstream response and hand it to `apply`, ignoring
 *  in-flight disposal errors when `page.reload()` or test teardown aborts the
 *  request mid-flight. */
export async function handleRouteFetch(
  route: Route,
  apply: (response: APIResponse) => Promise<void>,
): Promise<void> {
  try {
    const response = await route.fetch()
    await apply(response)
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error)
    if (
      message.includes('Response has been disposed') ||
      message.includes('Test ended') ||
      message.includes('Target page, context or browser has been closed') ||
      message.includes('Route is already handled')
    ) {
      return
    }
    throw error
  }
}

/** Canonical second-precision instants (the Server's own timestamp format),
 * each `seconds` before one now fixed when the clock is made. A series written
 * across a second boundary keeps the spacing it was given, so five minutes
 * apart is a 300s cadence and never 301s (issue #298). */
export function canonicalClock(): (seconds: number) => string {
  const now = Math.floor(Date.now() / 1000) * 1000
  return (seconds) => new Date(now - seconds * 1000).toISOString().replace(/\.\d{3}Z$/, 'Z')
}
