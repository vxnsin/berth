import { useState, type FormEvent } from "react";
import { addressOf, api, useLive } from "../api";
import { useMe } from "../auth";
import { Link, navigate } from "../router";
import { Box, Status, ago } from "../ui";
import { Feedback, useAction } from "./Account";
import { GitBox } from "./Git";
import { Unlock, useShown } from "./Unlock";

function Secrets({ project, wanted }: { project: string; wanted: string[] }) {
  const { can } = useMe();
  const list = useLive(() => api.secrets(project), 30_000);
  const [key, setKey] = useState("");
  const [value, setValue] = useState("");
  const a = useAction();
  const have = new Set((list.data ?? []).map((s) => s.key));
  const missing = wanted.filter((k) => !have.has(k));
  const rows = (list.data?.length ?? 0) + missing.length;

  const submit = (e: FormEvent) => {
    e.preventDefault();
    const k = key.trim();
    a.run(async () => {
      await api.setSecret(project, k, value);
      setValue("");
      setKey("");
      await list.refresh();
      return `${k} saved; berth up puts it into the containers`;
    });
  };

  return (
    <Box title="secrets" right={<span className="d">values never leave berthd</span>}>
      {list.error && <div className="pad r">{list.error}</div>}
      {list.data && rows === 0 && <div className="pad d">no secrets</div>}
      {rows > 0 && (
        <table className="tbl">
          <tbody>
            {missing.map((k) => (
              <tr key={k}>
                <td className="m">{k}</td>
                <td className="r">not set</td>
                <td />
                <td />
              </tr>
            ))}
            {list.data?.map((s) => (
              <tr key={s.key}>
                <td className="m">{s.key}</td>
                <td className="d">{ago(s.updated_at)}</td>
                <td className="d">{s.updated_by}</td>
                <td className="actions end">
                  {can("deploy") && (
                    <button
                      className="btn small"
                      disabled={a.busy}
                      onClick={() =>
                        a.run(async () => {
                          await api.removeSecret(project, s.key);
                          await list.refresh();
                        })
                      }
                    >
                      remove
                    </button>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      {can("deploy") && (
        <form className="form" onSubmit={submit}>
          <div className="row2">
            <label>
              <span>name</span>
              <input value={key} onChange={(e) => setKey(e.target.value)} placeholder={missing[0] ?? "API_KEY"} required pattern="[A-Za-z_][A-Za-z0-9_]*" />
            </label>
            <label>
              <span>value</span>
              <input type="password" value={value} onChange={(e) => setValue(e.target.value)} autoComplete="off" />
            </label>
          </div>
          <Feedback error={a.error} note={a.note} />
          <div className="actions">
            <button className="btn" disabled={a.busy || !key.trim()}>
              save secret
            </button>
          </div>
        </form>
      )}
    </Box>
  );
}

export function ProjectDetail({ name }: { name: string }) {
  const { can } = useMe();
  const project = useLive(() => api.project(name), 5_000);
  const git = useLive(api.git, 15_000);
  const coming = git.data?.projects.some((s) => s.project === name);
  const [confirm, setConfirm] = useState(false);
  const [volumes, setVolumes] = useState(false);
  const a = useAction();
  const [file, setFile] = useShown<string>();
  const p = project.data;
  const wanted = [...new Set((p?.apps ?? []).flatMap((x) => [...x.secrets, ...Object.values(x.login ?? {})]))].sort();

  const down = () =>
    a.run(async () => {
      const res = await api.down(name, volumes);
      const ids = new Set(res.jobs.map((j) => j.job));
      for (;;) {
        await new Promise((r) => setTimeout(r, 500));
        const mine = (await api.jobs()).filter((j) => ids.has(j.id));
        const failed = mine.find((j) => j.state === "failed");
        if (failed) throw new Error(`${failed.action} ${failed.app} failed: ${failed.error ?? "unknown error"}. Run down again to retry.`);
        if (mine.length === ids.size && mine.every((j) => j.state === "ok")) break;
      }
      navigate("/");
    });

  return (
    <>
      <section className="ph">
        <div className="path">
          <span className="r">~</span>/<Link to="/">harbor</Link>/{name}
        </div>
        <h1 className="gl">{name}</h1>
        {p && (
          <p className="lead">
            {p.apps.length} service{p.apps.length === 1 ? "" : "s"} · berth up {ago(p.updated_at)} by {p.updated_by}
          </p>
        )}
      </section>

      {project.error && !p && git.data && (coming ? <p className="d">nothing deployed yet</p> : <div className="r pad0">{project.error}</div>)}
      {!p && <GitBox project={name} />}

      {p && (
        <>
          <div className="actions bar">
            <span className="d">edit berth.yml and run berth up to change this project</span>
            <span className="spacer" />
            {!can("delete") ? null : confirm ? (
              <>
                <label className="d">
                  <input type="checkbox" checked={volumes} onChange={(e) => setVolumes(e.target.checked)} /> delete its volumes too
                </label>
                <span className="r">remove every service of {name}?</span>
                <button className="btn danger" disabled={a.busy} onClick={down}>
                  {a.busy ? "taking it down…" : "yes, take it down"}
                </button>
                <button className="btn" onClick={() => setConfirm(false)}>
                  no
                </button>
              </>
            ) : (
              <button className="btn danger" onClick={() => setConfirm(true)}>
                down
              </button>
            )}
          </div>
          {a.error && <div className="r pad0">{a.error}</div>}

          <Box title="services">
            <table className="tbl">
              <thead>
                <tr>
                  <th>service</th>
                  <th>status</th>
                  <th>image</th>
                  <th>address</th>
                </tr>
              </thead>
              <tbody>
                {p.apps.map((x) => (
                  <tr key={x.name}>
                    <td>
                      <Link to={`/apps/${x.name}`} className="name">
                        {x.service ?? x.name}
                      </Link>
                    </td>
                    <td>
                      <Status value={x.status} />
                    </td>
                    <td className="m">{x.built ? <span className="d">built from source</span> : x.image}</td>
                    <td>
                      {addressOf(x) ? (
                        <a href={addressOf(x) ?? ""} target="_blank" rel="noreferrer" className="p">
                          {addressOf(x)?.replace("http://", "")}
                        </a>
                      ) : x.expose === "internal" ? (
                        <span className="d">
                          {x.service}
                          {x.port ? `:${x.port}` : ""} inside the project
                        </span>
                      ) : (
                        <span className="d">no port</span>
                      )}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </Box>

          <GitBox project={name} />

          <div className="grid2">
            <Secrets project={name} wanted={wanted} />
            <Box title="berth.yml">
              {file !== null ? (
                <>
                  <pre className="yml">{file}</pre>
                  <div className="pad">
                    <button className="btn small" onClick={() => setFile(null)}>
                      hide
                    </button>
                  </div>
                </>
              ) : (
                <div className="pad">
                  <p className="d">hidden, because it can hold passwords</p>
                  {can("deploy") && <Unlock label="show berth.yml" load={async (pw) => setFile((await api.revealProject(name, pw)).file)} />}
                </div>
              )}
            </Box>
          </div>
        </>
      )}
    </>
  );
}
