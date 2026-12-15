import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { Button, buttonVariants } from './button'
import { Input, Select } from './input'

afterEach(cleanup)

describe('Button and Input desktop density hierarchy', () => {
  it('differentiates desktop visual heights via transparent vertical borders while keeping 44px hit boxes', () => {
    expect(buttonVariants({ size: 'xs' })).toContain('min-h-11')
    expect(buttonVariants({ size: 'xs' })).toContain('lg:border-y-[8px]')
    expect(buttonVariants({ size: 'sm' })).toContain('lg:border-y-[6px]')
    expect(buttonVariants({ size: 'default' })).toContain('lg:border-y-[4px]')
    expect(buttonVariants({ size: 'lg' })).toContain('lg:border-y-[2px]')
    expect(buttonVariants({ size: 'icon-xs' })).toContain('lg:border-[8px]')
    expect(buttonVariants({ size: 'icon-sm' })).toContain('lg:border-[6px]')
    expect(buttonVariants({ size: 'icon' })).toContain('lg:border-[4px]')
    expect(buttonVariants({ size: 'icon-lg' })).toContain('lg:border-[2px]')
    expect(buttonVariants({ variant: 'outline' })).toContain('before:border-border')

    render(
      <>
        <Button size="sm">Compact Action</Button>
        <Input aria-label="Search host" />
        <Select aria-label="Filter scope">
          <option value="all">All</option>
        </Select>
      </>,
    )

    const input = screen.getByRole('textbox', { name: 'Search host' })
    expect(input.className).toContain('min-h-11')
    expect(input.className).toContain('lg:border-y-[4px]')
    expect(input.className).toContain('lg:bg-clip-padding')

    const select = screen.getByRole('combobox', { name: 'Filter scope' })
    expect(select.className).toContain('min-h-11')
    expect(select.className).toContain('lg:border-y-[4px]')
    expect(select.className).toContain('lg:bg-clip-padding')
  })
})
