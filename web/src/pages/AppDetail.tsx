import { useEffect, useRef, useState } from "react";
import { api, useEvents, useLive, type Job } from "../api";
import { Link, navigate } from "../router";
import { useMe } from "../auth";
import { DnsRecord } from "./Domains";
import { ImageRow } from "./Images";
import { Unlock, useShown } from "./Unlock";
import { Box, JobView, Status, ago, until } from "../ui";

const MAX_LOG_CHARS = 200_000;

function Domains({ app, canRetry }: { app: string; canRetry: boolean }) {
  const list = useLive(api.domains, 15_000);
  const [error, setError] = useState<string | null>(null);
  const mine = list.data?.filter((d) => d.app === app) ?? [];
  const retry = (domain: string) => {
    setError(null);
    api
      .retryDomain(domain)
      .then(list.refresh)
      .catch((e) => setError(e instanceof Error ? e.message : String(e)));
  };
  return (
    <Box title="domains">
      {(error ?? list.error) && <div className="r pad">{error ?? list.error}</div>}
      <dl className="kv">
        {mine.map((d) => (
          <div key={d.domain}>
            <dt>domain</dt>
            <dd>
              <div className="wrap">
                {d.domain} {d.redirects_to && <span className="d">→ {d.redirects_to}</span>}
              </div>
              <div>
                {d.https === "valid" ? (
                  <>
                    <span className="ok">https</span>{" "}
                    <span className="d">{d.expires_at && `certificate ends ${until(d.expires_at)}`}</span>
                  </>
                ) : d.https === "off" ? (
                  <span className="d">http only</span>
                ) : (
                  <span className={d.https === "failed" ? "r" : "d"}>
                    {{ waiting: "waiting for a certificate", issuing: "getting a certificate…", failed: "no certificate" }[d.https]}
                  </span>
                )}
              </div>
              <div className="d">{d.addresses.length ? `resolves to ${d.addresses.join(", ")}` : "resolves to nothing"}</div>
              <DnsRecord d={d} onDone={list.refresh} />
              {d.error && <div className="r wrap">{d.error}</div>}
              {d.error && canRetry && (
                <button className="btn" onClick={() => retry(d.domain)}>
                  try again now
                </button>
              )}
            </dd>
          </div>
        ))}
      </dl>
    </Box>
  );
}

function Releases({ app, busy, canDeploy }: { app: string; busy: boolean; canDeploy: boolean }) {
  const list = useLive(() => api.releases(app), 60_000);
  const [ask, setAsk] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  const back = (n: number) => {
    setAsk(null);
    setError(null);
    api.rollback(app, n).catch((e) => setError(e instanceof Error ? e.message : String(e)));
  };
  const all = list.data ?? [];
  return (
    <Box title="releases">
      {(error ?? list.error) && <div className="r pad">{error ?? list.error}</div>}
      {list.data && all.length === 0 && <div className="pad d">no deploy has succeeded yet</div>}
      <dl className="kv">
        {all.map((r) => (
          <div key={r.n}>
            <dt>#{r.n}</dt>
            <dd>
              <div className="wrap">
                {r.image} {r.live && <span className="ok">live</span>} <span className="d">{ago(r.live_at)}</span>
              </div>
              {r.changes.length > 0 && <div className="d">changed {r.changes.join(", ")}</div>}
              {!r.live && canDeploy && (
                <div className="actions">
                  {ask === r.n ? (
                    <>
                      <button className="btn primary" disabled={busy} onClick={() => back(r.n)}>
                        yes, run #{r.n}
                      </button>
                      <button className="btn" onClick={() => setAsk(null)}>
                        no
                      </button>
                    </>
                  ) : (
                    <button className="btn" disabled={busy} onClick={() => setAsk(r.n)}>
                      roll back
                    </button>
                  )}
                </div>
              )}
            </dd>
          </div>
        ))}
      </dl>
    </Box>
  );
}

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
  const [yml, setYml] = useShown<string>();
  const [values, setValues] = useShown<Record<string, string>>();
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
      if (j.state !== "running" && j.state !== "queued") app.refresh();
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

  const busy = job?.state === "running" || job?.state === "queued";
  const inProject = !!app.data?.project;

  return (
    <>
      <section className="ph">
        <div className="path">
          <span className="r">~</span>/<Link to="/">harbor</Link>/
          {app.data?.project && (
            <>
              <Link to={`/projects/${app.data.project}`}>{app.data.project}</Link>/
            </>
          )}
          {app.data?.service ?? name}
        </div>
        <h1 className="gl">
          {name} {a && <Status value={a.status} />}
        </h1>
        {a && <p className="lead">{a.built ? "built from source" : a.image}</p>}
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
                {!inProject && (
                  <Link to={`/apps/new?from=${name}`} className="btn">
                    edit
                  </Link>
                )}
              </>
            )}
            {!inProject && (
              yml === null ? (
                <Unlock label="berth.yml" load={async (pw) => setYml((await api.reveal(name, pw)).file)} />
              ) : (
                <button className="btn" onClick={() => setYml(null)}>
                  hide berth.yml
                </button>
              )
            )}
            <span className="spacer" />
            {inProject && <span className="d">part of {a.project}: change it in berth.yml</span>}
            {!can("delete") || inProject ? null : confirmDelete ? (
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
          {yml !== null && (
            <Box title="berth.yml" right={<span className="d">save it next to your code, then berth up</span>}>
              <pre className="yml">{yml}</pre>
            </Box>
          )}

          <div className="grid2">
            <Box title="app">
              <dl className="kv">
                <div>
                  <dt>address</dt>
                  <dd>
                    {a.url ? (
                      (a.urls.length ? a.urls : [a.url]).map((u) => (
                        <div key={u}>
                          <a href={u} target="_blank" rel="noreferrer" className="p">
                            {u}
                          </a>
                        </div>
                      ))
                    ) : (
                      <span className="d">no port published</span>
                    )}
                  </dd>
                </div>
                <div>
                  <dt>port</dt>
                  <dd>
                    {a.port ? (
                      <>
                        {a.port}
                        {a.host_port && <span className="d"> → 127.0.0.1:{a.host_port}</span>}
                      </>
                    ) : (
                      <span className="d">none</span>
                    )}
                  </dd>
                </div>
                {a.expose === "internal" && (
                  <div>
                    <dt>reach</dt>
                    <dd className="m">
                      {a.service}
                      {a.port ? `:${a.port}` : ""} <span className="d">from other services of {a.project}</span>
                    </dd>
                  </div>
                )}
                {a.path && (
                  <div>
                    <dt>path</dt>
                    <dd className="m">
                      {a.path} <span className="d">{a.strip_path ? "removed before the app sees it" : "passed on to the app"}</span>
                    </dd>
                  </div>
                )}
                {a.login && (
                  <div>
                    <dt>login</dt>
                    <dd>
                      {Object.entries(a.login).map(([user, secret]) => (
                        <div key={user} className="m">
                          {user} <span className="d">password in secret {secret}</span>
                        </div>
                      ))}
                    </dd>
                  </div>
                )}
                {a.headers && (
                  <div>
                    <dt>headers</dt>
                    <dd>
                      {Object.entries(a.headers).map(([k, v]) => (
                        <div key={k} className="m wrap">
                          <span className="p">{k}</span>
                          <span className="d">:</span> {v}
                        </div>
                      ))}
                    </dd>
                  </div>
                )}
                {a.command && (
                  <div>
                    <dt>command</dt>
                    <dd className="m wrap">{a.command.join(" ")}</dd>
                  </div>
                )}
                {a.health && (
                  <div>
                    <dt>health</dt>
                    <dd className="m">
                      GET {a.health.http} <span className="d">within {a.health.timeout}s</span>
                    </dd>
                  </div>
                )}
                {(a.memory || a.cpus) && (
                  <div>
                    <dt>limits</dt>
                    <dd className="m">
                      {a.memory ? `${Math.round(a.memory / 1048576)} MiB` : ""}
                      {a.memory && a.cpus ? " · " : ""}
                      {a.cpus ? `${a.cpus} cpu` : ""}
                    </dd>
                  </div>
                )}
                {a.ports && a.ports.length > 0 && (
                  <div>
                    <dt>ports</dt>
                    <dd className="m">{a.ports.join(", ")}</dd>
                  </div>
                )}
                {Object.keys(a.volumes).length > 0 && (
                  <div>
                    <dt>volumes</dt>
                    <dd>
                      {Object.entries(a.volumes).map(([v, path]) => (
                        <div key={v} className="m">
                          <span className="p">{v}</span> <span className="d">→</span> {path}
                        </div>
                      ))}
                    </dd>
                  </div>
                )}
                {a.secrets.length > 0 && (
                  <div>
                    <dt>secrets</dt>
                    <dd className="m">{a.secrets.join(", ")}</dd>
                  </div>
                )}
                <div>
                  <dt>container</dt>
                  <dd className="m">{a.container ?? <span className="d">none</span>}</dd>
                </div>
                <ImageRow app={name} />
                <div>
                  <dt>updated</dt>
                  <dd className="m">{ago(a.updated_at)}</dd>
                </div>
                <div>
                  <dt>env</dt>
                  <dd>
                    {Object.keys(a.env).length === 0 && <span className="d">none</span>}
                    {Object.keys(a.env).map((k) => (
                      <div key={k}>
                        <span className="p">{k}</span>
                        <span className="d">=</span>
                        {values ? values[k] : <span className="d">••••••••</span>}
                      </div>
                    ))}
                    {values ? (
                      <button className="btn small" onClick={() => setValues(null)}>
                        hide values
                      </button>
                    ) : (
                      Object.keys(a.env).length > 0 &&
                      can("deploy") && <Unlock label="show values" load={async (pw) => setValues((await api.reveal(name, pw)).env)} />
                    )}
                  </dd>
                </div>
              </dl>
            </Box>

            <Box title={job ? `job #${job.id} · ${job.action}` : "jobs"} right={job && <span className="d">{ago(job.started_at)}</span>}>
              {job ? <JobView job={job} /> : <div className="pad d">no jobs since berthd started</div>}
            </Box>
          </div>

          <Releases app={name} busy={busy} canDeploy={can("deploy")} />

          {a.domains.length > 0 && <Domains app={name} canRetry={can("deploy")} />}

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
