import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { Tabs, TabsContent, TabsList, TabsTrigger } from './tabs'

afterEach(cleanup)

describe('Tabs', () => {
  it('anchors horizontal line-variant active indicator at bottom-0 with Emerald accent', () => {
    render(
      <Tabs defaultValue="overview">
        <TabsList variant="line" aria-label="Detail sections">
          <TabsTrigger value="overview">Overview</TabsTrigger>
          <TabsTrigger value="history">History</TabsTrigger>
        </TabsList>
        <TabsContent value="overview">Overview body</TabsContent>
        <TabsContent value="history">History body</TabsContent>
      </Tabs>,
    )

    const list = screen.getByRole('tablist', { name: 'Detail sections' })
    expect(list.className).toContain('p-0')
    expect(list.className).not.toContain('group-data-[orientation=horizontal]/tabs:h-9')

    const trigger = screen.getByRole('tab', { name: 'Overview' })
    expect(trigger.className).toContain('group-data-[orientation=horizontal]/tabs:after:bottom-0')
    expect(trigger.className).not.toContain('after:bottom-[-5px]')
    expect(trigger.className).toContain('after:bg-emerald-600')
    expect(trigger.className).toContain('dark:after:bg-emerald-400')
    expect(trigger.className).toContain('group-data-[variant=line]/tabs-list:data-[state=active]:text-emerald-700')
    expect(trigger.className).toContain('dark:group-data-[variant=line]/tabs-list:data-[state=active]:text-emerald-400')
  })
})
