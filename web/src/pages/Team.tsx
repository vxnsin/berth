import { useEffect, useState, type FormEvent } from "react";
import { api, type AuditEntry, type Invite, type Role, type User } from "../api";
import { useMe } from "../auth";
import { Box, ago, until } from "../ui";
import { Feedback, Tokens, useAction } from "./Account";

const ROLES: { role: Role; help: string }[] = [
  { role: "owner", help: "everything, including other owners" },
  { role: "admin", help: "people, invites, audit log, every app" },
  { role: "developer", help: "deploy, start, stop, logs, delete apps" },
  { role: "viewer", help: "look, nothing else" },
];

function People() {
  const { me } = useMe();
  const [users, setUsers] = useState<User[] | null>(null);
  const [confirm, setConfirm] = useState<number | null>(null);
  const a = useAction();
  const load = () => api.users().then(setUsers).catch(() => {});
  useEffect(() => {
    load();
  }, []);
  const allowed = (target: User, role: Role) => me.role === "owner" || (role !== "owner" && target.role !== "owner");

  return (
    <Box title="people">
      {(a.error || a.note) && (
        <div className="pad">
          <Feedback error={a.error} note={a.note} />
        </div>
      )}
      <table className="tbl">
        <thead>
          <tr>
            <th>name</th>
            <th>email</th>
            <th>role</th>
            <th>2fa</th>
            <th>joined</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {(users ?? []).map((u) => (
            <tr key={u.id}>
              <td>
                <b>{u.name}</b> {u.id === me.id && <span className="p">· you</span>}
              </td>
              <td className="m">{u.email}</td>
              <td>
                <select
                  className="sel"
                  value={u.role}
                  disabled={a.busy || !allowed(u, u.role)}
                  onChange={(e) =>
                    a.run(async () => {
                      await api.setRole(u.id, e.target.value as Role);
                      await load();
                    })
                  }
                >
                  {ROLES.map((r) => (
                    <option key={r.role} value={r.role} disabled={!allowed(u, r.role)}>
                      {r.role}
                    </option>
                  ))}
                </select>
              </td>
              <td className={u.totp ? "ok" : "d"}>{u.totp ? "on" : "off"}</td>
              <td className="m">{ago(u.created_at)}</td>
              <td className="right">
                {confirm === u.id ? (
                  <span className="actions end">
                    <button
                      className="btn small danger"
                      onClick={() =>
                        a.run(async () => {
                          await api.removeUser(u.id);
                          setConfirm(null);
                          await load();
                        })
                      }
                    >
                      yes, remove
                    </button>
                    <button className="btn small" onClick={() => setConfirm(null)}>
                      no
                    </button>
                  </span>
                ) : (
                  <button className="btn small danger" disabled={!allowed(u, u.role)} onClick={() => setConfirm(u.id)}>
                    remove
                  </button>
                )}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      <dl className="kv roles">
        {ROLES.map((r) => (
          <div key={r.role}>
            <dt>{r.role}</dt>
            <dd className="m">{r.help}</dd>
          </div>
        ))}
      </dl>
    </Box>
  );
}

function Invites() {
  const { me } = useMe();
  const [list, setList] = useState<Invite[] | null>(null);
  const [role, setRole] = useState<Role>("developer");
  const [days, setDays] = useState("7");
  const [note, setNote] = useState("");
  const [link, setLink] = useState<string | null>(null);
  const a = useAction();
  const load = () => api.invites().then(setList).catch(() => {});
  useEffect(() => {
    load();
  }, []);
  const create = (e: FormEvent) => {
    e.preventDefault();
    a.run(async () => {
      const r = await api.createInvite({ role, expires_days: Number(days) || 7, note: note.trim() });
      setLink(`${location.origin}${r.path}`);
      setNote("");
      await load();
    });
  };
  return (
    <Box title="invites">
      {link && (
        <div className="pad made">
          <span className="m">send this link; it works once and berth shows it only now</span>
          <code className="secret">{link}</code>
          <div className="actions">
            <button className="btn small" onClick={() => navigator.clipboard?.writeText(link)}>
              copy
            </button>
            <button className="btn small" onClick={() => setLink(null)}>
              done
            </button>
          </div>
        </div>
      )}
      {list && list.length > 0 && (
        <table className="tbl">
          <thead>
            <tr>
              <th>role</th>
              <th>note</th>
              <th>by</th>
              <th>expires</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {list.map((i) => (
              <tr key={i.id}>
                <td>{i.role}</td>
                <td className="m">{i.note || "-"}</td>
                <td className="m">{i.created_by ?? "-"}</td>
                <td className="m">{until(i.expires_at)}</td>
                <td className="right">
                  <button
                    className="btn small danger"
                    onClick={() =>
                      a.run(async () => {
                        await api.revokeInvite(i.id);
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
      <form className="form" onSubmit={create}>
        <div className="row3">
          <label>
            <span>role</span>
            <select className="sel" value={role} onChange={(e) => setRole(e.target.value as Role)}>
              {ROLES.filter((r) => r.role !== "owner" || me.role === "owner").map((r) => (
                <option key={r.role} value={r.role}>
                  {r.role}
                </option>
              ))}
            </select>
          </label>
          <label>
            <span>valid for days</span>
            <input value={days} onChange={(e) => setDays(e.target.value)} inputMode="numeric" pattern="[0-9]*" />
          </label>
          <label>
            <span>note (optional)</span>
            <input value={note} onChange={(e) => setNote(e.target.value)} placeholder="for Sam" maxLength={120} />
          </label>
        </div>
        <Feedback error={a.error} note={a.note} />
        <div className="actions">
          <button className="btn" disabled={a.busy}>
            create invite link
          </button>
        </div>
      </form>
    </Box>
  );
}

export function Team() {
  return (
    <>
      <section className="ph">
        <div className="path">
          <span className="r">~</span>/team
        </div>
        <h1 className="gl">team</h1>
        <p className="lead">Who can sign in to this harbor and what they may do.</p>
      </section>
      <People />
      <Invites />
      <Tokens all />
    </>
  );
}

const FILTERS = ["", "app", "auth", "account", "user", "invite", "token"];
const PAGE = 100;

export function Audit() {
  const [entries, setEntries] = useState<AuditEntry[]>([]);
  const [action, setAction] = useState("");
  const [actor, setActor] = useState("");
  const [more, setMore] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const load = async (who: string, before?: number) => {
    try {
      const page = await api.audit({ action, actor: who.trim(), before, limit: PAGE });
      setEntries((cur) => (before ? [...cur, ...page] : page));
      setMore(page.length === PAGE);
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };
  useEffect(() => {
    load(actor);
  }, [action]);

  return (
    <>
      <section className="ph">
        <div className="path">
          <span className="r">~</span>/audit
        </div>
        <h1 className="gl">audit log</h1>
        <p className="lead">Every sign-in, deploy and change of rights, newest first.</p>
      </section>
      <div className="actions bar">
        {FILTERS.map((f) => (
          <button key={f || "all"} className={`btn small ${action === f ? "on" : ""}`} onClick={() => setAction(f)}>
            {f || "all"}
          </button>
        ))}
        <span className="spacer" />
        <form
          onSubmit={(e) => {
            e.preventDefault();
            load(actor);
          }}
        >
          <input className="inp" value={actor} onChange={(e) => setActor(e.target.value)} placeholder="filter by email ↵" />
        </form>
      </div>
      {error && <div className="r pad0">{error}</div>}
      <Box title={`${entries.length} entries`}>
        {entries.length === 0 && <div className="pad d">nothing logged{actor || action ? " for this filter" : " yet"}</div>}
        {entries.length > 0 && (
          <table className="tbl">
            <thead>
              <tr>
                <th>when</th>
                <th>who</th>
                <th>what</th>
                <th>target</th>
                <th>details</th>
              </tr>
            </thead>
            <tbody>
              {entries.map((e) => (
                <tr key={e.id}>
                  <td className="m nowrap" title={new Date(e.at * 1000).toLocaleString()}>
                    {ago(e.at)}
                  </td>
                  <td>
                    <button
                      className="link"
                      onClick={() => {
                        setActor(e.actor);
                        load(e.actor);
                      }}
                    >
                      {e.actor}
                    </button>
                    <div className="d">
                      {e.via}
                      {e.ip && ` · ${e.ip}`}
                    </div>
                  </td>
                  <td className={e.action.endsWith("failed") ? "r" : "p"}>{e.action}</td>
                  <td>{e.target}</td>
                  <td className="m wrap">{e.detail}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
        {more && (
          <div className="pad">
            <button className="btn small" onClick={() => load(actor, entries[entries.length - 1]?.id)}>
              older
            </button>
          </div>
        )}
      </Box>
    </>
  );
}
