import { useEffect, useState } from "react";
import { Mosaic } from "./Mosaic";

type Health = { version: string; target: string; uptime_secs: number };
type Status = { state: "loading" } | { state: "online"; health: Health; at: number } | { state: "offline" };

function useHealth(): Status {
  const [status, setStatus] = useState<Status>({ state: "loading" });
  useEffect(() => {
    let alive = true;
    const load = async () => {
      try {
        const res = await fetch("/api/health", { cache: "no-store" });
        if (!res.ok) throw new Error(String(res.status));
        const health = (await res.json()) as Health;
        if (alive) setStatus({ state: "online", health, at: Date.now() });
      } catch {
        if (alive) setStatus({ state: "offline" });
      }
    };
    load();
    const id = setInterval(load, 15_000);
    return () => {
      alive = false;
      clearInterval(id);
    };
  }, []);
  return status;
}

function useNow(ms: number) {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), ms);
    return () => clearInterval(id);
  }, [ms]);
  return now;
}

function duration(secs: number) {
  const d = Math.floor(secs / 86400);
  const h = Math.floor((secs % 86400) / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  const pad = (v: number) => String(v).padStart(2, "0");
  return `${d > 0 ? `${d}d ` : ""}${pad(h)}:${pad(m)}:${pad(s)}`;
}

export function App() {
  const status = useHealth();
  const now = useNow(1000);
  const online = status.state === "online";

  return (
    <>
      <header id="bar">
        <div className="grp">
          <span className="logo">berth</span>
          <a className="ws on" href="/">harbor</a>
        </div>
        <span className="mid">{location.host}</span>
        <div className="grp">
          <span className="pill">{online ? `berthd ${status.health.version}` : "berthd"}</span>
          <span className={`pill dot ${status.state}`}>{status.state}</span>
        </div>
      </header>

      <main className="pg">
        <section className="ph">
          <div className="path">
            <span className="r">~</span>/harbor
          </div>
          <div className="hero a-crt">
            <Mosaic word="berth" tile={9} />
          </div>
        </section>

        <section className="box a-scan">
          <div className="tb">
            <i />
            <i />
            <i />
            <span className="t">berthd</span>
          </div>
          <dl className="kv">
            {status.state === "loading" && (
              <div>
                <dt>api</dt>
                <dd className="m">
                  connecting<span className="cur">_</span>
                </dd>
              </div>
            )}
            {status.state === "offline" && (
              <div>
                <dt>api</dt>
                <dd>
                  <span className="r">offline</span> <span className="d">no answer from /api/health</span>
                </dd>
              </div>
            )}
            {online && (
              <>
                <div>
                  <dt>api</dt>
                  <dd>
                    <span className="ok">online</span>
                  </dd>
                </div>
                <div>
                  <dt>version</dt>
                  <dd>
                    <b>{status.health.version}</b>
                  </dd>
                </div>
                <div>
                  <dt>target</dt>
                  <dd className="m">{status.health.target}</dd>
                </div>
                <div>
                  <dt>uptime</dt>
                  <dd>{duration(status.health.uptime_secs + Math.floor((now - status.at) / 1000))}</dd>
                </div>
              </>
            )}
          </dl>
        </section>
      </main>

      <div id="crt" aria-hidden="true" />
    </>
  );
}
