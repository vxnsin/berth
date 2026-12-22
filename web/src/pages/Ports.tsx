import { api, useLive, type PortCheck } from "../api";
import { useMe } from "../auth";
import { Link } from "../router";
import { Box } from "../ui";
import { useAction } from "./Account";

const STATE: Record<PortCheck["state"], string> = {
  open: "open",
  closed: "closed",
  local: "not in use",
  waiting: "checking…",
  unknown: "unknown",
};

/** Ports the internet should reach. On the overview only when one is closed. */
export function Ports({ onlyClosed }: { onlyClosed?: boolean }) {
  const { can } = useMe();
  const { data, refresh } = useLive(api.ports, 10_000);
  const a = useAction();
  const list = (data?.ports ?? []).filter((p) => !onlyClosed || p.state === "closed");
  if (!data || list.length === 0) return null;
  const closed = list.some((p) => p.state === "closed");
  return (
    <Box
      title="ports from the internet"
      className="a-scan"
      right={closed ? <span className="r">not reachable</span> : !data.on && <span className="d">check is off</span>}
    >
      {a.error && <div className="r pad wrap">{a.error}</div>}
      <table className="tbl">
        <thead>
          <tr>
            <th>port</th>
            <th>internet</th>
            <th>apps</th>
          </tr>
        </thead>
        <tbody>
          {list.map((p) => (
            <tr key={`${p.port}/${p.proto}`}>
              <td>
                <b>{p.port}</b> <span className="d">{p.proto}</span>
              </td>
              <td>
                <span className={p.state === "open" ? "ok" : p.state === "closed" ? "r" : "d"}>
                  {p.checking ? STATE.waiting : STATE[p.state]}
                </span>
                {p.detail && <div className="d wrap">{p.detail}</div>}
              </td>
              <td style={{ whiteSpace: "nowrap" }}>
                {p.apps.map((n) => (
                  <div key={n}>
                    <Link to={`/apps/${n}`} className="p">
                      {n}
                    </Link>
                  </div>
                ))}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      {(closed || (data.on && can("deploy"))) && (
        <div className="pad">
          {closed && (
            <div className="d wrap">
              Forwarded already? A firewall can block it too, and behind CGNAT or DS-Lite no router setting opens a port; ask your
              provider for a public IPv4 address.
            </div>
          )}
          {data.on && can("deploy") && (
            <div className="actions">
              <button
                className="btn small"
                disabled={a.busy || list.some((p) => p.checking)}
                onClick={() =>
                  a.run(async () => {
                    await api.checkPorts();
                    refresh();
                  })
                }
              >
                check again
              </button>
            </div>
          )}
        </div>
      )}
    </Box>
  );
}
