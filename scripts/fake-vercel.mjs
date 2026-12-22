// A stand-in for Vercel's DNS API, and a name server that serves its records.
// usage: node scripts/fake-vercel.mjs <http port> <dns port> <zone>...
import dgram from "node:dgram";
import http from "node:http";
import net from "node:net";

const [httpPort, dnsPort, ...zones] = process.argv.slice(2);
const records = zones.flatMap((zone) => [
  { id: `rec_default_${zone}`, zone, name: "", type: "ALIAS", value: "cname.vercel-dns.com", creator: "system" },
  { id: `rec_old_${zone}`, zone, name: "taken", type: "A", value: "192.0.2.1", creator: "someone" },
]);
let n = 0;

const list = (field, items) => ({ [field]: items, pagination: { count: items.length, next: null, prev: null } });

http
  .createServer(async (req, res) => {
    const { pathname: path } = new URL(req.url, "http://x");
    const answer = (value, status = 200) => {
      console.log(req.method, path, status);
      res.writeHead(status, { "content-type": "application/json" }).end(JSON.stringify(value));
    };
    if (path === "/records") return answer(records.map((r) => `${r.name || "@"}.${r.zone} ${r.type} ${r.value}`));
    if (req.headers.authorization !== "Bearer fake-token") return answer({ error: { code: "forbidden", message: "Not authorized" } }, 403);
    let text = "";
    for await (const chunk of req) text += chunk;
    const body = text ? JSON.parse(text) : {};
    const part = path.split("/");
    if (path === "/v5/domains")
      return answer(list("domains", [...zones.map((name) => ({ name, serviceType: "zeit.world" })), { name: "elsewhere.test", serviceType: "external" }]));
    if (path.endsWith("/project-domains")) return answer(list("projectDomains", [{ name: `shop.${part[3]}` }]));
    if (req.method === "GET" && path.endsWith("/records")) return answer(list("records", records.filter((r) => r.zone === part[3])));
    if (req.method === "POST") {
      const r = { id: `rec_${++n}`, zone: part[3], creator: "berth", ...body };
      records.push(r);
      return answer({ uid: r.id });
    }
    const at = records.findIndex((r) => r.id === part.at(-1));
    if (at < 0) return answer({ error: { code: "not_found", message: "no such record" } }, 404);
    if (req.method === "PATCH") Object.assign(records[at], body);
    if (req.method === "DELETE") records.splice(at, 1);
    answer({});
  })
  .listen(Number(httpPort), "127.0.0.1", () => console.log("fake vercel ready"));

// Every name is this machine, so Pebble can check HTTP-01 as well.
function reply(q) {
  const labels = [];
  let i = 12;
  while (q[i]) {
    labels.push(q.toString("latin1", i + 1, i + 1 + q[i]));
    i += q[i] + 1;
  }
  const question = q.subarray(12, i + 5);
  const type = q.readUInt16BE(i + 1);
  const name = labels.join(".").toLowerCase();
  let data = [];
  if (type === 1) data = [Buffer.from([127, 0, 0, 1])];
  if (type === 16)
    data = records.filter((r) => r.type === "TXT" && `${r.name}.${r.zone}` === name).map((r) => Buffer.from([r.value.length, ...Buffer.from(r.value)]));
  const head = Buffer.alloc(12);
  q.copy(head, 0, 0, 2);
  head.writeUInt16BE(0x8580, 2);
  head.writeUInt16BE(1, 4);
  head.writeUInt16BE(data.length, 6);
  const answers = data.map((d) => {
    const a = Buffer.alloc(12);
    a.writeUInt16BE(0xc00c, 0);
    a.writeUInt16BE(type, 2);
    a.writeUInt16BE(1, 4);
    a.writeUInt16BE(d.length, 10);
    return Buffer.concat([a, d]);
  });
  return Buffer.concat([head, question, ...answers]);
}

const udp = dgram.createSocket("udp4");
udp.on("message", (q, from) => udp.send(reply(q), from.port, from.address));
udp.bind(Number(dnsPort), "127.0.0.1");

// Pebble asks over TCP, where every message starts with its length.
net
  .createServer((c) => {
    let buf = Buffer.alloc(0);
    c.on("error", () => {});
    c.on("data", (chunk) => {
      buf = Buffer.concat([buf, chunk]);
      while (buf.length >= 2 && buf.length >= 2 + buf.readUInt16BE(0)) {
        const end = 2 + buf.readUInt16BE(0);
        const a = reply(buf.subarray(2, end));
        const size = Buffer.alloc(2);
        size.writeUInt16BE(a.length);
        c.write(Buffer.concat([size, a]));
        buf = buf.subarray(end);
      }
    });
  })
  .listen(Number(dnsPort), "127.0.0.1");
