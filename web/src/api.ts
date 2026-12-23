import { useEffect, useRef, useState } from "react";

export type Health = {
  version: string;
  target: string;
  uptime_secs: number;
  data_dir: string;
  edge?: string;
  lan?: string;
  runtime: { driver: string; ok: boolean; version?: string; os?: string; error?: string };
};

export type App = {
  name: string;
  image: string;
  port: number | null;
  host_port: number | null;
  /** Names only; the values come with `reveal`. */
  env: Record<string, string>;
  desired: "running" | "stopped";
  created_at: number;
  updated_at: number;
  status: string;
  container: string | null;
  url: string | null;
  urls: string[];
  project: string | null;
  service: string | null;
  expose: "local" | "lan" | "internal";
  command?: string[];
  ports?: string[];
  volumes: Record<string, string>;
  secrets: string[];
  domains: string[];
  health?: { http: string; timeout: number };
  memory?: number;
  cpus?: number;
  built: boolean;
  fixed_port: boolean;
  redirects?: string[];
  path?: string;
  strip_path?: boolean;
  login?: Record<string, string>;
  headers?: Record<string, string>;
};

export type Release = {
  n: number;
  image: string;
  image_id: string | null;
  live: boolean;
  created_at: number;
  live_at: number;
  changes: string[];
};

/** The app's address by name, or its port on this machine while the proxy is off. */
export const addressOf = (a: App) => {
  const here = /(^|\.)localhost$|^127\./.test(location.hostname);
  // On another device the .localhost names would point at that device.
  return here ? (a.urls[0] ?? a.url) : (a.urls.find((u) => !new URL(u).hostname.endsWith(".localhost")) ?? null);
};

export type Lan = {
  on: boolean;
  name: string;
  url: string | null;
  addresses: string[];
  renamed: boolean;
  error: string | null;
};

export type Project = {
  name: string;
  updated_by: string;
  created_at: number;
  updated_at: number;
  apps: App[];
};

export type Domain = {
  domain: string;
  app: string;
  project: string | null;
  redirects_to: string | null;
  addresses: string[];
  https: "off" | "waiting" | "issuing" | "valid" | "failed";
  expires_at: number | null;
  error: string | null;
  next_try: number | null;
  dns: { zone: string; state: "manual" | "pending" | "ok" | "conflict" | "failed"; detail: string | null } | null;
};

export type PortCheck = {
  port: number;
  proto: "tcp" | "udp";
  apps: string[];
  state: "open" | "closed" | "local" | "waiting" | "unknown";
  detail: string | null;
  checked_at: number | null;
  checking: boolean;
};

export type ImageInfo = {
  app: string;
  image: string;
  state: "current" | "available" | "fixed" | "unknown";
  detail: string | null;
  auto: boolean;
  auto_in_file: boolean;
  checked_at: number | null;
};

export type Update = {
  current: string;
  available: { version: string; notes: string; url: string } | null;
  checked_at: number | null;
  blocked: string | null;
  step: string | null;
  error: string | null;
};

export type Dns = {
  connected: boolean;
  team: string | null;
  address: string | null;
  /** The address follows the public IP of the machine. */
  address_auto: boolean;
  address_checked_at: number | null;
  address_warning: string | null;
  suggestion: string | null;
  zones: { zone: string; auto: boolean; served: boolean }[];
  error: string | null;
};

export type SecretMeta = { key: string; updated_by: string; updated_at: number };

export type Step = { name: string; detail: string; state: "running" | "ok" | "failed" };

export type Job = {
  id: number;
  app: string;
  action: string;
  state: "queued" | "running" | "ok" | "failed";
  steps: Step[];
  output?: string[];
  output_lines?: number;
  error: string | null;
  started_at: number;
  finished_at: number | null;
};

export type AppInput = {
  name: string;
  image: string;
  port?: number;
  host_port?: number;
  /** Left out, the app keeps the variables it has. */
  env?: Record<string, string>;
  domains?: string[];
};

export type Role = "owner" | "admin" | "developer" | "viewer";
export type Scope = "read" | "deploy" | "delete" | "admin";
export type Perm = "read" | "logs" | "deploy" | "delete" | "admin";

export type User = { id: number; email: string; name: string; role: Role; totp: boolean; created_at: number };
export type Me = User & { via: string; scopes: Scope[]; perms: Perm[]; recovery_codes_left: number | null };
export type AuthState = { setup_required: boolean; user: Me | null };
export type Session = { id: number; created_at: number; last_seen: number; agent: string; ip: string; current: boolean };
export type Token = {
  id: number;
  user_id: number;
  user: string;
  name: string;
  scopes: Scope[];
  created_at: number;
  expires_at: number | null;
  last_used: number | null;
};
export type Invite = { id: number; role: Role; note: string; created_by: string | null; created_at: number; expires_at: number };
export type AuditEntry = { id: number; at: number; actor: string; via: string; action: string; target: string; detail: string; ip: string };

export class ApiError extends Error {
  constructor(message: string, readonly status = 0, readonly totp = false) {
    super(message);
  }
}

const signedOut = new Set<() => void>();
/** Called whenever berthd says the session is gone, so the app can show the sign-in page. */
export function onSignedOut(fn: () => void) {
  signedOut.add(fn);
  return () => {
    signedOut.delete(fn);
  };
}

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
  if (!res.ok) {
    if (res.status === 401 && !path.startsWith("/api/auth/")) signedOut.forEach((f) => f());
    throw new ApiError(data?.error ?? `berthd answered ${res.status}`, res.status, !!data?.totp);
  }
  return data as T;
}

export interface GitSource {
  project: string;
  repo: string;
  branch: string;
  folder: string;
  commit: string | null;
  deployed_at: number | null;
  error: string | null;
  step: string | null;
  jobs: number[];
  warning: string | null;
}

export const api = {
  health: () => call<Health>("GET", "/api/health"),
  apps: () => call<App[]>("GET", "/api/apps"),
  app: (name: string) => call<App>("GET", `/api/apps/${encodeURIComponent(name)}`),
  jobs: () => call<Job[]>("GET", "/api/jobs"),
  apply: (input: AppInput) => call<{ job: number; app: App }>("POST", "/api/apps", input),
  releases: (name: string) => call<Release[]>("GET", `/api/apps/${encodeURIComponent(name)}/releases`),
  rollback: (name: string, to: number) => call<{ job: number }>("POST", `/api/apps/${encodeURIComponent(name)}/rollback`, { to }),
  action: (name: string, action: "start" | "stop" | "restart") =>
    call<{ job: number }>("POST", `/api/apps/${encodeURIComponent(name)}/${action}`),
  remove: (name: string) => call<{ job: number }>("DELETE", `/api/apps/${encodeURIComponent(name)}`),
  reveal: (name: string, password: string) =>
    call<{ env: Record<string, string>; file: string }>("POST", `/api/apps/${encodeURIComponent(name)}/reveal`, { password }),
  revealProject: (name: string, password: string) =>
    call<{ file: string }>("POST", `/api/projects/${encodeURIComponent(name)}/reveal`, { password }),
  lan: () => call<Lan>("GET", "/api/lan"),
  setLan: (b: { on: boolean; name?: string }) => call<Lan>("PUT", "/api/lan", b),
  domains: () => call<Domain[]>("GET", "/api/domains"),
  retryDomain: (domain: string) => call<null>("POST", `/api/domains/${encodeURIComponent(domain)}/retry`),
  replaceRecord: (domain: string, conflict: string) =>
    call<null>("POST", `/api/domains/${encodeURIComponent(domain)}/replace`, { conflict }),
  images: () => call<{ on: boolean; checking: boolean; apps: ImageInfo[] }>("GET", "/api/images"),
  checkImages: () => call<unknown>("POST", "/api/images/check"),
  updateImage: (name: string) => call<{ job: number }>("POST", `/api/apps/${encodeURIComponent(name)}/update`),
  setAutoUpdate: (name: string, on: boolean) =>
    call<null>("PUT", `/api/apps/${encodeURIComponent(name)}/auto-update`, { on }),
  git: () => call<{ on: boolean; token: boolean; projects: GitSource[] }>("GET", "/api/git"),
  gitConnect: (b: { repo: string; branch?: string; folder: string; replace: boolean }) => call<{ project: string }>("POST", "/api/git", b),
  gitDeploy: (project: string) => call<null>("POST", `/api/git/${encodeURIComponent(project)}/deploy`),
  gitDisconnect: (project: string) => call<null>("DELETE", `/api/git/${encodeURIComponent(project)}`),
  gitLogin: (token: string) => call<{ login: string }>("PUT", "/api/git/token", { token }),
  gitLogout: () => call<null>("DELETE", "/api/git/token"),
  ports: () => call<{ on: boolean; ports: PortCheck[] }>("GET", "/api/ports"),
  checkPorts: () => call<unknown>("POST", "/api/ports/check"),
  update: () => call<Update>("GET", "/api/update"),
  checkUpdate: () => call<Update>("POST", "/api/update/check"),
  startUpdate: (version: string) => call<Update>("POST", "/api/update", { version }),
  dns: () => call<Dns>("GET", "/api/dns"),
  connectVercel: (b: { token: string; team?: string }) => call<Dns>("PUT", "/api/dns/vercel", b),
  disconnectVercel: () => call<Dns>("DELETE", "/api/dns/vercel"),
  setDnsAddress: (address: string) => call<Dns>("PUT", "/api/dns/address", { address }),
  setDnsZone: (zone: string, auto: boolean) => call<Dns>("PUT", `/api/dns/zones/${encodeURIComponent(zone)}`, { auto }),
  projects: () => call<Project[]>("GET", "/api/projects"),
  project: (name: string) => call<Project>("GET", `/api/projects/${encodeURIComponent(name)}`),
  down: (name: string, volumes: boolean) =>
    call<{ jobs: { app: string; job: number }[] }>("DELETE", `/api/projects/${encodeURIComponent(name)}?volumes=${volumes}`),
  secrets: (scope: string) => call<SecretMeta[]>("GET", `/api/secrets/${encodeURIComponent(scope)}`),
  setSecret: (scope: string, key: string, value: string) =>
    call<null>("PUT", `/api/secrets/${encodeURIComponent(scope)}/${encodeURIComponent(key)}`, { value }),
  removeSecret: (scope: string, key: string) =>
    call<null>("DELETE", `/api/secrets/${encodeURIComponent(scope)}/${encodeURIComponent(key)}`),

  state: () => call<AuthState>("GET", "/api/auth/state"),
  setup: (b: { email: string; name?: string; password: string }) => call<{ user: User }>("POST", "/api/auth/setup", b),
  login: (b: { email: string; password: string; code?: string }) => call<{ user: User }>("POST", "/api/auth/login", b),
  logout: () => call<{ ok: boolean }>("POST", "/api/auth/logout"),

  profile: (b: { name?: string; email?: string }) => call<User>("PATCH", "/api/account", b),
  password: (current: string, password: string) =>
    call<{ ended_sessions: number }>("POST", "/api/account/password", { current, password }),
  totpSetup: () => call<{ secret: string; uri: string; svg: string }>("POST", "/api/account/totp/setup"),
  totpEnable: (code: string) => call<{ recovery_codes: string[] }>("POST", "/api/account/totp/enable", { code }),
  totpDisable: (password: string) => call<{ ok: boolean }>("POST", "/api/account/totp/disable", { password }),
  sessions: () => call<Session[]>("GET", "/api/account/sessions"),
  endSession: (id: number) => call<{ ok: boolean }>("DELETE", `/api/account/sessions/${id}`),
  endOtherSessions: () => call<{ ended_sessions: number }>("DELETE", "/api/account/sessions"),

  tokens: (all = false) => call<Token[]>("GET", all ? "/api/tokens?all=true" : "/api/tokens"),
  createToken: (b: { name: string; scopes: Scope[]; expires_days?: number }) =>
    call<{ token: string; info: Token }>("POST", "/api/tokens", b),
  revokeToken: (id: number) => call<{ ok: boolean }>("DELETE", `/api/tokens/${id}`),

  users: () => call<User[]>("GET", "/api/users"),
  setRole: (id: number, role: Role) => call<User>("PATCH", `/api/users/${id}`, { role }),
  removeUser: (id: number) => call<{ ok: boolean }>("DELETE", `/api/users/${id}`),
  invites: () => call<Invite[]>("GET", "/api/invites"),
  createInvite: (b: { role: Role; expires_days: number; note: string }) =>
    call<{ id: number; token: string; path: string; expires_at: number }>("POST", "/api/invites", b),
  revokeInvite: (id: number) => call<{ ok: boolean }>("DELETE", `/api/invites/${id}`),
  lookupInvite: (token: string) =>
    call<{ role: Role; expires_at: number; created_by: string | null }>("GET", `/api/invites/lookup/${encodeURIComponent(token)}`),
  acceptInvite: (b: { token: string; email: string; name?: string; password: string }) =>
    call<{ user: User }>("POST", "/api/invites/accept", b),

  audit: (q: { before?: number; action?: string; actor?: string; limit?: number }) => {
    const p = new URLSearchParams();
    Object.entries(q).forEach(([k, v]) => v !== undefined && v !== "" && p.set(k, String(v)));
    return call<AuditEntry[]>("GET", `/api/audit?${p}`);
  },
};

type Listener = { apps: () => void; job: (job: Job) => void; open: (open: boolean) => void };
const listeners = new Set<Partial<Listener>>();
let source: EventSource | null = null;

export function closeEvents() {
  source?.close();
  source = null;
}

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
