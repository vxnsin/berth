import { useState, type FormEvent } from "react";
import { api, useLive, type GitSource } from "../api";
import { useMe } from "../auth";
import { Link, navigate } from "../router";
import { Box, JobView, ago } from "../ui";
import { Feedback, useAction } from "./Account";

const short = (sha: string | null) => sha?.slice(0, 7) ?? "";

function Token({ saved, done }: { saved: boolean; done: () => void }) {
  const [token, setToken] = useState("");
  const [open, setOpen] = useState(false);
  const a = useAction();
  if (!open)
    return (
      <div className="actions">
        <span className="d">{saved ? "a GitHub token is saved" : "private repositories need a GitHub token"}</span>
        <button type="button" className="btn small" onClick={() => setOpen(true)}>
          {saved ? "replace" : "add token"}
        </button>
        {saved && (
          <button
            type="button"
            className="btn small"
            disabled={a.busy}
            onClick={() =>
              a.run(async () => {
                await api.gitLogout();
                done();
              })
            }
          >
            delete
          </button>
        )}
        <Feedback error={a.error} note={a.note} />
      </div>
    );
  return (
    <form
      className="form"
      onSubmit={(e: FormEvent) => {
        e.preventDefault();
        a.run(async () => {
          await api.gitLogin(token);
          setToken("");
          setOpen(false);
          done();
        });
      }}
    >
      <label>
        <span>GitHub token</span>
        <input type="password" value={token} onChange={(e) => setToken(e.target.value)} autoComplete="off" required autoFocus />
      </label>
      <p className="hint d">
        <a href="https://github.com/settings/personal-access-tokens/new" target="_blank" rel="noreferrer" className="p">
          Create one
        </a>{" "}
        for the repositories berth should read, with Contents: Read-only.
      </p>
      <Feedback error={a.error} note={a.note} />
      <div className="actions">
        <button className="btn" disabled={a.busy}>
          save token
        </button>
        <button type="button" className="btn" onClick={() => setOpen(false)}>
          cancel
        </button>
      </div>
    </form>
  );
}

/** Connects a repository. With `project` it has to be the one of that project. */
export function ConnectGit({ project }: { project?: string }) {
  const git = useLive(api.git, 15_000);
  const [repo, setRepo] = useState("");
  const [branch, setBranch] = useState("");
  const [folder, setFolder] = useState("");
  const [differs, setDiffers] = useState(false);
  const a = useAction();
  const connect = (replace: boolean) =>
    a.run(async () => {
      try {
        const res = await api.gitConnect({ repo, branch: branch.trim() || undefined, folder, replace });
        navigate(`/projects/${res.project}`);
        await git.refresh();
      } catch (e) {
        setDiffers(e instanceof Error && e.message.includes("--replace"));
        throw e;
      }
    });
  return (
    <>
      <form
        className="form"
        onSubmit={(e) => {
          e.preventDefault();
          connect(false);
        }}
      >
        <label>
          <span>repository</span>
          <input value={repo} onChange={(e) => setRepo(e.target.value)} placeholder={`you/${project ?? "shop"}`} spellCheck={false} required />
        </label>
        <div className="row2">
          <label>
            <span>branch</span>
            <input value={branch} onChange={(e) => setBranch(e.target.value)} placeholder="default branch" spellCheck={false} />
          </label>
          <label>
            <span>folder of berth.yml</span>
            <input value={folder} onChange={(e) => setFolder(e.target.value)} placeholder="top" spellCheck={false} />
          </label>
        </div>
        <Feedback error={a.error} note={a.note} />
        <div className="actions">
          <button className="btn primary" disabled={a.busy}>
            {a.busy ? "looking…" : "connect"}
          </button>
          {differs && (
            <button type="button" className="btn danger" disabled={a.busy} onClick={() => connect(true)}>
              use the one from the repository
            </button>
          )}
        </div>
      </form>
      {git.data && (
        <div className="pad">
          <Token saved={git.data.token} done={git.refresh} />
        </div>
      )}
    </>
  );
}

function Running({ ids }: { ids: number[] }) {
  const jobs = useLive(api.jobs, 1_500);
  const job = jobs.data?.find((j) => j.id === ids[ids.length - 1]);
  return job ? <JobView job={job} /> : null;
}

function Connected({ s, on, refresh }: { s: GitSource; on: boolean; refresh: () => void }) {
  const { can } = useMe();
  const a = useAction();
  const [ask, setAsk] = useState(false);
  return (
    <>
      <div className="pad">
        <a href={`https://github.com/${s.repo}/tree/${s.branch}/${s.folder}`} target="_blank" rel="noreferrer" className="p">
          {s.repo}
        </a>{" "}
        <span className="d">
          {s.branch}
          {s.folder && `, ${s.folder}`}
        </span>
        <div>
          {s.commit ? (
            <a href={`https://github.com/${s.repo}/commit/${s.commit}`} target="_blank" rel="noreferrer" className="m">
              {short(s.commit)}
            </a>
          ) : (
            <span className="d">no commit runs yet,</span>
          )}
          {s.deployed_at && <span className="d"> last try {ago(s.deployed_at)}</span>}
        </div>
        {s.step && (
          <div className="p">
            {s.step}
            <span className="cur">_</span>
          </div>
        )}
        {!s.step && s.error && <pre className="job-error">{s.error}</pre>}
        {s.warning && <div className="r">{s.warning}</div>}
        {!on && <div className="d">the regular look for new commits is off</div>}
      </div>
      {s.step && s.jobs.length > 0 && <Running ids={s.jobs} />}
      <div className="pad">
        <Feedback error={a.error} note={a.note} />
        <div className="actions">
          {can("deploy") && (
            <button
              className="btn small"
              disabled={a.busy || !!s.step}
              onClick={() =>
                a.run(async () => {
                  await api.gitDeploy(s.project);
                  refresh();
                })
              }
            >
              deploy now
            </button>
          )}
          {can("admin") && (
            <button
              className={`btn small ${ask ? "danger" : ""}`}
              disabled={a.busy}
              onClick={() =>
                ask
                  ? a.run(async () => {
                      await api.gitDisconnect(s.project);
                      setAsk(false);
                      refresh();
                    })
                  : setAsk(true)
              }
            >
              {ask ? "yes, disconnect" : "disconnect"}
            </button>
          )}
        </div>
      </div>
    </>
  );
}

export function GitBox({ project }: { project: string }) {
  const { can } = useMe();
  const git = useLive(api.git, 3_000);
  const [open, setOpen] = useState(false);
  const s = git.data?.projects.find((x) => x.project === project);
  if (!git.data || (!s && !can("admin"))) return null;
  return (
    <Box title="github" right={<span className="d">{s ? "every push deploys" : ""}</span>}>
      {s ? (
        <Connected s={s} on={git.data.on} refresh={git.refresh} />
      ) : open ? (
        <ConnectGit project={project} />
      ) : (
        <div className="pad">
          <p className="d">Connect the repository, and berth deploys every push to its branch.</p>
          <button className="btn small" onClick={() => setOpen(true)}>
            connect repository
          </button>
        </div>
      )}
    </Box>
  );
}

export function FromGit() {
  const git = useLive(api.git, 10_000);
  return (
    <Box title="or a project from github">
      <p className="pad d">The repository needs a berth.yml. berth builds it, and builds it again on every push.</p>
      <ConnectGit />
      {!!git.data?.projects.length && (
        <table className="tbl">
          <tbody>
            {git.data.projects.map((s) => (
              <tr key={s.project}>
                <td>
                  <Link to={`/projects/${s.project}`} className="name">
                    {s.project}
                  </Link>
                </td>
                <td className="m">
                  {s.repo}@{s.branch}
                </td>
                <td className={s.step ? "p" : s.error ? "r" : "ok"}>{s.step ?? (s.error ? "failed" : "ok")}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </Box>
  );
}
