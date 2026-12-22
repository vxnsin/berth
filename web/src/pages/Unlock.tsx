import { useEffect, useState } from "react";
import { useAction } from "./Account";

/** How long shown values stay on the screen. */
const OPEN = 2 * 60_000;

/** Asks for the password of the account, then hands it to `load`. */
export function Unlock({ label, load }: { label: string; load: (password: string) => Promise<void> }) {
  const [ask, setAsk] = useState(false);
  const [password, setPassword] = useState("");
  const a = useAction();
  if (!ask)
    return (
      <button type="button" className="btn small" onClick={() => setAsk(true)}>
        {label}
      </button>
    );
  const send = () =>
    a.run(async () => {
      try {
        await load(password);
        setAsk(false);
      } finally {
        setPassword("");
      }
    });
  // Not a form: this can sit inside one.
  return (
    <div className="unlock">
      <input
        type="password"
        value={password}
        onChange={(e) => setPassword(e.target.value)}
        onKeyDown={(e) => {
          if (e.key !== "Enter") return;
          e.preventDefault();
          if (password && !a.busy) send();
        }}
        placeholder="your password"
        aria-label="your password"
        autoComplete="current-password"
        autoFocus
      />
      <button type="button" className="btn small" disabled={a.busy || !password} onClick={send}>
        show
      </button>
      <button type="button" className="btn small" onClick={() => setAsk(false)}>
        cancel
      </button>
      {a.error && <div className="r wrap">{a.error}</div>}
    </div>
  );
}

/** Something secret that hides itself again. */
export function useShown<T>() {
  const [shown, setShown] = useState<T | null>(null);
  useEffect(() => {
    if (shown === null) return;
    const id = setTimeout(() => setShown(null), OPEN);
    return () => clearTimeout(id);
  }, [shown]);
  return [shown, setShown] as const;
}
