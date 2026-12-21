import { useEffect, useRef, useState } from "react";

export type Health = {
  version: string;
  target: string;
  uptime_secs: number;
  data_dir: string;
  runtime: { driver: string; ok: boolean; version?: string; os?: string; error?: string };
};

export type App = {
  name: string;
  image: string;
  port: number | null;
  host_port: number | null;
  env: Record<string, string>;
  desired: "running" | "stopped";
  created_at: number;
  updated_at: number;
  status: string;
  container: string | null;
  url: string | null;
};

export type Step = { name: string; detail: string; state: "running" | "ok" | "failed" };

export type Job = {
  id: number;
  app: string;
  action: string;
  state: "running" | "ok" | "failed";
  steps: Step[];
  error: string | null;
  started_at: number;
  finished_at: number | null;
};

export type AppInput = {
  name: string;
  image: string;
  port?: number;
  host_port?: number;
  env: Record<string, string>;
};

export class ApiError extends Error {}

async function call<T>(method: string, path: string, body?: unknown): Promise<T> {
  let res: Response;
  try {
    res = await fetch(path, {
      method,
      headers: body ? { "content-type": "application/json" } : undefined,
      body: body ? JSON.stringify(body) : undefined,
    });
  } catch {
    throw new ApiError("berthd is not reachable");
  }
  const data = await res.json().catch(() => null);
  if (!res.ok) throw new ApiError(data?.error ?? `berthd answered ${res.status}`);
  return data as T;
}

export const api = {
  health: () => call<Health>("GET", "/api/health"),
  apps: () => call<App[]>("GET", "/api/apps"),
  app: (name: string) => call<App>("GET", `/api/apps/${encodeURIComponent(name)}`),
  jobs: () => call<Job[]>("GET", "/api/jobs"),
  apply: (input: AppInput) => call<{ job: number; app: App }>("POST", "/api/apps", input),
  action: (name: string, action: "start" | "stop" | "restart") =>
    call<{ job: number }>("POST", `/api/apps/${encodeURIComponent(name)}/${action}`),
  remove: (name: string) => call<{ job: number }>("DELETE", `/api/apps/${encodeURIComponent(name)}`),
};

type Listener = { apps: () => void; job: (job: Job) => void; open: (open: boolean) => void };
const listeners = new Set<Partial<Listener>>();
let source: EventSource | null = null;

function ensureSource() {
  if (source) return;
  source = new EventSource("/api/events");
  source.addEventListener("apps", () => listeners.forEach((l) => l.apps?.()));
  source.addEventListener("job", (e) => {
    const job = JSON.parse((e as MessageEvent).data) as Job;
    listeners.forEach((l) => l.job?.(job));
  });
  source.onopen = () => listeners.forEach((l) => l.open?.(true));
  source.onerror = () => listeners.forEach((l) => l.open?.(false));
}

export function useEvents(handlers: Partial<Listener>) {
  const ref = useRef(handlers);
  ref.current = handlers;
  useEffect(() => {
    ensureSource();
    const l: Partial<Listener> = {
      apps: () => ref.current.apps?.(),
      job: (j) => ref.current.job?.(j),
      open: (o) => ref.current.open?.(o),
    };
    listeners.add(l);
    return () => {
      listeners.delete(l);
    };
  }, []);
}

/** Loads once, again on every "apps" event, and every `poll` ms as a fallback. */
export function useLive<T>(load: () => Promise<T>, poll = 10_000) {
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState<string | null>(null);
  const loadRef = useRef(load);
  loadRef.current = load;
  const refresh = useRef(async () => {
    try {
      setData(await loadRef.current());
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }).current;
  useEffect(() => {
    refresh();
    const id = setInterval(refresh, poll);
    return () => clearInterval(id);
  }, [refresh, poll]);
  useEvents({ apps: refresh, open: (o) => o && refresh() });
  return { data, error, refresh };
}
