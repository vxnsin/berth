import { useEffect, useRef, useState } from "react";
import { api, useLive } from "../api";
import { Box } from "../ui";
import { useAction } from "./Account";

/** A newer release, and what a running or failed update has to say. */
export function Update({ admin }: { admin: boolean }) {
  const [busy, setBusy] = useState(false);
  const [ask, setAsk] = useState(false);
  const { data: u, refresh } = useLive(api.update, busy ? 1000 : 60_000);
  const a = useAction();
  const first = useRef<string | null>(null);

  useEffect(() => {
    if (!u) return;
    first.current ??= u.current;
    // A new berthd brings its own dashboard.
    if (u.current !== first.current) location.reload();
    setBusy(u.step !== null);
  }, [u]);

  if (!u || (!u.available && !u.step && !u.error)) return null;
  const v = u.available?.version;
  return (
    <Box title="update" className="a-scan" right={v && <span className="ok">{v} is out</span>}>
      <div className="pad">
        {u.error && <div className="r wrap">{u.error}</div>}
        {a.error && <div className="r wrap">{a.error}</div>}
        {u.step ? (
          <div>
            {u.step}
            <span className="cur">_</span>
          </div>
        ) : (
          u.available && (
            <>
              {u.available.notes && <pre className="notes">{u.available.notes.trim()}</pre>}
              {u.blocked && <div className="d wrap">{u.blocked}</div>}
              <div className="actions">
                {admin && !u.blocked && !ask && (
                  <button className="btn primary" onClick={() => setAsk(true)}>
                    update to {v}
                  </button>
                )}
                {ask && (
                  <>
                    <button
                      className="btn primary"
                      disabled={a.busy}
                      onClick={() =>
                        a.run(async () => {
                          await api.startUpdate(v ?? "");
                          setAsk(false);
                          setBusy(true);
                          refresh();
                        })
                      }
                    >
                      yes, restart berthd as {v}
                    </button>
                    <button className="btn" onClick={() => setAsk(false)}>
                      no
                    </button>
                    <span className="d">containers keep running, the proxy is away for a moment</span>
                  </>
                )}
                {!ask && u.available.url && (
                  <a href={u.available.url} target="_blank" rel="noreferrer" className="btn">
                    on github
                  </a>
                )}
              </div>
            </>
          )
        )}
      </div>
    </Box>
  );
}
