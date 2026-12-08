import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import SignOutButton from './SignOutButton'

const logoutMock = vi.fn<() => Promise<void>>()

vi.mock('../auth/AuthContext', () => ({
  useAuth: () => ({ logout: logoutMock }),
}))

afterEach(() => {
  cleanup()
  logoutMock.mockReset()
})

describe('SignOutButton', () => {
  it('prevents duplicate sign-out calls while logout is pending and recovers on error', async () => {
    let rejectLogout: ((reason: Error) => void) | null = null
    logoutMock.mockImplementation(
      () =>
        new Promise<void>((_resolve, reject) => {
          rejectLogout = reject
        }),
    )

    render(<SignOutButton />)
    const button = screen.getByRole('button', { name: 'Sign out' }) as HTMLButtonElement

    fireEvent.click(button)
    fireEvent.click(button)

    expect(logoutMock).toHaveBeenCalledTimes(1)
    expect(button.disabled).toBe(true)
    expect(button.textContent).toBe('Signing out…')

    await act(async () => {
      rejectLogout?.(new Error('network error'))
      await Promise.resolve()
    })

    expect(button.disabled).toBe(false)
    expect(button.textContent).toBe('Sign out')
    expect(screen.getByRole('alert').textContent).toBe('Could not sign out. Try again.')
  })
})
