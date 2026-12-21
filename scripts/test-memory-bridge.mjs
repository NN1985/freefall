// Run against the embedded Chromium bridge without starting a browser, opening a
// socket, or creating a microphone. Only the WebSocket handler runs.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";
import { gzipSync, gunzipSync } from "node:zlib";

const html = readFileSync(new URL("../src/ui.html", import.meta.url), "utf8");
const extract = (start, end) => {
  const begin = html.indexOf(start);
  const finish = html.indexOf(end, begin + start.length);
  assert(begin >= 0 && finish > begin);
  return html.slice(begin, finish);
};
const wire = [];
const upstream = [];
const ws = { readyState: 1, send: msg => upstream.push(JSON.parse(msg)) };
const s = { ws, dc: { readyState: "open", send: frame => wire.push(frame) } };
const logs = [];
const sandbox = vm.createContext({
  ws, s, current: s, Uint8Array, atob, WebSocket: { OPEN: 1 },
  uiLog: message => logs.push(message),
  clearTimeout() {}, status() {}, updateControls() {},
});
vm.runInContext(extract("ws.onmessage = async ev =>", "const mic = await audioInput(s)"), sandbox);
const send = message => ws.onmessage({ data: JSON.stringify(message) });
const event = { type: "memory.updated", revision: 2, outcome: "committed" };
await send({ kind: "dc_send", event });
assert.deepEqual(JSON.parse(wire.shift()), event);

const page = [{ id: "sample", ciphertext: "placeholder" }];
const header = Buffer.alloc(24);
header.writeBigUInt64BE(2n, 0);
header.writeUInt32BE(1, 20);
const packet = Buffer.concat([header, gzipSync(JSON.stringify(page))]);
await send({ kind: "dc_binary", data: packet.toString("base64") });
const frame = wire.shift();
assert(frame instanceof Uint8Array);
assert.deepEqual(Buffer.from(frame), packet);
assert.deepEqual(JSON.parse(gunzipSync(frame.subarray(24))), page);
for (const length of [0, 23, 32793]) {
  await send({ kind: "dc_binary", data: Buffer.alloc(length).toString("base64") });
}
s.dc.readyState = "closed";
await send({ kind: "dc_binary", data: packet.toString("base64") });
assert.equal(wire.length, 0);

const source = extract("function receive(s, data)", "\n}");
vm.runInContext(source + "\n}", sandbox);
const raw = JSON.stringify({type: "memory.update", update: { update_id: "sample" }});
sandbox.receive(s, raw);
assert.deepEqual(upstream, [{kind: "dc_recv", raw}]);
assert.deepEqual(logs, []);
const created = JSON.stringify({
  type: "session.created", session: { state_snapshot: { tasks: [{ title: "private" }] } },
});
sandbox.receive(s, created);
assert.equal(s.ready, true);
assert.deepEqual(logs, ["[SKYDIVE] session.created"]);
console.log("PASS Chromium bridge: history bytes, JSON ack, size bounds, closed channel, private ingress.");
