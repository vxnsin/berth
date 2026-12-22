// mdns.mjs ask <name> <own address>: succeeds once someone says that <name> is that address.
// mdns.mjs own <name> <own address>: plays another machine that already has <name>, for 8 seconds.
import dgram from "node:dgram";

const [mode, name, own] = process.argv.slice(2);
const GROUP = "224.0.0.251";
const bytes = (ip) => Buffer.from(ip.split(".").map(Number));
const label = Buffer.concat(name.split(".").flatMap((l) => [Buffer.from([l.length]), Buffer.from(l)]));
// Packets may shorten the rest of a name to a pointer.
const first = label.subarray(0, 1 + label[0]);
const question = Buffer.concat([
  Buffer.from([0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]),
  label,
  Buffer.from([0, 0, 1, 0, 1]),
]);
// A claim only counts when its address is in the same subnet.
const neighbor = bytes(own);
neighbor[3] ^= 1;
const claim = Buffer.concat([
  Buffer.from([0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0]),
  label,
  Buffer.from([0, 0, 1, 0x80, 1, 0, 0, 0, 120, 0, 4]),
  neighbor,
]);

const socket = dgram.createSocket({ type: "udp4", reuseAddr: true });
const send = (packet) => socket.send(packet, 5353, GROUP);
socket.on("message", (m, from) => {
  const isAnswer = (m[2] & 0x80) !== 0;
  if (!m.includes(first)) return;
  if (mode === "own" && !isAnswer) send(claim);
  if (mode === "ask" && isAnswer && m.includes(bytes(own))) {
    console.log(`${name} is ${own}, says ${from.address}`);
    process.exit(0);
  }
});
socket.bind(5353, () => {
  socket.addMembership(GROUP, own);
  socket.setMulticastInterface(own);
  if (mode === "ask") {
    send(question);
    setInterval(() => send(question), 1000);
  }
});
setTimeout(() => {
  if (mode === "ask") console.error(`nobody answers for ${name}`);
  process.exit(mode === "ask" ? 1 : 0);
}, 8000);
