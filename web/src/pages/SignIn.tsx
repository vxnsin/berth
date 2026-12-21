import { useEffect, useState, type FormEvent, type ReactNode } from "react";
import { api, ApiError, type Role } from "../api";
import { Mosaic } from "../Mosaic";
import { navigate } from "../router";
import { Box } from "../ui";

function Card({ title, lead, children }: { title: string; lead: ReactNode; children: ReactNode }) {
  return (
    <main className="signin">
      <div className="signin-mark">
        <Mosaic word="berth" tile={7} />
      </div>
      <Box title={title} className="a-scan">
        <p className="lead pad">{lead}</p>
        {children}
      </Box>
    </main>
  );
}

function useSubmit(action: () => Promise<void>) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setBusy(true);
    setError(null);
    try {
      await action();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };
  return { busy, error, setError, submit };
}

function Field(props: { label: string; value: string; set: (v: string) => void; type?: string; auto?: string; focus?: boolean; optional?: boolean }) {
  return (
    <label>
      <span>{props.label}</span>
      <input
        type={props.type ?? "text"}
        value={props.value}
        onChange={(e) => props.set(e.target.value)}
        autoComplete={props.auto}
        autoFocus={props.focus}
        required={!props.optional}
        minLength={props.auto === "new-password" ? 10 : undefined}
      />
    </label>
  );
}

function NewAccount({ submitLabel, onSubmit }: { submitLabel: string; onSubmit: (b: { email: string; name: string; password: string }) => Promise<void> }) {
  const [email, setEmail] = useState("");
  const [name, setName] = useState("");
  const [pw, setPw] = useState("");
  const [pw2, setPw2] = useState("");
  const { busy, error, setError, submit } = useSubmit(() => onSubmit({ email: email.trim(), name: name.trim(), password: pw }));
  return (
    <form
      className="form"
      onSubmit={(e) => {
        if (pw !== pw2) {
          e.preventDefault();
          setError("the passwords do not match");
          return;
        }
        submit(e);
      }}
    >
      <Field label="email" value={email} set={setEmail} type="email" auto="username" focus />
      <Field label="name (optional)" value={name} set={setName} auto="name" optional />
      <div className="row2">
        <Field label="password" value={pw} set={setPw} type="password" auto="new-password" />
        <Field label="again" value={pw2} set={setPw2} type="password" auto="new-password" />
      </div>
      <p className="hint d">At least 10 characters. A few random words work well.</p>
      {error && <div className="r">{error}</div>}
      <div className="actions">
        <button className="btn primary" disabled={busy}>
          {busy ? "working…" : submitLabel}
        </button>
      </div>
    </form>
  );
}

export function Setup({ done }: { done: () => void }) {
  return (
    <Card
      title="berth setup"
      lead={
        <>
          This harbor has no accounts yet. The first account is the <b>owner</b>: it can invite people and change every
          setting. It can only be created on the machine berthd runs on.
        </>
      }
    >
      <NewAccount
        submitLabel="create owner ↵"
        onSubmit={async (b) => {
          await api.setup({ email: b.email, name: b.name || undefined, password: b.password });
          done();
        }}
      />
    </Card>
  );
}

export function Login({ done }: { done: () => void }) {
  const [email, setEmail] = useState("");
  const [pw, setPw] = useState("");
  const [code, setCode] = useState("");
  const [needCode, setNeedCode] = useState(false);
  const { busy, error, setError, submit } = useSubmit(async () => {
    try {
      await api.login({ email: email.trim(), password: pw, code: needCode ? code : undefined });
      done();
    } catch (e) {
      if (e instanceof ApiError && e.totp && !needCode) {
        setNeedCode(true);
        return;
      }
      throw e;
    }
  });
  return (
    <Card title="berth login" lead="Sign in to manage this harbor.">
      <form className="form" onSubmit={submit}>
        {!needCode ? (
          <>
            <Field label="email" value={email} set={setEmail} type="email" auto="username" focus />
            <Field label="password" value={pw} set={setPw} type="password" auto="current-password" />
          </>
        ) : (
          <>
            <label>
              <span>code from your authenticator app</span>
              <input
                value={code}
                onChange={(e) => setCode(e.target.value)}
                autoComplete="one-time-code"
                autoFocus
                required
                placeholder="123456"
              />
            </label>
            <p className="hint d">Lost your phone? Enter one of your recovery codes instead.</p>
          </>
        )}
        {error && <div className="r">{error}</div>}
        <div className="actions">
          <button className="btn primary" disabled={busy}>
            {busy ? "checking…" : "sign in ↵"}
          </button>
          {needCode && (
            <button
              type="button"
              className="btn"
              onClick={() => {
                setNeedCode(false);
                setCode("");
                setError(null);
              }}
            >
              back
            </button>
          )}
        </div>
      </form>
    </Card>
  );
}

export function AcceptInvite({ token, done }: { token: string; done: () => void }) {
  const [invite, setInvite] = useState<{ role: Role; created_by: string | null } | null>(null);
  const [gone, setGone] = useState<string | null>(null);
  useEffect(() => {
    api
      .lookupInvite(token)
      .then(setInvite)
      .catch((e) => setGone(e instanceof Error ? e.message : String(e)));
  }, [token]);

  if (gone) {
    return (
      <Card title="berth invite" lead={<span className="r">{gone}</span>}>
        <p className="pad d">Ask whoever sent the link for a new one.</p>
      </Card>
    );
  }
  if (!invite) return <div className="gate d">checking invite…</div>;
  return (
    <Card
      title="berth invite"
      lead={
        <>
          {invite.created_by ?? "Someone"} invited you to this harbor as <b>{invite.role}</b>. Pick the email and password
          you will sign in with.
        </>
      }
    >
      <NewAccount
        submitLabel="join ↵"
        onSubmit={async (b) => {
          await api.acceptInvite({ token, email: b.email, name: b.name || undefined, password: b.password });
          navigate("/");
          done();
        }}
      />
    </Card>
  );
}
