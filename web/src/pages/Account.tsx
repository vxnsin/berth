import { useEffect, useState, type FormEvent } from "react";
import { api, type Scope, type Session, type Token } from "../api";
import { useMe } from "../auth";
import { Box, ago, until } from "../ui";

export function useAction() {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const run = async (f: () => Promise<string | void>) => {
    setBusy(true);
    setError(null);
    setNote(null);
    try {
      const msg = await f();
      if (msg) setNote(msg);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };
  return { busy, error, note, run };
}

export function Feedback({ error, note }: { error: string | null; note: string | null }) {
  if (error) return <div className="r">{error}</div>;
  if (note) return <div className="ok">{note}</div>;
  return null;
}

function Profile() {
  const { me, refresh } = useMe();
  const [name, setName] = useState(me.name);
  const [email, setEmail] = useState(me.email);
  const a = useAction();
  const submit = (e: FormEvent) => {
    e.preventDefault();
    a.run(async () => {
      await api.profile({ name, email });
      await refresh();
      return "saved";
    });
  };
  return (
    <Box title="profile">
      <form className="form" onSubmit={submit}>
        <label>
          <span>name</span>
          <input value={name} onChange={(e) => setName(e.target.value)} autoComplete="name" />
        </label>
        <label>
          <span>email</span>
          <input type="email" value={email} onChange={(e) => setEmail(e.target.value)} autoComplete="username" required />
        </label>
        <Feedback error={a.error} note={a.note} />
        <div className="actions">
          <button className="btn" disabled={a.busy || (name === me.name && email === me.email)}>
            save
          </button>
        </div>
      </form>
    </Box>
  );
}

function Password() {
  const [current, setCurrent] = useState("");
  const [next, setNext] = useState("");
  const a = useAction();
  const submit = (e: FormEvent) => {
    e.preventDefault();
    a.run(async () => {
      const r = await api.password(current, next);
      setCurrent("");
      setNext("");
      return r.ended_sessions > 0 ? `changed, signed out ${r.ended_sessions} other sessions` : "changed";
    });
  };
  return (
    <Box title="password">
      <form className="form" onSubmit={submit}>
        <label>
          <span>current password</span>
          <input type="password" value={current} onChange={(e) => setCurrent(e.target.value)} autoComplete="current-password" required />
        </label>
        <label>
          <span>new password</span>
          <input type="password" value={next} onChange={(e) => setNext(e.target.value)} autoComplete="new-password" minLength={10} required />
        </label>
        <p className="hint d">Changing it signs out your other sessions.</p>
        <Feedback error={a.error} note={a.note} />
        <div className="actions">
          <button className="btn" disabled={a.busy}>
            change
          </button>
        </div>
      </form>
    </Box>
  );
}

function TwoFactor() {
  const { me, refresh } = useMe();
  const [setup, setSetup] = useState<{ secret: string; svg: string } | null>(null);
  const [codes, setCodes] = useState<string[] | null>(null);
  const [code, setCode] = useState("");
  const [pw, setPw] = useState("");
  const a = useAction();

  if (codes) {
    return (
      <Box title="two-factor sign-in" right={<span className="ok">on</span>}>
        <div className="pad">
          <p className="m">
            Keep these recovery codes somewhere safe. Each works once if you lose your phone. berth shows them only now.
          </p>
          <pre className="codes">{codes.join("\n")}</pre>
          <div className="actions">
            <button className="btn" onClick={() => navigator.clipboard?.writeText(codes.join("\n"))}>
              copy
            </button>
            <button
              className="btn primary"
              onClick={() => {
                setCodes(null);
                refresh();
              }}
            >
              I saved them
            </button>
          </div>
        </div>
      </Box>
    );
  }

  if (me.totp) {
    return (
      <Box title="two-factor sign-in" right={<span className="ok">on</span>}>
        <form
          className="form"
          onSubmit={(e) => {
            e.preventDefault();
            a.run(async () => {
              await api.totpDisable(pw);
              setPw("");
              await refresh();
            });
          }}
        >
          <p className="m">
            Sign-in asks for a code from your authenticator app. {me.recovery_codes_left ?? 0} recovery codes left.
          </p>
          <label>
            <span>password, to turn it off</span>
            <input type="password" value={pw} onChange={(e) => setPw(e.target.value)} autoComplete="current-password" required />
          </label>
          <Feedback error={a.error} note={a.note} />
          <div className="actions">
            <button className="btn danger" disabled={a.busy}>
              turn off
            </button>
          </div>
        </form>
      </Box>
    );
  }

  return (
    <Box title="two-factor sign-in" right={<span className="d">off</span>}>
      {!setup ? (
        <div className="pad">
          <p className="m">A second step at sign-in: a six-digit code from an app like Aegis, 2FAS or 1Password.</p>
          <Feedback error={a.error} note={a.note} />
          <div className="actions mt">
            <button className="btn" disabled={a.busy} onClick={() => a.run(async () => setSetup(await api.totpSetup()))}>
              set up
            </button>
          </div>
        </div>
      ) : (
        <form
          className="form"
          onSubmit={(e) => {
            e.preventDefault();
            a.run(async () => {
              const r = await api.totpEnable(code);
              setSetup(null);
              setCode("");
              setCodes(r.recovery_codes);
            });
          }}
        >
          <p className="m">Scan this with your authenticator app, then type the code it shows.</p>
          <div className="qr" dangerouslySetInnerHTML={{ __html: setup.svg }} />
          <p className="hint d wrap">
            or type the key by hand: <code>{setup.secret.match(/.{1,4}/g)?.join(" ")}</code>
          </p>
          <label>
            <span>code</span>
            <input value={code} onChange={(e) => setCode(e.target.value)} autoComplete="one-time-code" inputMode="numeric" required autoFocus />
          </label>
          <Feedback error={a.error} note={a.note} />
          <div className="actions">
            <button className="btn primary" disabled={a.busy}>
              turn on
            </button>
            <button type="button" className="btn" onClick={() => setSetup(null)}>
              cancel
            </button>
          </div>
        </form>
      )}
    </Box>
  );
}

function device(agent: string) {
  if (!agent) return "unknown";
  const browser = /Firefox\//.test(agent)
    ? "Firefox"
    : /Edg\//.test(agent)
      ? "Edge"
      : /Chrome\//.test(agent)
        ? "Chrome"
        : /Safari\//.test(agent)
          ? "Safari"
          : agent.split(" ")[0];
  const os = /Windows/.test(agent)
    ? "Windows"
    : /Mac OS X/.test(agent)
      ? "macOS"
      : /Android/.test(agent)
        ? "Android"
        : /iPhone|iPad/.test(agent)
          ? "iOS"
          : /Linux/.test(agent)
            ? "Linux"
            : "";
  return os ? `${browser} on ${os}` : browser;
}

function Sessions() {
  const { signOut } = useMe();
  const [list, setList] = useState<Session[] | null>(null);
  const a = useAction();
  const load = () => api.sessions().then(setList).catch(() => {});
  useEffect(() => {
    load();
  }, []);
  const others = (list ?? []).filter((s) => !s.current).length;
  return (
    <Box
      title="sessions"
      right={
        others > 0 && (
          <button
            className="btn small"
            disabled={a.busy}
            onClick={() =>
              a.run(async () => {
                const r = await api.endOtherSessions();
                await load();
                return `signed out ${r.ended_sessions} sessions`;
              })
            }
          >
            sign out everywhere else
          </button>
        )
      }
    >
      {(a.error || a.note) && (
        <div className="pad">
          <Feedback error={a.error} note={a.note} />
        </div>
      )}
      <table className="tbl">
        <thead>
          <tr>
            <th>device</th>
            <th>address</th>
            <th>last seen</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {(list ?? []).map((s) => (
            <tr key={s.id}>
              <td title={s.agent}>
                {device(s.agent)} {s.current && <span className="p">· this one</span>}
              </td>
              <td className="m">{s.ip || "-"}</td>
              <td className="m">{ago(s.last_seen)}</td>
              <td className="right">
                <button
                  className="btn small"
                  onClick={() =>
                    s.current
                      ? signOut()
                      : a.run(async () => {
                          await api.endSession(s.id);
                          await load();
                        })
                  }
                >
                  sign out
                </button>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </Box>
  );
}

const SCOPE_HELP: Record<Scope, string> = {
  read: "see apps and jobs",
  deploy: "deploy, start, stop, logs",
  delete: "delete apps",
  admin: "people, invites, audit log",
};

export function Tokens({ all = false }: { all?: boolean }) {
  const { me } = useMe();
  const [list, setList] = useState<Token[] | null>(null);
  const [name, setName] = useState("");
  const [scopes, setScopes] = useState<Scope[]>(["read"]);
  const [days, setDays] = useState("90");
  const [made, setMade] = useState<string | null>(null);
  const a = useAction();
  const load = () => api.tokens(all).then(setList).catch(() => {});
  useEffect(() => {
    load();
  }, [all]);

  const toggle = (s: Scope) => setScopes((cur) => (cur.includes(s) ? cur.filter((x) => x !== s) : [...cur, s]));
  const create = (e: FormEvent) => {
    e.preventDefault();
    a.run(async () => {
      const r = await api.createToken({ name: name.trim(), scopes, expires_days: days ? Number(days) : undefined });
      setMade(r.token);
      setName("");
      await load();
    });
  };

  return (
    <Box title={all ? "all API tokens" : "API tokens"}>
      {made && (
        <div className="pad made">
          <span className="m">copy it now, berth shows it only once</span>
          <code className="secret">{made}</code>
          <div className="actions">
            <button className="btn small" onClick={() => navigator.clipboard?.writeText(made)}>
              copy
            </button>
            <button className="btn small" onClick={() => setMade(null)}>
              done
            </button>
          </div>
        </div>
      )}
      {list && list.length === 0 && all && <div className="pad d">no tokens</div>}
      {list && list.length > 0 && (
        <table className="tbl">
          <thead>
            <tr>
              <th>name</th>
              {all && <th>owner</th>}
              <th>scopes</th>
              <th>expires</th>
              <th>last used</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {list.map((t) => (
              <tr key={t.id}>
                <td>{t.name}</td>
                {all && <td className="m">{t.user}</td>}
                <td className="m">{t.scopes.join(" ")}</td>
                <td className="m">{t.expires_at ? until(t.expires_at) : "never"}</td>
                <td className="m">{t.last_used ? ago(t.last_used) : "never"}</td>
                <td className="right">
                  <button
                    className="btn small danger"
                    onClick={() =>
                      a.run(async () => {
                        await api.revokeToken(t.id);
                        await load();
                      })
                    }
                  >
                    revoke
                  </button>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      {!all && (
        <form className="form" onSubmit={create}>
          <div className="row2">
            <label>
              <span>new token</span>
              <input value={name} onChange={(e) => setName(e.target.value)} placeholder="github actions" required maxLength={60} />
            </label>
            <label>
              <span>expires after days (empty = never)</span>
              <input value={days} onChange={(e) => setDays(e.target.value)} inputMode="numeric" pattern="[0-9]*" />
            </label>
          </div>
          <div className="checks">
            {me.scopes.map((s) => (
              <label key={s} className="check">
                <input type="checkbox" checked={scopes.includes(s)} onChange={() => toggle(s)} />
                <span>
                  {s} <span className="d">· {SCOPE_HELP[s]}</span>
                </span>
              </label>
            ))}
          </div>
          <Feedback error={a.error} note={a.note} />
          <div className="actions">
            <button className="btn" disabled={a.busy || scopes.length === 0}>
              create token
            </button>
          </div>
        </form>
      )}
      {all && (a.error || a.note) && (
        <div className="pad">
          <Feedback error={a.error} note={a.note} />
        </div>
      )}
    </Box>
  );
}

export function Account() {
  const { me } = useMe();
  return (
    <>
      <section className="ph">
        <div className="path">
          <span className="r">~</span>/account
        </div>
        <h1 className="gl">{me.name}</h1>
        <p className="lead">
          {me.email} · {me.role}
        </p>
      </section>
      <div className="grid2">
        <Profile />
        <Password />
      </div>
      <TwoFactor />
      <Sessions />
      <Tokens />
    </>
  );
}
