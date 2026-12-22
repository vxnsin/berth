import { useState } from "react";
import { api, useLive, type Dns, type Domain } from "../api";
import { useMe } from "../auth";
import { Link } from "../router";
import { Box, ago, until } from "../ui";
import { Feedback, useAction } from "./Account";
import { Ports } from "./Ports";

const HTTPS: Record<Domain["https"], string> = {
  off: "http only",
  waiting: "waiting for a certificate",
  issuing: "getting a certificate…",
  valid: "https",
  failed: "no certificate",
};

/** What the DNS provider holds for a domain, with a way out of a conflict. */
export function DnsRecord({ d, onDone }: { d: Domain; onDone: () => void }) {
  const { can } = useMe();
  const [ask, setAsk] = useState(false);
  const a = useAction();
  const dns = d.dns;
  if (!dns) return null;
  if (dns.state === "ok") return <div className="d">record at vercel: {dns.detail}</div>;
  if (dns.state === "pending") return <div className="d">setting the record at vercel…</div>;
  if (dns.state === "manual") return <div className="d">{dns.zone} is at vercel, records are set by hand</div>;
  return (
    <div>
      <div className="r wrap">vercel: {dns.detail}</div>
      {a.error && <div className="r wrap">{a.error}</div>}
      {dns.state === "conflict" && can("admin") && (
        <span className="actions">
          {ask ? (
            <>
              <button
                className="btn small danger"
                disabled={a.busy}
                onClick={() =>
                  a.run(async () => {
                    await api.replaceRecord(d.domain, dns.detail ?? "");
                    setAsk(false);
                    onDone();
                  })
                }
              >
                yes, point {d.domain} at berth
              </button>
              <button className="btn small" onClick={() => setAsk(false)}>
                no
              </button>
            </>
          ) : (
            <button className="btn small" onClick={() => setAsk(true)}>
              replace it
            </button>
          )}
        </span>
      )}
    </div>
  );
}

function Connect({ onDone }: { onDone: () => void }) {
  const [token, setToken] = useState("");
  const [team, setTeam] = useState("");
  const a = useAction();
  return (
    <form
      className="form"
      onSubmit={(e) => {
        e.preventDefault();
        a.run(async () => {
          await api.connectVercel({ token, team: team.trim() || undefined });
          setToken("");
          onDone();
        });
      }}
    >
      <p className="d">
        Create a token at{" "}
        <a href="https://vercel.com/account/tokens" target="_blank" rel="noreferrer" className="p">
          vercel.com/account/tokens
        </a>
        . berth stores it encrypted and changes nothing until you make a domain automatic.
      </p>
      <label>
        <span>token</span>
        <input type="password" value={token} onChange={(e) => setToken(e.target.value)} autoComplete="off" required />
      </label>
      <label>
        <span>team slug or id, empty for your default team</span>
        <input value={team} onChange={(e) => setTeam(e.target.value)} placeholder="my-team" spellCheck={false} />
      </label>
      <Feedback error={a.error} note={a.note} />
      <div className="actions">
        <button className="btn primary" disabled={a.busy}>
          {a.busy ? "asking vercel…" : "connect"}
        </button>
      </div>
    </form>
  );
}

function Vercel({ dns, onDone }: { dns: Dns; onDone: () => void }) {
  const { can } = useMe();
  const [address, setAddress] = useState<string | null>(null);
  const [ask, setAsk] = useState(false);
  const [fixed, setFixed] = useState(false);
  const a = useAction();
  const auto = dns.address_auto && !fixed;
  const admin = can("admin");
  const typed = address ?? dns.address ?? dns.suggestion ?? "";
  const run = (f: () => Promise<unknown>) =>
    a.run(async () => {
      await f();
      onDone();
    });
  return (
    <>
      {dns.error && <div className="r pad wrap">{dns.error}</div>}
      {dns.address_auto && (
        <dl className="kv">
          <div>
            <dt>address</dt>
            <dd>
              <span className="ok">auto</span> <b>{dns.address ?? "none yet"}</b>{" "}
              <span className="d">{dns.address_checked_at ? `checked ${ago(dns.address_checked_at)}` : "not checked yet"}</span>
              {dns.address_warning && (
                <div className="r wrap">
                  {dns.address_warning}
                  {dns.address && "; the records keep the last address"}
                </div>
              )}
            </dd>
          </div>
        </dl>
      )}
      {admin && (
        <form
          className="form"
          onSubmit={(e) => {
            e.preventDefault();
            run(async () => {
              await api.setDnsAddress(typed);
              setAddress(null);
              setFixed(false);
            });
          }}
        >
          {!auto && (
            <label>
              <span>address the records point at: this machine's public IP, or a host name that follows it</span>
              <input value={typed} onChange={(e) => setAddress(e.target.value)} placeholder="203.0.113.7" spellCheck={false} required />
            </label>
          )}
          <Feedback error={a.error} note={a.note} />
          <div className="actions">
            {auto ? (
              <>
                <button type="button" className="btn" disabled={a.busy} onClick={() => run(() => api.setDnsAddress("auto"))}>
                  check now
                </button>
                <button type="button" className="btn" onClick={() => setFixed(true)}>
                  use a fixed address
                </button>
              </>
            ) : (
              <>
                <button className="btn" disabled={a.busy || (typed === dns.address && !dns.address_auto)}>
                  save address
                </button>
                <button
                  type="button"
                  className="btn"
                  disabled={a.busy}
                  title="berth looks up the public IP every five minutes"
                  onClick={() => (dns.address_auto ? setFixed(false) : run(() => api.setDnsAddress("auto")))}
                >
                  {dns.address_auto ? "stay on auto" : "follow my public IP"}
                </button>
              </>
            )}
            <span className="spacer" />
            {ask ? (
              <>
                <button type="button" className="btn danger" disabled={a.busy} onClick={() => run(api.disconnectVercel)}>
                  yes, delete the token
                </button>
                <button type="button" className="btn" onClick={() => setAsk(false)}>
                  no
                </button>
              </>
            ) : (
              <button type="button" className="btn" onClick={() => setAsk(true)}>
                disconnect
              </button>
            )}
          </div>
        </form>
      )}
      <table className="tbl">
        <thead>
          <tr>
            <th>domain at vercel</th>
            <th>records</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {dns.zones.map((z) => (
            <tr key={z.zone}>
              <td>
                <b>{z.zone}</b>
              </td>
              <td className={z.auto ? "ok" : "d"}>
                {z.auto ? "berth sets them for your apps" : z.served ? "you set them" : "uses other nameservers, so berth cannot set them"}
              </td>
              <td className="right">
                {admin && (z.served || z.auto) && (
                  <button
                    className="btn small"
                    disabled={a.busy || (!z.auto && !dns.address)}
                    title={!z.auto && !dns.address ? "save the address first" : undefined}
                    onClick={() => run(() => api.setDnsZone(z.zone, !z.auto))}
                  >
                    {z.auto ? "stop" : "make automatic"}
                  </button>
                )}
              </td>
            </tr>
          ))}
          {dns.zones.length === 0 && (
            <tr>
              <td colSpan={3} className="d">
                no domains in this account
              </td>
            </tr>
          )}
        </tbody>
      </table>
    </>
  );
}

export function Domains() {
  const { can } = useMe();
  const dns = useLive(api.dns, 15_000);
  const list = useLive(api.domains, 15_000);
  const refresh = () => {
    dns.refresh();
    list.refresh();
  };
  const all = list.data ?? [];
  return (
    <>
      <section className="ph">
        <h1 className="gl">domains</h1>
        <p className="lead">Names your apps answer to, their certificates and their DNS records.</p>
      </section>

      <Box title="domains in use" className="a-scan">
        {list.error && <div className="r pad">{list.error}</div>}
        {list.data && all.length === 0 && <div className="pad d">no app has a domain yet, add one when you create or edit an app, or in berth.yml</div>}
        {all.length > 0 && (
          <table className="tbl">
            <thead>
              <tr>
                <th>domain</th>
                <th>app</th>
                <th>https</th>
                <th>dns</th>
              </tr>
            </thead>
            <tbody>
              {all.map((d) => (
                <tr key={d.domain}>
                  <td>
                    <b>{d.domain}</b>
                    {d.redirects_to && <div className="d">→ {d.redirects_to}</div>}
                  </td>
                  <td>
                    <Link to={`/apps/${d.app}`} className="p">
                      {d.app}
                    </Link>
                  </td>
                  <td>
                    <span className={d.https === "valid" ? "ok" : d.https === "failed" ? "r" : "d"}>{HTTPS[d.https]}</span>
                    {d.expires_at && <div className="d">ends {until(d.expires_at)}</div>}
                    {d.error && <div className="r wrap">{d.error}</div>}
                  </td>
                  <td>
                    <div className="d">{d.addresses.length ? `resolves to ${d.addresses.join(", ")}` : "resolves to nothing"}</div>
                    <DnsRecord d={d} onDone={refresh} />
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </Box>

      <Ports />

      <Box
        title="vercel"
        right={dns.data && <span className={dns.data.connected ? "ok" : "d"}>{dns.data.connected ? (dns.data.team ?? "connected") : "not connected"}</span>}
      >
        {dns.error && <div className="r pad">{dns.error}</div>}
        {dns.data?.connected ? (
          <Vercel dns={dns.data} onDone={refresh} />
        ) : dns.data && can("admin") ? (
          <Connect onDone={refresh} />
        ) : (
          dns.data && <div className="pad d">an admin can connect a Vercel account here</div>
        )}
      </Box>
    </>
  );
}
