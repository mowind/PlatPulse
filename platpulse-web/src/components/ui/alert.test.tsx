import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { Alert, AlertDescription, alertVariants } from './alert'
import { ADMIN_ROW } from '../AdminPage'

afterEach(cleanup)

describe('Alert variants and Admin row hover', () => {
  it('supports default, destructive, warning, success, and info variants', () => {
    expect(alertVariants({ variant: 'warning' })).toContain('text-warning-text')
    expect(alertVariants({ variant: 'success' })).toContain('text-success-text')
    expect(alertVariants({ variant: 'info' })).toContain('text-sky-700')
    expect(alertVariants({ variant: 'destructive' })).toContain('text-destructive-text')

    render(
      <>
        <Alert variant="warning"><AlertDescription>Warn copy</AlertDescription></Alert>
        <Alert variant="success"><AlertDescription>Success copy</AlertDescription></Alert>
        <Alert variant="info"><AlertDescription>Info copy</AlertDescription></Alert>
      </>,
    )
    expect(screen.getAllByRole('alert')).toHaveLength(3)
    expect(ADMIN_ROW).toContain('hover:bg-muted/40')
  })
})
