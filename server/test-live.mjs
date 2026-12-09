// Live check of the deployed matchmaker. Needs Node 22+ (built-in WebSocket).
//   node server/test-live.mjs [https://netplay.sambonius.net]
// Two fake players: one creates a room, the other joins with the code,
// they swap a signal note and a relayed binary packet. Then we check the
// "wrong game" and "no such room" error messages.

const BASE = process.argv[2] || "https://netplay.sambonius.net";
const WS = BASE.replace(/^http/, "ws");
const GAME = "a".repeat(40);
// NETPLAY_TEST_KEY lets test runs skip the one-game-per-15-minutes limit.
const PASS = process.env.NETPLAY_TEST_KEY;
const hello = (name, game = GAME) => ({ t: "hello", protocol: 1, emu: "testemu", version: "1.0", game, input_size: 2, name, ...(PASS ? { pass: PASS } : {}) });

let failures = 0;
const ok = (cond, what) => { console.log(`${cond ? "PASS" : "FAIL"}  ${what}`); if (!cond) failures++; };

// A tiny WebSocket wrapper with "wait for the next message matching X".
function open(url) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url);
    ws.binaryType = "arraybuffer";
    const queue = [];
    const waiters = [];
    ws.onmessage = (e) => {
      const m = typeof e.data === "string" ? JSON.parse(e.data) : new Uint8Array(e.data);
      const i = waiters.findIndex((w) => w.test(m));
      if (i >= 0) waiters.splice(i, 1)[0].resolve(m); else queue.push(m);
    };
    ws.next = (test, ms = 5000) => {
      const i = queue.findIndex(test);
      if (i >= 0) return Promise.resolve(queue.splice(i, 1)[0]);
      return new Promise((res, rej) => {
        const w = { test, resolve: (m) => { clearTimeout(timer); res(m); } };
        const timer = setTimeout(() => { waiters.splice(waiters.indexOf(w), 1); rej(new Error("timed out waiting")); }, ms);
        waiters.push(w);
      });
    };
    ws.json = (o) => ws.send(JSON.stringify(o));
    ws.onopen = () => resolve(ws);
    ws.onerror = (e) => reject(new Error("websocket error " + url));
  });
}
const isT = (t) => (m) => m && m.t === t;
const isBin = (m) => m instanceof Uint8Array;

const health = await (await fetch(`${BASE}/health`)).json();
ok(health.ok === true, `health answers ${JSON.stringify(health)}`);

const code1 = (await (await fetch(`${BASE}/rooms`, { method: "POST" })).json()).code;
ok(/^[A-Z]+-\d{4}$/.test(code1), `POST /rooms gives a code (${code1})`);

const host = await open(`${WS}/create`);
const room = await host.next(isT("room"));
const code = room.code;
ok(/^[A-Z]+-\d{4}$/.test(code), `/create gives a room code (${code})`);
host.json(hello("Host"));
const hw = await host.next(isT("welcome"));
ok(hw.slot === 0, "host gets slot 0");

const guest = await open(`${WS}/join/${code.toLowerCase()}`); // lowercase on purpose
guest.json(hello("Guest"));
const gw = await guest.next(isT("welcome"));
ok(gw.slot === 1 && gw.players.length === 2, "guest gets slot 1 and sees 2 players");
const joined = await host.next(isT("joined"));
ok(joined.slot === 1 && joined.name === "Guest", "host hears that the guest joined");

guest.json({ t: "signal", to: 0, data: { kind: "cands", list: ["1.2.3.4:5"] } });
const sig = await host.next(isT("signal"));
ok(sig.from === 1 && sig.data.list[0] === "1.2.3.4:5", "signal note goes guest -> host");

guest.send(new Uint8Array([0, 0x4e, 0x50, 42])); // to slot 0
const bin = await host.next(isBin);
ok(bin[0] === 1 && bin[3] === 42, "relayed binary packet arrives, tagged from slot 1");
host.send(new Uint8Array([255, 7, 7, 7])); // to everyone
const bin2 = await guest.next(isBin);
ok(bin2[0] === 0 && bin2[1] === 7, "broadcast binary packet arrives, tagged from slot 0");

const bad = await open(`${WS}/join/${code}`);
bad.json(hello("Wrong", "b".repeat(40)));
const err = await bad.next(isT("error"));
ok(err.code === "wrong_game", `wrong game is refused: "${err.msg}"`);

const none = await open(`${WS}/join/NOPE-0000`);
const err2 = await none.next(isT("error"));
ok(err2.code === "no_room", `unknown code is refused: "${err2.msg}"`);

host.json({ t: "start", config: { input_delay: 2 } });
const st = await guest.next(isT("start"));
ok(st.players.length === 2 && st.config.input_delay === 2, "start reaches the guest with the host's settings");

for (const w of [host, guest, bad, none]) { try { w.close(); } catch (_) {} }

// The 15-minute limit. Off by default because it really uses up THIS
// computer's one game for the next 15 minutes: NETPLAY_TEST_LIMIT=1 to run it.
if (process.env.NETPLAY_TEST_LIMIT === "1") {
  const plain = (name) => ({ t: "hello", protocol: 1, emu: "testemu", version: "1.0", game: GAME, input_size: 2, name });
  const h1 = await open(`${WS}/create`);
  const c1 = (await h1.next(isT("room"))).code;
  h1.json(plain("Host"));
  const w1 = await h1.next((m) => isT("welcome")(m) || isT("error")(m));
  if (w1.t === "error") {
    ok(w1.code === "too_soon", `already limited from an earlier run: "${w1.msg}"`);
  } else {
    const g1 = await open(`${WS}/join/${c1}`);
    g1.json(plain("Guest"));
    await h1.next(isT("joined"));
    h1.json({ t: "start", config: {} });
    ok((await g1.next(isT("start"))).t === "start", "first game without a pass starts");
    const h2 = await open(`${WS}/create`);
    await h2.next(isT("room"));
    h2.json(plain("Host"));
    const e2 = await h2.next((m) => isT("welcome")(m) || isT("error")(m));
    ok(e2.t === "error" && e2.code === "too_soon" && /1[45] minutes/.test(e2.msg), `a second game right away is refused: "${e2.msg}"`);
    for (const w of [h1, g1, h2]) { try { w.close(); } catch (_) {} }
  }
}
console.log(failures ? `${failures} FAILED` : "all live server checks passed");
process.exit(failures ? 1 : 0);
