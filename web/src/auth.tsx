import { createContext, useCallback, useContext, useEffect, useState, type ReactNode } from "react";
import { api, closeEvents, onSignedOut, type AuthState, type Me, type Perm } from "./api";

type Ctx = { me: Me; can: (p: Perm) => boolean; refresh: () => Promise<void>; signOut: () => Promise<void> };

const MeContext = createContext<Ctx | null>(null);

export function useMe() {
  const ctx = useContext(MeContext);
  if (!ctx) throw new Error("useMe outside AuthGate");
  return ctx;
}

/** Shows `signedOut` until berthd confirms a session, then renders `children` with the user in context. */
export function AuthGate({ signedOut, children }: { signedOut: (s: AuthState, done: () => void) => ReactNode; children: ReactNode }) {
  const [state, setState] = useState<AuthState | null>(null);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    try {
      setState(await api.state());
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, []);

  useEffect(() => {
    refresh();
    return onSignedOut(() => {
      closeEvents();
      refresh();
    });
  }, [refresh]);

  const signOut = useCallback(async () => {
    await api.logout().catch(() => {});
    closeEvents();
    await refresh();
  }, [refresh]);

  if (!state) {
    return <div className="gate d">{error ? <span className="r">{error}</span> : "connecting…"}</div>;
  }
  if (!state.user) return <>{signedOut(state, refresh)}</>;
  const me = state.user;
  return (
    <MeContext.Provider value={{ me, can: (p) => me.perms.includes(p), refresh, signOut }}>{children}</MeContext.Provider>
  );
}
