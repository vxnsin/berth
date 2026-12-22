import { useEffect, useState } from "react";
import { addressOf, api, useLive, type App } from "../api";
import { useMe } from "../auth";
import { Mosaic } from "../Mosaic";
import { Link } from "../router";
import { Box, Status, duration } from "../ui";
import { NewImages } from "./Images";
import { Ports } from "./Ports";
import { Update } from "./Update";

function AppRow({ a, child }: { a: App; child?: boolean }) {
  const address = addressOf(a);
  return (
    <tr>
      <td className={child ? "svc" : undefined}>
        <Link to={`/apps/${a.name}`} className="name">
          {child ? a.service : a.name}
        </Link>
      </td>
      <td>
        <Status value={a.status} />
      </td>
      <td className="m">{a.built ? <span className="d">built from source</span> : a.image}</td>
      <td>
        {address ? (
          <a href={address} target="_blank" rel="noreferrer" className="p">
            {address.replace("http://", "")}
          </a>
        ) : (
          <span className="d">{a.expose === "internal" ? "inside the project" : "no port"}</span>
        )}
      </td>
    </tr>
  );
}

function ProjectRows({ name, apps }: { name: string; apps: App[] }) {
  const up = apps.filter((a) => a.status === "running").length;
  return (
    <>
      <tr className="group">
        <td colSpan={4}>
          <Link to={`/projects/${name}`}>▾ {name}</Link>
          <span className="tag">
            {up}/{apps.length} running
          </span>
        </td>
      </tr>
      {apps.map((a) => (
        <AppRow key={a.name} a={a} child />
      ))}
    </>
  );
}

function Network({ canChange }: { canChange: boolean }) {
  const lan = useLive(api.lan, 15_000);
  const [name, setName] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const l = lan.data;
  if (!l) return null;
  const typed = name ?? l.name;
  const save = async (on: boolean) => {
    setBusy(true);
    setError(null);
    try {
      await api.setLan({ on, name: typed });
      setName(null);
      await lan.refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <Box title="local network" className="a-scan" right={<span className={l.url ? "ok" : "d"}>{l.on ? "open" : "closed"}</span>}>
      <dl className="kv">
        {l.on ? (
          <div>
            <dt>address</dt>
            <dd>
              {l.url && (
                <a href={l.url} className="p">
                  {l.url}
                </a>
              )}{" "}
              <span className="d">{l.addresses.join(", ")}</span>
              {l.renamed && <div className="r">another machine here is already {l.name}.local, choose a different name</div>}
              {l.error && <div className="r wrap">{l.error}</div>}
            </dd>
          </div>
        ) : (
          <div>
            <dt>address</dt>
            <dd className="d">only this machine reaches the dashboard and the apps by name</dd>
          </div>
        )}
      </dl>
      {canChange && (
        <form
          className="form"
          onSubmit={(e) => {
            e.preventDefault();
            save(true);
          }}
        >
          <label>
            <span>name, like berth for berth.local, or a name your router resolves</span>
            <input value={typed} onChange={(e) => setName(e.target.value)} spellCheck={false} required />
          </label>
          {error && <div className="r">{error}</div>}
          <div className="actions">
            <button className="btn" disabled={busy || (l.on && typed === l.name)}>
              {l.on ? "rename" : "open to the network"}
            </button>
            {l.on && (
              <button type="button" className="btn" disabled={busy} onClick={() => save(false)}>
                close
              </button>
            )}
          </div>
        </form>
      )}
    </Box>
  );
}

export function Overview() {
  const { can } = useMe();
  const health = useLive(api.health, 15_000);
  const apps = useLive(api.apps);
  const [now, setNow] = useState(Date.now());
  const [loadedAt, setLoadedAt] = useState(Date.now());
  useEffect(() => setLoadedAt(Date.now()), [health.data]);
  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, []);

  const h = health.data;
  const list = apps.data ?? [];
  const running = list.filter((a) => a.status === "running").length;

  return (
    <>
      <section className="ph">
        <div className="path">
          <span className="r">~</span>/harbor
        </div>
        <div className="hero a-crt">
          <Mosaic word="berth" tile={9} />
        </div>
      </section>

      <Update admin={can("admin")} />
      <Ports onlyClosed />
      <NewImages />

      <div className="grid2">
        <Box title="berthd" className="a-scan">
          <dl className="kv">
            {!h && !health.error && (
              <div>
                <dt>api</dt>
                <dd className="m">
                  connecting<span className="cur">_</span>
                </dd>
              </div>
            )}
            {health.error && (
              <div>
                <dt>api</dt>
                <dd>
                  <span className="r">offline</span> <span className="d">{health.error}</span>
                </dd>
              </div>
            )}
            {h && (
              <>
                <div>
                  <dt>version</dt>
                  <dd>
                    <b>{h.version}</b> <span className="d">{h.target}</span>
                  </dd>
                </div>
                <div>
                  <dt>uptime</dt>
                  <dd>{duration(h.uptime_secs + Math.floor((now - loadedAt) / 1000))}</dd>
                </div>
                <div>
                  <dt>proxy</dt>
                  <dd>
                    {h.edge ? (
                      <a href={h.edge} className="p">
                        {h.edge}
                      </a>
                    ) : (
                      <span className="d">off, apps answer on their ports</span>
                    )}
                  </dd>
                </div>
                <div>
                  <dt>data</dt>
                  <dd className="m wrap">{h.data_dir}</dd>
                </div>
              </>
            )}
          </dl>
        </Box>

        <Box title={h?.runtime.driver ?? "runtime"} className="a-scan">
          <dl className="kv">
            {h && h.runtime.ok && (
              <>
                <div>
                  <dt>engine</dt>
                  <dd>
                    <span className="ok">online</span>
                  </dd>
                </div>
                <div>
                  <dt>version</dt>
                  <dd>
                    {h.runtime.version} <span className="d">{h.runtime.os}</span>
                  </dd>
                </div>
                <div>
                  <dt>apps</dt>
                  <dd>
                    <b>{running}</b> <span className="d">of {list.length} running</span>
                  </dd>
                </div>
              </>
            )}
            {h && !h.runtime.ok && (
              <div>
                <dt>engine</dt>
                <dd>
                  <span className="r">not reachable</span>
                  <div className="d wrap">{h.runtime.error}</div>
                </dd>
              </div>
            )}
            {!h && <div className="d">…</div>}
          </dl>
        </Box>
      </div>

      <Box
        title="apps"
        className="a-scan"
        right={
          can("deploy") && (
            <Link to="/apps/new" className="btn small">
              + new app
            </Link>
          )
        }
      >
        {apps.error && <div className="pad r">{apps.error}</div>}
        {apps.data && list.length === 0 && (
          <div className="pad empty">
            <span className="d">no apps yet.</span>
            {can("deploy") && (
              <>
                {" "}
                <Link to="/apps/new">deploy an image</Link>
                <span className="d"> or run </span>
                <code>berth deploy web --image traefik/whoami --port 80</code>
              </>
            )}
          </div>
        )}
        {list.length > 0 && (
          <table className="tbl">
            <thead>
              <tr>
                <th>name</th>
                <th>status</th>
                <th>image</th>
                <th>address</th>
              </tr>
            </thead>
            <tbody>
              {[...new Set(list.flatMap((a) => (a.project ? [a.project] : [])))].sort().map((p) => (
                <ProjectRows key={p} name={p} apps={list.filter((a) => a.project === p)} />
              ))}
              {list
                .filter((a) => !a.project)
                .map((a) => (
                  <AppRow key={a.name} a={a} />
                ))}
            </tbody>
          </table>
        )}
      </Box>

      <Network canChange={can("admin")} />
    </>
  );
}
