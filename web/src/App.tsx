import { useState } from "react";
import { useEvents } from "./api";
import { AuthGate, useMe } from "./auth";
import { Account } from "./pages/Account";
import { AppDetail } from "./pages/AppDetail";
import { Domains } from "./pages/Domains";
import { ProjectDetail } from "./pages/ProjectDetail";
import { NewApp } from "./pages/NewApp";
import { Overview } from "./pages/Overview";
import { AcceptInvite, Login, Setup } from "./pages/SignIn";
import { Audit, Team } from "./pages/Team";
import { Link, useLocation } from "./router";

export function App() {
  const { path } = useLocation();
  const invite = path.startsWith("/invite/") ? decodeURIComponent(path.slice("/invite/".length)) : null;
  return (
    <>
      <AuthGate
        signedOut={(state, done) =>
          invite ? <AcceptInvite token={invite} done={done} /> : state.setup_required ? <Setup done={done} /> : <Login done={done} />
        }
      >
        <Shell />
      </AuthGate>
      <div id="crt" aria-hidden="true" />
    </>
  );
}

function Denied() {
  return (
    <section className="ph">
      <h1 className="gl">not for your role</h1>
      <p className="lead">Ask an admin if you need this page.</p>
    </section>
  );
}

function Shell() {
  const { me, can, signOut } = useMe();
  const { path, search } = useLocation();
  const [online, setOnline] = useState<boolean | null>(null);
  useEvents({ open: setOnline });

  const params = new URLSearchParams(search);
  let page;
  let crumb = "";
  if (path === "/apps/new") {
    page = can("deploy") ? <NewApp key={search} from={params.get("from")} /> : <Denied />;
    crumb = "new app";
  } else if (path.startsWith("/apps/")) {
    const name = decodeURIComponent(path.slice("/apps/".length));
    const job = Number(params.get("job")) || null;
    page = <AppDetail key={name} name={name} jobParam={job} />;
    crumb = name;
  } else if (path.startsWith("/projects/")) {
    const name = decodeURIComponent(path.slice("/projects/".length));
    page = <ProjectDetail key={name} name={name} />;
    crumb = name;
  } else if (path === "/account") {
    page = <Account />;
  } else if (path === "/domains") {
    page = <Domains />;
  } else if (path === "/team") {
    page = can("admin") ? <Team /> : <Denied />;
  } else if (path === "/audit") {
    page = can("admin") ? <Audit /> : <Denied />;
  } else if (path.startsWith("/invite/")) {
    page = (
      <section className="ph">
        <h1 className="gl">invite</h1>
        <p className="lead">You are signed in as {me.email}. Sign out first to join with a new account.</p>
      </section>
    );
  } else {
    page = <Overview />;
  }

  const state = online === null ? "connecting" : online ? "online" : "offline";
  const ws = (to: string, label: string) => (
    <Link to={to} className={`ws ${path === to ? "on" : ""}`}>
      {label}
    </Link>
  );

  return (
    <>
      <header id="bar">
        <div className="grp">
          <Link to="/" className="logo">
            berth
          </Link>
          {ws("/", "harbor")}
          {crumb && <span className="ws on">{crumb}</span>}
          {ws("/domains", "domains")}
          {can("admin") && ws("/team", "team")}
          {can("admin") && ws("/audit", "audit")}
        </div>
        <span className="mid">{location.host}</span>
        <div className="grp">
          <span className={`pill dot ${state}`}>{state}</span>
          <Link to="/account" className={`pill user ${path === "/account" ? "on" : ""}`}>
            {me.name} <span className="d">· {me.role}</span>
          </Link>
          <button className="pill out" onClick={signOut} title="sign out">
            sign out
          </button>
        </div>
      </header>

      <main className="pg">{page}</main>
    </>
  );
}
