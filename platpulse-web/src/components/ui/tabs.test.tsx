import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, expect, it } from 'vitest'
import { Tabs, TabsList, TabsTrigger } from './tabs'

afterEach(cleanup)

it('styles Radix state and orientation, not Reka attributes', () => {
  render(
    <Tabs defaultValue="a" orientation="vertical">
      <TabsList>
        <TabsTrigger value="a">Alpha</TabsTrigger>
        <TabsTrigger value="b">Beta</TabsTrigger>
      </TabsList>
    </Tabs>,
  )
  expect(screen.getByRole('tab', { name: 'Alpha' }).getAttribute('data-state')).toBe('active')
  expect(screen.getByRole('tab', { name: 'Alpha' }).className).toContain('data-[state=active]:bg-background')
  expect(screen.getByRole('tablist').className).toContain('group-data-[orientation=vertical]/tabs:flex-col')
})

it('vertical Radix keyboard navigation skips disabled triggers and moves selection with focus', async () => {
  render(
    <Tabs defaultValue="a" orientation="vertical">
      <TabsList>
        <TabsTrigger value="a">Alpha</TabsTrigger>
        <TabsTrigger value="disabled" disabled>Unavailable</TabsTrigger>
        <TabsTrigger value="b">Beta</TabsTrigger>
      </TabsList>
    </Tabs>,
  )
  const first = screen.getByRole('tab', { name: 'Alpha' })
  const second = screen.getByRole('tab', { name: 'Beta' })
  first.focus()
  fireEvent.keyDown(first, { key: 'ArrowDown' })
  await waitFor(() => expect(document.activeElement).toBe(second))
  expect(second.getAttribute('data-state')).toBe('active')
  fireEvent.keyDown(second, { key: 'Home' })
  await waitFor(() => expect(document.activeElement).toBe(first))
  expect(first.getAttribute('data-state')).toBe('active')
})

it('positions the line-variant indicator flush inside TabsList without clipping', () => {
  render(
    <Tabs defaultValue="overview">
      <TabsList variant="line">
        <TabsTrigger value="overview">Overview</TabsTrigger>
        <TabsTrigger value="history">History</TabsTrigger>
      </TabsList>
    </Tabs>,
  )

  const list = screen.getByRole('tablist')
  const trigger = screen.getByRole('tab', { name: 'Overview' })

  expect(list.className).not.toContain('h-9')
  expect(list.className).not.toContain('tabs:h-11')
  expect(trigger.className).toContain('after:bottom-0')
  expect(trigger.className).not.toContain('after:bottom-[-5px]')
  expect(trigger.className).toContain('emerald')
})

it('keeps horizontal default TabsList aligned at 44px height alongside sibling controls', () => {
  render(
    <Tabs defaultValue="card">
      <TabsList>
        <TabsTrigger value="card">Cards</TabsTrigger>
        <TabsTrigger value="list">List</TabsTrigger>
      </TabsList>
    </Tabs>,
  )

  expect(screen.getByRole('tablist').className).toContain('group-data-[orientation=horizontal]/tabs:h-11')
})
