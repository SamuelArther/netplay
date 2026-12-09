// NETPLAY matchmaker — runs on Cloudflare at https://netplay.sambonius.net
//
// What this does (and what it does NOT do):
//   * It hands out room codes like OREO-4827.
//   * It lets the players in a room send small notes to each other
//     ("here are my addresses, try to reach me").
//   * If two players can't reach each other directly, it passes their
//     button presses back and forth (the "relay").
//   * It never sees video or sound. Only tiny button packets.
//
// Every room lives in its own Durable Object (a tiny server Cloudflare
// spins up just for that room code). Players talk to it over a WebSocket.
//
// Paths:
//   GET  /health            -> {"ok":true,...}            (is it alive?)
//   POST /rooms             -> {"code":"OREO-4827"}       (reserve a code)
//   GET  /create  (WebSocket) reserve a code AND join it as the host
//   GET  /join/OREO-4827 (WebSocket) join an existing room
//
// Messages on the WebSocket:
//   Text messages are JSON "control" messages (see PROTOCOL.md).
//   Binary messages are relayed game packets:
//     first byte = which player slot it is FOR (255 = everyone else).
//     The server swaps that byte for the slot it came FROM and passes it on.

const PROTOCOL = 1;
const MAX_PLAYERS = 4;
const UNUSED_ROOM_MS = 10 * 60 * 1000; // a reserved code nobody uses expires after 10 minutes
const EMPTY_ROOM_MS = 2 * 60 * 1000; // a room everyone left is wiped after 2 minutes

// Fun words for room codes. Short, easy to say out loud, no look-alikes.
const WORDS = [
  "OREO", "MARIO", "PIXEL", "TURBO", "COMBO", "BLAST", "ROCKET", "CHEESE",
  "COMET", "NINJA", "ROBOT", "LASER", "MANGO", "TACO", "WAFFLE", "PANDA",
  "TIGER", "SHARK", "STORM", "THUNDER", "TORNADO", "GHOST", "DRAGON", "KNIGHT",
  "WIZARD", "CASTLE", "GALAXY", "PLANET", "METEOR", "JETPACK", "BANANA", "PICKLE",
];

const CODE_RE = /^[A-Z]{3,10}-\d{4}$/;

function json(obj, status = 200) {
  return new Response(JSON.stringify(obj), {
    status,
    headers: { "content-type": "application/json", "access-control-allow-origin": "*" },
  });
}

function makeCode() {
  const r = new Uint32Array(2);
  crypto.getRandomValues(r);
  const word = WORDS[r[0] % WORDS.length];
  const num = String(1000 + (r[1] % 9000)); // always 4 digits
  return `${word}-${num}`;
}

function roomStub(env, code) {
  return env.ROOMS.get(env.ROOMS.idFromName(code));
}

// Reserve a brand-new code. Tries again if it happens to be taken.
async function claimCode(env) {
  for (let tries = 0; tries < 8; tries++) {
    const code = makeCode();
    const res = await roomStub(env, code).fetch(`https://room/claim?code=${code}`, { method: "POST" });
    if (res.status === 200) return code;
  }
  throw new Error("could not find a free room code");
}

export default {
  async fetch(req, env) {
    const url = new URL(req.url);
    const path = url.pathname;

    if (path === "/" || path === "/health") {
      return json({ ok: true, service: "netplay", protocol: PROTOCOL, max_players: MAX_PLAYERS });
    }

    if (path === "/rooms" && req.method === "POST") {
      return json({ code: await claimCode(env) });
    }

    if (path === "/create") {
      if (req.headers.get("upgrade") !== "websocket") return json({ error: "use a WebSocket" }, 426);
      const code = await claimCode(env);
      return roomStub(env, code).fetch(new Request(`https://room/connect?code=${code}`, req));
    }

    const m = path.match(/^\/join\/([A-Za-z]+-\d{4})$/);
    if (m) {
      if (req.headers.get("upgrade") !== "websocket") return json({ error: "use a WebSocket" }, 426);
      const code = m[1].toUpperCase();
      return roomStub(env, code).fetch(new Request(`https://room/connect?code=${code}`, req));
    }

    return json({ error: "not found" }, 404);
  },
};

// ---------------------------------------------------------------------------
// One Room = one Durable Object. It remembers:
//   claimed  - when the code was handed out
//   game     - {emu, version, game, input_size} set by the host's hello
//   started  - true once the host pressed start (no more joining)
// Each WebSocket carries a little "attachment" saying which slot it is.
// We use the hibernation API so Cloudflare can nap the room between messages.
// ---------------------------------------------------------------------------
export class Room {
  constructor(ctx, env) {
    this.ctx = ctx;
    this.env = env;
  }

  async fetch(req) {
    const url = new URL(req.url);

    if (url.pathname === "/claim") {
      if (await this.ctx.storage.get("claimed")) return new Response("taken", { status: 409 });
      await this.ctx.storage.put("claimed", Date.now());
      await this.ctx.storage.put("code", url.searchParams.get("code"));
      await this.ctx.storage.setAlarm(Date.now() + UNUSED_ROOM_MS);
      return new Response("ok");
    }

    if (url.pathname === "/connect") {
      const pair = new WebSocketPair();
      const [client, server] = Object.values(pair);
      this.ctx.acceptWebSocket(server);
      server.serializeAttachment({ slot: null, name: null });

      if (!(await this.ctx.storage.get("claimed"))) {
        // Accept then immediately explain, so the player sees a real message
        // instead of a confusing "connection failed".
        this.sendTo(server, { t: "error", code: "no_room", msg: "No room with that code. Check the spelling, or ask your friend for a new code." });
        server.close(4004, "no room");
      } else {
        // Tell the client which code this is (useful after /create).
        this.sendTo(server, { t: "room", code: await this.ctx.storage.get("code"), protocol: PROTOCOL });
      }
      return new Response(null, { status: 101, webSocket: client });
    }

    return new Response("not found", { status: 404 });
  }

  // ---- helpers -------------------------------------------------------------

  sendTo(ws, obj) {
    try { ws.send(JSON.stringify(obj)); } catch (_) { /* socket already gone */ }
  }

  // All sockets that said hello (so they have a slot), as [ws, info] pairs.
  players() {
    const out = [];
    for (const ws of this.ctx.getWebSockets()) {
      const info = ws.deserializeAttachment();
      if (info && info.slot !== null) out.push([ws, info]);
    }
    return out;
  }

  broadcast(obj, exceptWs = null) {
    const text = JSON.stringify(obj);
    for (const [ws] of this.players()) {
      if (ws !== exceptWs) { try { ws.send(text); } catch (_) {} }
    }
  }

  playerList() {
    return this.players().map(([, i]) => ({ slot: i.slot, name: i.name })).sort((a, b) => a.slot - b.slot);
  }

  fail(ws, code, msg) {
    this.sendTo(ws, { t: "error", code, msg });
    try { ws.close(4000, code); } catch (_) {}
  }

  // ---- messages ------------------------------------------------------------

  async webSocketMessage(ws, message) {
    const me = ws.deserializeAttachment() || { slot: null };

    // Binary = a game packet to relay. byte 0 = destination slot.
    if (typeof message !== "string") {
      if (me.slot === null) return;
      const bytes = new Uint8Array(message);
      if (bytes.length < 2 || bytes.length > 1400) return; // inputs are tiny; ignore junk
      const to = bytes[0];
      bytes[0] = me.slot; // now it says who it is FROM
      for (const [other, info] of this.players()) {
        if (other !== ws && (to === 255 || info.slot === to)) {
          try { other.send(bytes); } catch (_) {}
        }
      }
      return;
    }

    let msg;
    try { msg = JSON.parse(message); } catch (_) { return; }

    switch (msg.t) {
      case "ping":
        this.sendTo(ws, { t: "pong", at: msg.at ?? null });
        return;

      case "hello":
        return this.onHello(ws, me, msg);

      case "signal": {
        // A private note for one player (or everyone): forward it untouched.
        if (me.slot === null) return;
        const out = { t: "signal", from: me.slot, data: msg.data ?? null };
        for (const [other, info] of this.players()) {
          if (other !== ws && (msg.to === "all" || info.slot === msg.to)) this.sendTo(other, out);
        }
        return;
      }

      case "start": {
        if (me.slot !== 0) return this.sendTo(ws, { t: "error", code: "not_host", msg: "Only the host can start the game." });
        if (await this.ctx.storage.get("started")) return;
        await this.ctx.storage.put("started", true);
        // The host picks the settings everyone will use (input delay etc).
        this.broadcast({ t: "start", players: this.playerList(), config: msg.config ?? {} });
        return;
      }
    }
  }

  async onHello(ws, me, msg) {
    if (me.slot !== null) return; // already said hello

    const clean = (s, max) => String(s ?? "").slice(0, max);
    const want = {
      emu: clean(msg.emu, 32),
      version: clean(msg.version, 32),
      game: clean(msg.game, 64).toLowerCase(),
      input_size: Number(msg.input_size) | 0,
    };
    if (msg.protocol !== PROTOCOL) {
      return this.fail(ws, "protocol", `This netplay version is too old or too new (you: ${msg.protocol}, server: ${PROTOCOL}). Update the emulator.`);
    }
    if (!want.emu || !/^[0-9a-f]{40}$/.test(want.game) || want.input_size < 1 || want.input_size > 64) {
      return this.fail(ws, "bad_hello", "The emulator sent a broken hello message.");
    }

    if (await this.ctx.storage.get("started")) {
      return this.fail(ws, "started", "That game already started. Ask the host to make a new room.");
    }

    let game = await this.ctx.storage.get("game");
    if (!game) {
      // First one in is the host. Their game decides what everyone must have.
      game = want;
      await this.ctx.storage.put("game", game);
    } else {
      // Everyone else must match exactly, or the games would drift apart.
      if (want.emu !== game.emu) {
        return this.fail(ws, "wrong_emu", `That room is using ${game.emu}, but you are using ${want.emu}.`);
      }
      if (want.version !== game.version) {
        return this.fail(ws, "wrong_version", `That room is using ${game.emu} version ${game.version}, but you have version ${want.version}. Both players need the exact same version.`);
      }
      if (want.game !== game.game) {
        return this.fail(ws, "wrong_game", `You have a different game file than the host (host ${game.game.slice(0, 8)}..., you ${want.game.slice(0, 8)}...). It has to be the exact same ROM/disc (same region and revision).`);
      }
      if (want.input_size !== game.input_size) {
        return this.fail(ws, "wrong_input", "Your emulator sends a different input size than the host's.");
      }
    }

    // Pick the lowest free slot: 0 = host, then 1, 2, 3.
    const taken = new Set(this.players().map(([, i]) => i.slot));
    let slot = 0;
    while (taken.has(slot)) slot++;
    if (slot >= MAX_PLAYERS) return this.fail(ws, "full", "That room is full (4 players max).");

    const name = clean(msg.name, 20) || `Player ${slot + 1}`;
    ws.serializeAttachment({ slot, name });

    // Someone is here, so the "unused code" timer no longer applies.
    await this.ctx.storage.deleteAlarm();

    this.sendTo(ws, { t: "welcome", slot, name, players: this.playerList(), game, code: await this.ctx.storage.get("code") });
    this.broadcast({ t: "joined", slot, name }, ws);
  }

  async webSocketClose(ws, code, reason) {
    await this.leave(ws);
    try { ws.close(1000, "bye"); } catch (_) {}
  }

  async webSocketError(ws) {
    await this.leave(ws);
  }

  async leave(ws) {
    const me = ws.deserializeAttachment();
    ws.serializeAttachment({ slot: null, name: null });
    if (me && me.slot !== null) {
      this.broadcast({ t: "left", slot: me.slot, name: me.name }, ws);
      const started = await this.ctx.storage.get("started");
      if (me.slot === 0 && !started) {
        // Host left before starting: the room can't go anywhere, close it.
        for (const [other] of this.players()) {
          if (other !== ws) this.fail(other, "host_left", "The host left the room.");
        }
      }
    }
    const stillHere = this.ctx.getWebSockets().filter((w) => w !== ws && w.readyState === 1);
    if (stillHere.length === 0) await this.ctx.storage.setAlarm(Date.now() + EMPTY_ROOM_MS);
  }

  async alarm() {
    // Nobody here? Forget the room completely so the code can be reused.
    const open = this.ctx.getWebSockets().filter((w) => w.readyState === 1);
    if (open.length === 0) await this.ctx.storage.deleteAll();
  }
}
