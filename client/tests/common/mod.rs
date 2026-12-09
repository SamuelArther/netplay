//! Shared test helpers: a stand-in matchmaker that speaks the same protocol
//! as server/index.js (plain ws:// on 127.0.0.1, no internet needed), and a
//! real-time game loop for one player.

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use netplay::testing::{CounterGame, scripted_input};
use netplay::{Session, Stats, Transport};
use serde_json::{Value, json};
use tungstenite::handshake::server::{Request, Response};
use tungstenite::{Message, WebSocket};

// ---------------------------------------------------------------------------
// Mock matchmaker
// ---------------------------------------------------------------------------

struct Member {
    conn: u64,
    slot: u8,
    name: String,
}

#[derive(Default)]
struct Room {
    game: Option<Value>,
    started: bool,
    members: Vec<Member>,
}

#[derive(Default)]
struct State {
    next_conn: u64,
    next_code: u32,
    rooms: HashMap<String, Room>,
    conns: HashMap<u64, Sender<Message>>,
    relayed: u64,
}

pub struct MockServer {
    pub url: String,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
}

impl MockServer {
    pub fn start() -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State { next_code: 1000, ..Default::default() }));
        let stop = Arc::new(AtomicBool::new(false));
        let (st, sp) = (state.clone(), stop.clone());
        thread::spawn(move || {
            while !sp.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (st, sp) = (st.clone(), sp.clone());
                        thread::spawn(move || serve(stream, st, sp));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        MockServer { url, state, stop }
    }

    /// How many binary (relay) messages went through.
    pub fn relayed(&self) -> u64 {
        self.state.lock().unwrap().relayed
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn send(st: &State, conn: u64, v: Value) {
    if let Some(tx) = st.conns.get(&conn) {
        let _ = tx.send(Message::text(v.to_string()));
    }
}

fn fail(st: &State, conn: u64, code: &str) {
    send(st, conn, json!({"t":"error","code":code,"msg":format!("mock says {code}")}));
    if let Some(tx) = st.conns.get(&conn) {
        let _ = tx.send(Message::Close(None));
    }
}

fn serve(stream: TcpStream, state: Arc<Mutex<State>>, stop: Arc<AtomicBool>) {
    stream.set_nonblocking(false).unwrap(); // Windows: accepted sockets inherit non-blocking
    let mut path = String::new();
    let mut ws: WebSocket<TcpStream> = match tungstenite::accept_hdr(stream, |req: &Request, resp: Response| {
        path = req.uri().path().to_string();
        Ok(resp)
    }) {
        Ok(ws) => ws,
        Err(_) => return,
    };
    ws.get_mut().set_nonblocking(true).unwrap();

    let (tx, rx) = mpsc::channel::<Message>();
    let (conn, mut room_code) = {
        let mut st = state.lock().unwrap();
        st.next_conn += 1;
        let conn = st.next_conn;
        st.conns.insert(conn, tx);
        let code = if path == "/create" {
            st.next_code += 1;
            let code = format!("MOCK-{}", st.next_code);
            st.rooms.insert(code.clone(), Room::default());
            Some(code)
        } else {
            path.strip_prefix("/join/").map(|c| c.to_uppercase()).filter(|c| st.rooms.contains_key(c))
        };
        match &code {
            Some(c) => send(&st, conn, json!({"t":"room","code":c,"protocol":1})),
            None => fail(&st, conn, "no_room"),
        }
        (conn, code)
    };

    let mut closing = false;
    'outer: while !stop.load(Ordering::Relaxed) {
        while let Ok(m) = rx.try_recv() {
            if matches!(m, Message::Close(_)) {
                let _ = ws.close(None);
                closing = true;
            } else {
                let _ = ws.write(m);
            }
        }
        let _ = ws.flush();
        let mut busy = false;
        loop {
            match ws.read() {
                Ok(Message::Text(t)) if !closing => {
                    busy = true;
                    if let (Ok(msg), Some(code)) = (serde_json::from_str::<Value>(t.as_str()), &room_code) {
                        on_text(&mut state.lock().unwrap(), conn, code, msg);
                    }
                }
                Ok(Message::Binary(b)) if !closing => {
                    busy = true;
                    if let Some(code) = &room_code {
                        on_binary(&mut state.lock().unwrap(), conn, code, &b);
                    }
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break 'outer,
            }
        }
        if !busy {
            thread::sleep(Duration::from_millis(1));
        }
    }

    // goodbye: tell the room
    let mut st = state.lock().unwrap();
    st.conns.remove(&conn);
    if let Some(code) = room_code.take() {
        if let Some(room) = st.rooms.get_mut(&code) {
            if let Some(i) = room.members.iter().position(|m| m.conn == conn) {
                let m = room.members.remove(i);
                let others: Vec<u64> = room.members.iter().map(|m| m.conn).collect();
                for o in others {
                    send(&st, o, json!({"t":"left","slot":m.slot,"name":m.name}));
                }
            }
        }
    }
}

fn on_text(st: &mut State, conn: u64, code: &str, msg: Value) {
    let me = st.rooms[code].members.iter().find(|m| m.conn == conn).map(|m| m.slot);
    match msg["t"].as_str().unwrap_or("") {
        "ping" => send(st, conn, json!({"t":"pong"})),
        "hello" if me.is_none() => {
            let want = json!({
                "emu": msg["emu"], "version": msg["version"],
                "game": msg["game"], "input_size": msg["input_size"],
            });
            let room = st.rooms.get_mut(code).unwrap();
            if room.started {
                return fail(st, conn, "started");
            }
            match &room.game {
                None => room.game = Some(want.clone()),
                Some(g) if g["game"] != want["game"] => return fail(st, conn, "wrong_game"),
                Some(g) if *g != want => return fail(st, conn, "wrong_version"),
                _ => {}
            }
            let mut slot = 0u8;
            while room.members.iter().any(|m| m.slot == slot) {
                slot += 1;
            }
            if slot >= 4 {
                return fail(st, conn, "full");
            }
            let name = msg["name"].as_str().unwrap_or("Player").to_string();
            room.members.push(Member { conn, slot, name: name.clone() });
            room.members.sort_by_key(|m| m.slot);
            let players: Vec<Value> = room.members.iter().map(|m| json!({"slot":m.slot,"name":m.name})).collect();
            let game = room.game.clone().unwrap();
            let others: Vec<u64> = room.members.iter().filter(|m| m.conn != conn).map(|m| m.conn).collect();
            send(st, conn, json!({"t":"welcome","slot":slot,"name":name,"players":players,"game":game,"code":code}));
            for o in others {
                send(st, o, json!({"t":"joined","slot":slot,"name":name}));
            }
        }
        "signal" => {
            let Some(from) = me else { return };
            let out = json!({"t":"signal","from":from,"data":msg["data"]});
            let targets: Vec<u64> = st.rooms[code]
                .members
                .iter()
                .filter(|m| m.conn != conn && (msg["to"] == "all" || msg["to"] == json!(m.slot)))
                .map(|m| m.conn)
                .collect();
            for t in targets {
                send(st, t, out.clone());
            }
        }
        "start" if me == Some(0) => {
            let room = st.rooms.get_mut(code).unwrap();
            if room.started {
                return;
            }
            room.started = true;
            let players: Vec<Value> = room.members.iter().map(|m| json!({"slot":m.slot,"name":m.name})).collect();
            let conns: Vec<u64> = room.members.iter().map(|m| m.conn).collect();
            let out = json!({"t":"start","players":players,"config":msg["config"]});
            for c in conns {
                send(st, c, out.clone());
            }
        }
        _ => {}
    }
}

fn on_binary(st: &mut State, conn: u64, code: &str, bytes: &[u8]) {
    let room = &st.rooms[code];
    let Some(me) = room.members.iter().find(|m| m.conn == conn).map(|m| m.slot) else { return };
    if bytes.len() < 2 || bytes.len() > 1400 {
        return;
    }
    let to = bytes[0];
    let mut out = bytes.to_vec();
    out[0] = me;
    let targets: Vec<u64> = room.members.iter().filter(|m| m.conn != conn && (to == 255 || m.slot == to)).map(|m| m.conn).collect();
    for t in targets {
        if let Some(tx) = st.conns.get(&t) {
            let _ = tx.send(Message::binary(out.clone()));
        }
    }
    st.relayed += 1;
}

// ---------------------------------------------------------------------------
// A real-time player
// ---------------------------------------------------------------------------

/// Play `CounterGame` in real time (one tick every `tick`) until EVERY
/// player has a final fingerprint at or past `target` (`done` counts
/// finished players, shared by all of them). Keeps ticking after finishing
/// so slower players still get our inputs. Returns (final hashes, stats).
pub fn play<T: Transport>(
    mut session: Session<T>,
    input_size: usize,
    target: u32,
    tick: Duration,
    done: Arc<AtomicUsize>,
    total: usize,
) -> (std::collections::BTreeMap<u32, u64>, Stats) {
    let slot = session.local_slot();
    let mut emu = CounterGame::default();
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut finished = false;
    let mut next = Instant::now();
    while done.load(Ordering::SeqCst) < total {
        assert!(Instant::now() < deadline, "player {slot} timed out at frame {}", session.current_frame());
        let input = scripted_input(slot, session.current_frame(), input_size);
        if let Err(e) = session.advance(&mut emu, &input) {
            // someone who finished may quit a moment before we notice we're all done
            if finished && matches!(e, netplay::SessionError::PeerQuit { .. }) {
                break;
            }
            panic!("player {slot}: {e}");
        }
        if !finished && session.final_hashes().keys().next_back().is_some_and(|&f| f >= target) {
            finished = true;
            done.fetch_add(1, Ordering::SeqCst);
        }
        next += tick;
        if let Some(wait) = next.checked_duration_since(Instant::now()) {
            thread::sleep(wait);
        }
    }
    // a little more so the others get our last acks, then say goodbye
    for _ in 0..20 {
        let input = scripted_input(slot, session.current_frame(), input_size);
        let _ = session.advance(&mut emu, &input);
        thread::sleep(tick);
    }
    session.quit();
    (session.final_hashes().clone(), session.stats().clone())
}
