// Stands in for GitHub: serves one local git repository as e2e/shop, only with the token.
// usage: node scripts/fake-github.mjs <port> <repository> <token>
import { execFileSync } from "node:child_process";
import http from "node:http";

const [port, repo, token] = process.argv.slice(2);
const git = (...args) => execFileSync("git", ["-C", repo, ...args], { maxBuffer: 1 << 28 });
const allowed = [`Bearer ${token}`, `Basic ${Buffer.from(`x-access-token:${token}`).toString("base64")}`];
const line = (s) => (s.length + 4).toString(16).padStart(4, "0") + s;

http
  .createServer((req, res) => {
    if (!allowed.includes(req.headers.authorization)) return res.writeHead(401).end();
    if (req.url === "/api/user") return res.end(JSON.stringify({ login: "e2e" }));
    if (req.url === "/e2e/shop.git/info/refs?service=git-upload-pack") {
      const sha = git("rev-parse", "main").toString().trim();
      const head = `${sha} HEAD\0symref=HEAD:refs/heads/main\n`;
      return res.end(`${line("# service=git-upload-pack\n")}0000${line(head)}${line(`${sha} refs/heads/main\n`)}0000`);
    }
    const sha = req.url.match(/^\/api\/repos\/e2e\/shop\/tarball\/([0-9a-f]{40})$/)?.[1];
    if (!sha) return res.writeHead(404).end();
    res.end(git("archive", "--format=tar.gz", `--prefix=e2e-shop-${sha.slice(0, 7)}/`, sha));
  })
  .listen(Number(port), "127.0.0.1");
