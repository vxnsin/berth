import { useEffect, useRef, useState } from "react";
import { api, useEvents, useLive, type Job } from "../api";
import { Link, navigate } from "../router";
import { useMe } from "../auth";
import { Box, JobView, Status, ago } from "../ui";

const MAX_LOG_CHARS = 200_000;

function useLogs(name: string, enabled: boolean, key: string) {
  const [text, setText] = useState("");
  const [state, setState] = useState<"idle" | "live" | "ended" | "none">("idle");
  useEffect(() => {
    if (!enabled) return;
    const ctrl = new AbortController();
    setText("");
    (async () => {
      try {
        const res = await fetch(`/api/apps/${encodeURIComponent(name)}/logs?follow=true&tail=300`, { signal: ctrl.signal });
        if (!res.ok || !res.body) {
          setState("none");
          return;
        }
        setState("live");
        const reader = res.body.getReader();
        const dec = new TextDecoder();
        for (;;) {
          const { value, done } = await reader.read();
          if (done) break;
          const chunk = dec.decode(value, { stream: true });
          setText((t) => {
            const next = t + chunk;
            return next.length > MAX_LOG_CHARS ? next.slice(next.length - MAX_LOG_CHARS) : next;
          });
        }
        setState("ended");
      } catch {
        if (!ctrl.signal.aborted) setState("ended");
      }
    })();
    return () => ctrl.abort();
  }, [name, enabled, key]);
  return { text, state };
}

export function AppDetail({ name, jobParam }: { name: string; jobParam: number | null }) {
  const { can } = useMe();
  const app = useLive(() => api.app(name), 5_000);
  const [job, setJob] = useState<Job | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const logBox = useRef<HTMLPreElement>(null);
  const stick = useRef(true);

  useEffect(() => {
    api
      .jobs()
      .then((jobs) => {
        const mine = jobs.filter((j) => j.app === name);
        setJob((jobParam ? mine.find((j) => j.id === jobParam) : null) ?? mine[0] ?? null);
      })
      .catch(() => {});
  }, [name, jobParam]);

  useEvents({
    job: (j) => {
      if (j.app !== name) return;
      setJob((cur) => (!cur || j.id >= cur.id ? j : cur));
      if (j.state !== "running") app.refresh();
    },
  });

  const a = app.data;
  const hasContainer = !!a?.container;
  const logKey = `${a?.container ?? ""}|${job?.state === "ok" ? job.id : ""}`;
  const logs = useLogs(name, hasContainer && can("logs"), logKey);

  useEffect(() => {
    const el = logBox.current;
    if (el && stick.current) el.scrollTop = el.scrollHeight;
  }, [logs.text]);

  const run = async (fn: () => Promise<{ job: number }>) => {
    setError(null);
    try {
      await fn();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const remove = async () => {
    setError(null);
    try {
      await api.remove(name);
      navigate("/");
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const busy = job?.state === "running";

  return (
    <>
      <section className="ph">
        <div className="path">
          <span className="r">~</span>/<Link to="/">harbor</Link>/{name}
        </div>
        <h1 className="gl">
          {name} {a && <Status value={a.status} />}
        </h1>
        {a && <p className="lead">{a.image}</p>}
      </section>

      {app.error && !a && <div className="r">{app.error}</div>}

      {a && (
        <>
          <div className="actions bar">
            {!can("deploy") && <span className="d">your role can look at this app but not change it</span>}
            {can("deploy") && a.desired === "stopped" ? (
              <button className="btn primary" disabled={busy} onClick={() => run(() => api.action(name, "start"))}>
                start
              </button>
            ) : (
              <button className="btn" disabled={busy} onClick={() => run(() => api.action(name, "stop"))}>
                stop
              </button>
            )}
            {can("deploy") && (
              <>
                <button className="btn" disabled={busy || a.desired === "stopped"} onClick={() => run(() => api.action(name, "restart"))}>
                  restart
                </button>
                <Link to={`/apps/new?from=${name}`} className="btn">
                  edit
                </Link>
              </>
            )}
            <span className="spacer" />
            {!can("delete") ? null : confirmDelete ? (
              <>
                <span className="r">delete {name} and its container?</span>
                <button className="btn danger" onClick={remove}>
                  yes, delete
                </button>
                <button className="btn" onClick={() => setConfirmDelete(false)}>
                  no
                </button>
              </>
            ) : (
              <button className="btn danger" onClick={() => setConfirmDelete(true)}>
                delete
              </button>
            )}
          </div>
          {error && <div className="r pad0">{error}</div>}

          <div className="grid2">
            <Box title="app">
              <dl className="kv">
                <div>
                  <dt>address</dt>
                  <dd>
                    {a.url ? (
                      <a href={a.url} target="_blank" rel="noreferrer" className="p">
                        {a.url}
                      </a>
                    ) : (
                      <span className="d">no port published</span>
                    )}
                  </dd>
                </div>
                <div>
                  <dt>port</dt>
                  <dd>{a.port ? <>{a.port} <span className="d">→ 127.0.0.1:{a.host_port}</span></> : <span className="d">none</span>}</dd>
                </div>
                <div>
                  <dt>container</dt>
                  <dd className="m">{a.container ?? <span className="d">none</span>}</dd>
                </div>
                <div>
                  <dt>updated</dt>
                  <dd className="m">{ago(a.updated_at)}</dd>
                </div>
                <div>
                  <dt>env</dt>
                  <dd>
                    {Object.keys(a.env).length === 0 ? (
                      <span className="d">none</span>
                    ) : (
                      Object.entries(a.env).map(([k, v]) => (
                        <div key={k}>
                          <span className="p">{k}</span>
                          <span className="d">=</span>
                          {v}
                        </div>
                      ))
                    )}
                  </dd>
                </div>
              </dl>
            </Box>

            <Box title={job ? `job #${job.id} · ${job.action}` : "jobs"} right={job && <span className="d">{ago(job.started_at)}</span>}>
              {job ? <JobView job={job} /> : <div className="pad d">no jobs since berthd started</div>}
            </Box>
          </div>

          {!can("logs") ? (
            <Box title={`logs · ${name}`}>
              <div className="pad d">logs can hold secrets, so your role cannot read them</div>
            </Box>
          ) : (
          <Box
            title={`logs · ${name}`}
            right={
              <span className={logs.state === "live" ? "ok" : "d"}>
                {logs.state === "live" ? "● live" : logs.state === "none" ? "no container" : logs.state}
              </span>
            }
          >
            <pre
              ref={logBox}
              className="logs"
              onScroll={(e) => {
                const el = e.currentTarget;
                stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
              }}
            >
              {logs.text || <span className="d">{hasContainer ? "waiting for output…" : "no container yet"}</span>}
            </pre>
          </Box>
          )}
        </>
      )}
    </>
  );
}
