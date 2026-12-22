// Updates a running berthd to a second build, then lets an update fail and expects the old one back.
// usage: node scripts/update-test.mjs <folder with old programs> <folder with programs of version 9.0.0>
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";

const [oldDir, newDir] = process.argv.slice(2).map((d) => path.resolve(d));
const win = process.platform === "win32";
const exe = win ? ".exe" : "";
const root = fs.mkdtempSync(path.join(os.tmpdir(), "berth update-"));
const bin = path.join(root, "bin");
const data = path.join(root, "data");
const files = path.join(root, "files");
for (const d of [bin, data, files]) fs.mkdirSync(d);
const daemon = path.join(bin, `berthd${exe}`);
const fail = (why) => {
  throw new Error(why);
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const names = win
  ? ["berth-x86_64-pc-windows-msvc.zip"]
  : ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl", "x86_64-apple-darwin", "aarch64-apple-darwin"].map((t) => `berth-${t}.tar.gz`);
const tar = win ? path.join(process.env.SystemRoot, "System32", "tar.exe") : "tar";
execFileSync(tar, [win ? "-acf" : "-czf", path.join(files, "archive" + (win ? ".zip" : ".tar.gz")), "-C", newDir, `berth${exe}`, `berthd${exe}`]);
const archive = fs.readFileSync(path.join(files, "archive" + (win ? ".zip" : ".tar.gz")));
let sum = createHash("sha256").update(archive).digest("hex");
let onArchive = () => {};
const server = http.createServer((req, res) => {
  const name = req.url.slice(1);
  if (name === "latest.json") return res.end(JSON.stringify({ tag_name: "v9.0.0", body: "the notes", html_url: "https://example.com/" }));
  if (name === "SHA256SUMS") return res.end(names.map((n) => `${sum}  ${n}\n`).join(""));
  if (!names.includes(name)) return res.writeHead(404).end();
  onArchive();
  res.end(archive);
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));

const port = 7391;
const url = `http://127.0.0.1:${port}`;
const env = {
  ...process.env,
  BERTH_URL: url,
  BERTH_CONFIG: path.join(root, "cli.json"),
  BERTH_PASSWORD: "update-test-password",
  BERTH_UPDATE_URL: `http://127.0.0.1:${server.address().port}`,
};
// On Windows cmd writes the log and wants the file for itself.
const log = win ? null : fs.openSync(path.join(root, "log"), "a");
const args = ["--listen", `127.0.0.1:${port}`, "--edge", "off", "--data", data];
const start = () => {
  if (!win) return spawn(daemon, args, { env, stdio: ["ignore", log, log] });
  // The way the setup starts it: a hidden console that must outlive the first berthd.
  const cmd = path.join(bin, "start-berthd.cmd");
  fs.writeFileSync(cmd, `@"%~dp0berthd.exe" ${args.map((a) => `"${a}"`).join(" ")} >> "${path.join(root, "log")}" 2>&1\r\n`);
  // conhost does not start without a real stdin and stdout.
  const c = spawn(path.join(process.env.SystemRoot, "System32", "conhost.exe"), ["--headless", cmd], { env, windowsHide: true });
  c.stdout.resume();
  return c;
};
const version = async () => (await (await fetch(`${url}/api/health`)).json()).version;
const until = async (what, f, seconds = 30) => {
  for (let i = 0; i < seconds * 4; i++) {
    if (await Promise.resolve().then(f).catch(() => false)) return;
    await sleep(250);
  }
  fail(`${what} did not happen`);
};
const berth = async (...args) =>
  new Promise((r) => {
    const c = spawn(path.join(bin, `berth${exe}`), args, { env, stdio: ["ignore", "pipe", "pipe"] });
    let out = "";
    c.stdout.on("data", (d) => (out += d));
    c.stderr.on("data", (d) => (out += d));
    c.on("close", (code) => {
      console.log(`$ berth ${args.join(" ")}\n${out}`);
      r({ code, out });
    });
  });
const install = () => {
  for (const p of ["berth", "berthd"]) fs.copyFileSync(path.join(oldDir, p + exe), path.join(bin, p + exe));
};
const stop = async () => {
  if (win) {
    const line = execFileSync("netstat", ["-ano", "-p", "tcp"], { encoding: "utf8" })
      .split("\n")
      .find((l) => l.includes(`127.0.0.1:${port} `) && l.includes("0.0.0.0:0"));
    if (line) spawnSync("taskkill", ["/F", "/PID", line.trim().split(/\s+/).at(-1)]);
  } else spawnSync("pkill", ["-f", daemon]);
  await until("the stop", () => version().then(() => false, () => true));
};
const leftovers = () => fs.readdirSync(bin).filter((f) => f.startsWith(".") && f.includes("berthd"));

let ok = false;
try {
  install();
  start();
  await until("the start", version);
  const old = await version();
  await berth("init", "--local", "--email", "owner@update.test");

  console.log("== a wrong checksum changes nothing");
  const right = sum;
  sum = "0".repeat(64);
  let r = await berth("update");
  if (r.code === 0 || !r.out.includes("checksum")) fail("a wrong checksum went through");
  if ((await version()) !== old) fail("the version changed");
  sum = right;

  console.log("== an update");
  r = await berth("update", "--check");
  if (!r.out.includes("9.0.0") || !r.out.includes("the notes")) fail("the release is not shown");
  r = await berth("update");
  if (r.code !== 0 || (await version()) !== "9.0.0") fail("no update");
  if (!(await berth("--version")).out.includes("9.0.0")) fail("the command line stayed old");
  if (!(await berth("whoami")).out.includes("owner@update.test")) fail("the account is gone");
  if (leftovers().length) fail(`left behind: ${leftovers()}`);
  await sleep(2000);
  if ((await version()) !== "9.0.0") fail("berthd did not stay up");
  await stop();

  console.log("== an update that does not start");
  install();
  start();
  await until("the start", version);
  // Without its key berthd cannot start. The old one cannot either, but it must be back in place.
  const key = path.join(data, "secrets.key");
  const saved = fs.readFileSync(key);
  onArchive = () => fs.writeFileSync(key, "broken");
  await berth("update", "--check");
  const wanted = fetch(`${url}/api/update`, {
    method: "POST",
    headers: { "content-type": "application/json", authorization: `Bearer ${JSON.parse(fs.readFileSync(env.BERTH_CONFIG)).servers?.[url]?.token ?? ""}` },
    body: JSON.stringify({ version: "9.0.0" }),
  });
  if ((await wanted).status !== 202) fail(`the update did not start: ${(await wanted).status}`);
  await until("the end of both versions", () => version().then(() => false, () => fs.readFileSync(path.join(data, "update", "state.json"), "utf8").includes('"failed"')));
  if (!fs.readFileSync(daemon).equals(fs.readFileSync(path.join(oldDir, `berthd${exe}`)))) fail("the old berthd is not back");
  fs.writeFileSync(key, saved);
  start();
  await until("the start of the old version", version);
  if ((await version()) !== old) fail("this is not the old version");
  if (!(await berth("whoami")).out.includes("owner@update.test")) fail("the account is gone");
  if (leftovers().length) fail(`left behind: ${leftovers()}`);
  console.log("== ok");
  ok = true;
} finally {
  await stop().catch(() => {});
  server.close();
  if (!ok) console.log(fs.readFileSync(path.join(root, "log"), "utf8"));
  if (log !== null) fs.closeSync(log);
  fs.rmSync(root, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
}
