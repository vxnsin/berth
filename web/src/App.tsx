import { useState } from "react";
import { useEvents } from "./api";
import { AppDetail } from "./pages/AppDetail";
import { NewApp } from "./pages/NewApp";
import { Overview } from "./pages/Overview";
import { Link, useLocation } from "./router";

export function App() {
  const { path, search } = useLocation();
  const [online, setOnline] = useState<boolean | null>(null);
  useEvents({ open: setOnline });

  const params = new URLSearchParams(search);
  let page;
  let crumb = "harbor";
  if (path === "/apps/new") {
    page = <NewApp key={search} from={params.get("from")} />;
    crumb = "new app";
  } else if (path.startsWith("/apps/")) {
    const name = decodeURIComponent(path.slice("/apps/".length));
    const job = Number(params.get("job")) || null;
    page = <AppDetail key={name} name={name} jobParam={job} />;
    crumb = name;
  } else {
    page = <Overview />;
  }

  const state = online === null ? "connecting" : online ? "online" : "offline";

  return (
    <>
      <header id="bar">
        <div className="grp">
          <Link to="/" className="logo">
            berth
          </Link>
          <Link to="/" className={`ws ${path === "/" ? "on" : ""}`}>
            harbor
          </Link>
          {path !== "/" && <span className="ws on">{crumb}</span>}
        </div>
        <span className="mid">{location.host}</span>
        <div className="grp">
          <span className={`pill dot ${state}`}>{state}</span>
        </div>
      </header>

      <main className="pg">{page}</main>

      <div id="crt" aria-hidden="true" />
    </>
  );
}
