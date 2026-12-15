import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { ThemeProvider } from '../theme/ThemeProvider'
import LoginPage from './LoginPage'

const useAuthMock = vi.fn()

vi.mock('../auth/AuthContext', () => ({
  useAuth: () => useAuthMock(),
}))

afterEach(() => {
  cleanup()
  vi.clearAllMocks()
})

describe('LoginPage', () => {
  it('shows a centered spinner while auth state is loading', () => {
    useAuthMock.mockReturnValue({
      status: { state: 'loading' },
      login: vi.fn(),
    })

    render(
      <ThemeProvider>
        <MemoryRouter initialEntries={['/login']}>
          <Routes>
            <Route path="/login" element={<LoginPage />} />
          </Routes>
        </MemoryRouter>
      </ThemeProvider>,
    )

    expect(screen.getByRole('status')).toBeTruthy()
  })

  it('toggles password visibility via a button after the password input and formats failed login copy', async () => {
    const login = vi.fn().mockRejectedValue(new Error('invalid'))
    useAuthMock.mockReturnValue({
      status: { state: 'guest' },
      login,
    })

    render(
      <ThemeProvider>
        <MemoryRouter initialEntries={['/login']}>
          <Routes>
            <Route path="/login" element={<LoginPage />} />
          </Routes>
        </MemoryRouter>
      </ThemeProvider>,
    )

    const usernameInput = screen.getByLabelText('Username') as HTMLInputElement
    const passwordInput = screen.getByLabelText('Password') as HTMLInputElement
    const toggleBtn = screen.getByRole('button', { name: 'Show password' })

    expect(passwordInput.type).toBe('password')
    expect(
      passwordInput.compareDocumentPosition(toggleBtn) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy()

    fireEvent.click(toggleBtn)
    expect(passwordInput.type).toBe('text')
    expect(screen.getByRole('button', { name: 'Hide password' })).toBeTruthy()

    fireEvent.change(usernameInput, { target: { value: 'admin' } })
    fireEvent.change(passwordInput, { target: { value: 'secret' } })
    fireEvent.click(screen.getByRole('button', { name: 'Sign in' }))

    await waitFor(() => {
      expect(screen.getByText('Login failed; try again.')).toBeTruthy()
    })
  })
})
