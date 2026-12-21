import { useEffect, useRef, type ReactNode } from "react";
import type { Job } from "./api";

export function Box({ title, right, className, children }: { title: string; right?: ReactNode; className?: string; children: ReactNode }) {
  return (
    <section className={`box ${className ?? ""}`}>
      <div className="tb">
        <i />
        <i />
        <i />
        <span className="t">{title}</span>
        {right && <span className="tb-right">{right}</span>}
      </div>
      {children}
    </section>
  );
}

const STATUS_CLASS: Record<string, string> = {
  running: "ok",
  stopped: "d",
  exited: "r",
  unknown: "r",
};

export function Status({ value }: { value: string }) {
  return <span className={`status ${STATUS_CLASS[value] ?? "p"}`}>{value}</span>;
}

function JobOutput({ lines }: { lines: string[] }) {
  const ref = useRef<HTMLPreElement>(null);
  useEffect(() => {
    const el = ref.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [lines]);
  return (
    <pre ref={ref} className="job-output">
      {lines.join("\n")}
    </pre>
  );
}

export function JobView({ job }: { job: Job }) {
  return (
    <div className="job">
      {job.steps.length === 0 && job.state === "ok" && <div className="step d">{job.action === "delete" ? "deleted" : "nothing to change"}</div>}
      {job.steps.map((s, i) => (
        <div key={i} className="step">
          <span className="sn">{s.name}</span>
          <span className="sd">{s.detail}</span>
          <span className={s.state === "ok" ? "ok" : s.state === "failed" ? "r" : "p"}>
            {s.state === "running" ? (
              <>
                running<span className="cur">_</span>
              </>
            ) : (
              s.state
            )}
          </span>
        </div>
      ))}
      {job.state === "queued" && <div className="step d">waiting for the job before it</div>}
      {!!job.output?.length && <JobOutput lines={job.output} />}
      {job.state === "running" && job.steps.length === 0 && !job.output?.length && (
        <div className="step p">
          starting<span className="cur">_</span>
        </div>
      )}
      {job.error && <pre className="job-error">{job.error}</pre>}
    </div>
  );
}

export function duration(secs: number) {
  const d = Math.floor(secs / 86400);
  const h = Math.floor((secs % 86400) / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  const pad = (v: number) => String(v).padStart(2, "0");
  return `${d > 0 ? `${d}d ` : ""}${pad(h)}:${pad(m)}:${pad(s)}`;
}

export function until(ts: number) {
  const s = ts - Math.floor(Date.now() / 1000);
  if (s <= 0) return "expired";
  if (s < 3600) return `in ${Math.ceil(s / 60)}m`;
  if (s < 86400) return `in ${Math.floor(s / 3600)}h`;
  return `in ${Math.floor(s / 86400)}d`;
}

export function ago(ts: number) {
  const s = Math.max(0, Math.floor(Date.now() / 1000) - ts);
  if (s < 60) return `${s}s ago`;
  if (s < 3600) return `${Math.floor(s / 60)}m ago`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ago`;
  return `${Math.floor(s / 86400)}d ago`;
}
