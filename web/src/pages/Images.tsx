import { api, useLive, type ImageInfo } from "../api";
import { useMe } from "../auth";
import { Link, navigate } from "../router";
import { Box, ago } from "../ui";
import { useAction } from "./Account";

const STATE: Record<ImageInfo["state"], string> = {
  current: "newest image",
  available: "new image available",
  fixed: "fixed image",
  unknown: "not checked",
};

/** Whether the registry has a newer image, in the facts of an app. */
export function ImageRow({ app }: { app: string }) {
  const { can } = useMe();
  const { data, refresh } = useLive(api.images, 15_000);
  const a = useAction();
  const i = data?.apps.find((x) => x.app === app);
  if (!data || !i) return null;
  const update = () =>
    a.run(async () => {
      const { job } = await api.updateImage(app);
      navigate(`/apps/${app}?job=${job}`);
      refresh();
    });
  const auto = () =>
    a.run(async () => {
      await api.setAutoUpdate(app, !i.auto);
      refresh();
    });
  const check = () =>
    a.run(async () => {
      await api.checkImages();
      refresh();
    });
  return (
    <div>
      <dt>image</dt>
      <dd>
        <span className={i.state === "available" ? "r" : i.state === "current" ? "ok" : "d"}>
          {i.state === "unknown" && i.detail ? "unknown" : STATE[i.state]}
        </span>
        {i.checked_at && <span className="d"> checked {ago(i.checked_at)}</span>}
        {i.detail && <div className="d wrap">{i.detail}</div>}
        <div className="d">
          automatic updates {i.auto ? "on" : "off"}
          {i.auto_in_file && ", set in berth.yml"}
          {i.auto && !data.on && ", but the regular check is off"}
        </div>
        {can("deploy") && (
          <div className="actions">
            {i.state === "available" ? (
              <button className="btn small primary" disabled={a.busy} onClick={update}>
                update
              </button>
            ) : (
              i.state !== "fixed" && (
                <button className="btn small" disabled={a.busy || data.checking} onClick={check}>
                  {a.busy || data.checking ? "checking…" : "check now"}
                </button>
              )
            )}
            {!i.auto_in_file && (
              <button className="btn small" disabled={a.busy} onClick={auto}>
                {i.auto ? "stop automatic updates" : "update automatically"}
              </button>
            )}
          </div>
        )}
        {a.error && <div className="r wrap">{a.error}</div>}
      </dd>
    </div>
  );
}

/** On the overview, only when there is something to install. */
export function NewImages() {
  const { data } = useLive(api.images, 30_000);
  const list = (data?.apps ?? []).filter((i) => i.state === "available");
  if (list.length === 0) return null;
  return (
    <Box title="new images" className="a-scan">
      <table className="tbl">
        <tbody>
          {list.map((i) => (
            <tr key={i.app}>
              <td>
                <Link to={`/apps/${i.app}`} className="p">
                  {i.app}
                </Link>
              </td>
              <td>{i.image}</td>
              <td className="d">{i.detail ?? (i.auto ? "updates automatically" : "")}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </Box>
  );
}
