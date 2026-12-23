import { useEffect, useState, type FormEvent } from "react";
import { api, useLive, type AppInput } from "../api";
import { useMe } from "../auth";
import { Link, navigate } from "../router";
import { Box } from "../ui";
import { FromGit } from "./Git";
import { Unlock } from "./Unlock";

function parseEnv(text: string): Record<string, string> | string {
  const env: Record<string, string> = {};
  for (const [i, raw] of text.split("\n").entries()) {
    const line = raw.trim();
    if (!line || line.startsWith("#")) continue;
    const eq = line.indexOf("=");
    if (eq < 1) return `line ${i + 1}: expected KEY=VALUE`;
    env[line.slice(0, eq).trim()] = line.slice(eq + 1);
  }
  return env;
}

export function NewApp({ from }: { from: string | null }) {
  const { can } = useMe();
  const [name, setName] = useState("");
  const [image, setImage] = useState("");
  const [port, setPort] = useState("");
  const [hostPort, setHostPort] = useState("");
  const [env, setEnv] = useState("");
  // Names of variables whose values are not loaded; they stay as they are.
  const [hidden, setHidden] = useState<string[]>([]);
  const [domains, setDomains] = useState("");
  const dns = useLive(api.dns, 60_000);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    if (!from) return;
    api
      .app(from)
      .then((a) => {
        setName(a.name);
        setImage(a.image);
        setPort(a.port ? String(a.port) : "");
        setHostPort(a.fixed_port && a.host_port ? String(a.host_port) : "");
        setDomains(a.domains.join(" "));
        setHidden(Object.keys(a.env));
      })
      .catch((e) => setError(String(e.message ?? e)));
  }, [from]);

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    const parsed = parseEnv(env);
    if (typeof parsed === "string") return setError(parsed);
    const input: AppInput = { name: name.trim(), image: image.trim(), domains: domains.toLowerCase().split(/[\s,]+/).filter(Boolean) };
    if (hidden.length === 0) input.env = parsed;
    if (port) input.port = Number(port);
    if (port && hostPort) input.host_port = Number(hostPort);
    setBusy(true);
    setError(null);
    try {
      const res = await api.apply(input);
      navigate(`/apps/${res.app.name}?job=${res.job}`);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
      setBusy(false);
    }
  };

  return (
    <>
      <section className="ph">
        <div className="path">
          <span className="r">~</span>/<Link to="/">harbor</Link>/{from ? `${from}/edit` : "new"}
        </div>
        <h1 className="gl">{from ? `edit ${from}` : "new app"}</h1>
        <p className="lead">
          {from
            ? "berth replaces the container when something changes. The local port stays the same."
            : "An image from any registry. berth pulls it, starts it and keeps it running."}
        </p>
      </section>

      <Box title={from ? "berth deploy" : "berth deploy"} className="a-scan">
        <form className="form" onSubmit={submit}>
          <label>
            <span>name</span>
            <input
              value={name}
              onChange={(e) => setName(e.target.value.toLowerCase())}
              placeholder="web"
              pattern="[a-z][a-z0-9\-]{0,39}"
              title="a-z, 0-9 and -, starting with a letter"
              required
              disabled={!!from}
              autoFocus={!from}
            />
          </label>
          <label>
            <span>image</span>
            <input value={image} onChange={(e) => setImage(e.target.value)} placeholder="traefik/whoami" required />
          </label>
          <div className="row2">
            <label>
              <span>container port</span>
              <input value={port} onChange={(e) => setPort(e.target.value)} placeholder="80" inputMode="numeric" pattern="[0-9]*" />
            </label>
            <label>
              <span>local port</span>
              <input
                value={hostPort}
                onChange={(e) => setHostPort(e.target.value)}
                placeholder="auto"
                inputMode="numeric"
                pattern="[0-9]*"
                disabled={!port}
              />
            </label>
          </div>
          <p className="hint d">The container port is published on 127.0.0.1 only. Leave the local port empty to get a free one from 20000.</p>
          <label>
            <span>domains, separated by spaces</span>
            <input
              value={domains}
              onChange={(e) => setDomains(e.target.value)}
              placeholder={`notes.${dns.data?.zones.find((z) => z.auto)?.zone ?? "example.com"}`}
              spellCheck={false}
              disabled={!port}
            />
          </label>
          {!!dns.data?.zones.length && (
            <div className="actions">
              <span className="d">at vercel:</span>
              {dns.data.zones.map((z) => (
                <button
                  key={z.zone}
                  type="button"
                  className="btn small"
                  disabled={!port}
                  title={z.auto ? "berth sets the DNS record" : "you set the DNS record"}
                  onClick={() => setDomains((d) => `${d.trim()} ${name || "app"}.${z.zone}`.trim())}
                >
                  + {name || "app"}.{z.zone}
                </button>
              ))}
            </div>
          )}
          {from && hidden.length > 0 ? (
            <div>
              <p className="hint d">environment, stays as it is: {hidden.join(", ")}</p>
              <Unlock
                label="show and edit values"
                load={async (pw) => {
                  const { env } = await api.reveal(from, pw);
                  setEnv(Object.entries(env).map(([k, v]) => `${k}=${v}`).join("\n"));
                  setHidden([]);
                }}
              />
            </div>
          ) : (
            <label>
              <span>environment</span>
              <textarea value={env} onChange={(e) => setEnv(e.target.value)} placeholder={"KEY=value\nOTHER=value"} rows={4} spellCheck={false} />
            </label>
          )}
          {error && <div className="r">{error}</div>}
          <div className="actions">
            <button className="btn primary" disabled={busy}>
              {busy ? "deploying…" : "deploy ↵"}
            </button>
            <Link to={from ? `/apps/${from}` : "/"} className="btn">
              cancel
            </Link>
          </div>
        </form>
      </Box>

      {!from && can("admin") && <FromGit />}
    </>
  );
}
