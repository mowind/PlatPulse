import { useEffect, useRef, useState } from 'react'
import { useAuth } from '../auth/AuthContext'
import { Button } from './ui/button'

/** Sign out of the current human session (design §10.2). A failed
 * revocation keeps the session and shows the failure instead of silently
 * pretending the user signed out. */
export default function SignOutButton() {
  const { logout } = useAuth()
  const [error, setError] = useState<string | null>(null)
  const [signingOut, setSigningOut] = useState(false)
  const inFlightRef = useRef(false)
  const mountedRef = useRef(true)

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
    }
  }, [])

  function handleSignOut() {
    if (inFlightRef.current) return
    inFlightRef.current = true
    setSigningOut(true)
    setError(null)
    void logout()
      .catch(() => {
        if (mountedRef.current) setError('Could not sign out. Try again.')
      })
      .finally(() => {
        inFlightRef.current = false
        if (mountedRef.current) setSigningOut(false)
      })
  }

  return (
    <>
      <Button
        variant="ghost"
        size="sm"
        className="text-muted-foreground hover:text-foreground"
        disabled={signingOut}
        onClick={handleSignOut}
      >
        {signingOut ? 'Signing out…' : 'Sign out'}
      </Button>
      {error && (
        <span className="text-xs text-destructive" role="alert">
          {error}
        </span>
      )}
    </>
  )
}
