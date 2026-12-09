//! Talking to the matchmaker (netplay.sambonius.net) over a WebSocket.
//!
//! A WebSocket is a connection that stays open so both sides can send
//! messages whenever they like. We use it for two things:
//!
//! 1. **Signaling**: small JSON notes like "I'm here", "here are my
//!    addresses", "the host pressed start".
//! 2. **Relay**: if two players can't reach each other directly, their game
//!    packets go through the matchmaker instead (binary messages: the first
//!    byte says which player it's for / from).
//!
//! One background thread owns the connection. The rest of the program talks
//! to it through channels (thread-safe mailboxes), so nothing ever blocks
//! the game loop.

use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// How often we say "still here" so idle connections aren't dropped.
const PING_EVERY: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct PlayerInfo {
    pub slot: u8,
    pub name: String,
}

/// The game everyone in a room must have (decided by the host).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct RoomGame {
    pub emu: String,
    pub version: String,
    pub game: String,
    pub input_size: u32,
}

/// A message from the matchmaker.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum ServerEvent {
    /// We're connected to room `code`.
    Room {
        code: String,
    },
    /// Our hello was accepted: we're player `slot`.
    Welcome {
        slot: u8,
        name: String,
        players: Vec<PlayerInfo>,
        game: RoomGame,
        #[serde(default)]
        code: Option<String>,
    },
    Joined {
        slot: u8,
        name: String,
    },
    Left {
        slot: u8,
        #[serde(default)]
        name: Option<String>,
    },
    /// A note from another player.
    Signal {
        from: u8,
        #[serde(default)]
        data: Value,
    },
    /// The host pressed start.
    Start {
        players: Vec<PlayerInfo>,
        #[serde(default)]
        config: Value,
    },
    Error {
        code: String,
        #[serde(default)]
        msg: String,
    },
    Pong {},
    /// The connection ended (made by us, not the server).
    #[serde(skip)]
    Closed {
        reason: String,
    },
    /// Something newer than this client understands.
    #[serde(other)]
    Unknown,
}

/// A live connection to the matchmaker.
pub struct Signaling {
    out: Sender<Message>,
    events: Receiver<ServerEvent>,
    relay: Receiver<(u8, Vec<u8>)>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Signaling {
    /// Connect to a WebSocket URL like `wss://netplay.sambonius.net/create`.
    pub fn connect(url: &str) -> Result<Signaling, String> {
        let (mut ws, _response) = tungstenite::connect(url).map_err(|e| format!("can't reach {url}: {e}"))?;
        // Non-blocking: "is there a message?" returns right away instead of
        // waiting, so one thread can both read and write.
        let r = match ws.get_mut() {
            MaybeTlsStream::Plain(s) => s.set_nonblocking(true),
            MaybeTlsStream::Rustls(s) => s.get_mut().set_nonblocking(true),
            _ => Ok(()),
        };
        r.map_err(|e| e.to_string())?;

        let (out_tx, out_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let (relay_tx, relay_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let thread = thread::Builder::new()
            .name("netplay-signaling".into())
            .spawn(move || run(ws, out_rx, ev_tx, relay_tx, stop2))
            .map_err(|e| e.to_string())?;
        Ok(Signaling { out: out_tx, events: ev_rx, relay: relay_rx, stop, thread: Some(thread) })
    }

    /// Send a JSON control message.
    pub fn send_json(&self, v: &Value) {
        let _ = self.out.send(Message::text(v.to_string()));
    }

    /// Send a game packet through the relay to player `to` (255 = everyone).
    pub fn send_relay(&self, to: u8, packet: &[u8]) {
        let mut b = Vec::with_capacity(packet.len() + 1);
        b.push(to);
        b.extend_from_slice(packet);
        let _ = self.out.send(Message::binary(b));
    }

    /// The next message from the server, if one is waiting.
    pub fn try_event(&self) -> Option<ServerEvent> {
        self.events.try_recv().ok()
    }

    /// Wait up to `timeout` for the next message from the server.
    pub fn next_event(&self, timeout: Duration) -> Option<ServerEvent> {
        self.events.recv_timeout(timeout).ok()
    }

    /// The next relayed game packet: (from slot, packet).
    pub fn try_relay(&self) -> Option<(u8, Vec<u8>)> {
        self.relay.try_recv().ok()
    }
}

impl Drop for Signaling {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn is_would_block(e: &tungstenite::Error) -> bool {
    matches!(e, tungstenite::Error::Io(io) if io.kind() == ErrorKind::WouldBlock)
}

/// The background thread: shovel messages both ways until told to stop.
fn run(
    mut ws: WebSocket<MaybeTlsStream<TcpStream>>,
    out: Receiver<Message>,
    events: Sender<ServerEvent>,
    relay: Sender<(u8, Vec<u8>)>,
    stop: Arc<AtomicBool>,
) {
    let closed = |reason: String| {
        let _ = events.send(ServerEvent::Closed { reason });
    };
    let mut last_ping = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = ws.close(None);
            // give the goodbye a moment to go out
            let until = Instant::now() + Duration::from_millis(200);
            while Instant::now() < until {
                match ws.flush() {
                    Ok(()) => break,
                    Err(e) if is_would_block(&e) => thread::sleep(Duration::from_millis(2)),
                    Err(_) => break,
                }
            }
            return;
        }
        let mut busy = false;

        // outgoing
        while let Ok(m) = out.try_recv() {
            busy = true;
            match ws.write(m) {
                Ok(()) => {}
                Err(e) if is_would_block(&e) => {} // queued, goes out on flush
                Err(e) => return closed(e.to_string()),
            }
        }
        if last_ping.elapsed() >= PING_EVERY {
            last_ping = Instant::now();
            match ws.write(Message::text(r#"{"t":"ping"}"#)) {
                Err(e) if !is_would_block(&e) => return closed(e.to_string()),
                _ => {}
            }
        }
        match ws.flush() {
            Ok(()) => {}
            Err(e) if is_would_block(&e) => {}
            Err(e) => return closed(e.to_string()),
        }

        // incoming
        loop {
            match ws.read() {
                Ok(Message::Text(t)) => {
                    busy = true;
                    if let Ok(ev) = serde_json::from_str::<ServerEvent>(t.as_str()) {
                        let _ = events.send(ev);
                    }
                }
                Ok(Message::Binary(b)) => {
                    busy = true;
                    if !b.is_empty() {
                        let _ = relay.send((b[0], b[1..].to_vec()));
                    }
                }
                Ok(_) => {} // ping/pong/close frames are handled inside tungstenite
                Err(e) if is_would_block(&e) => break,
                Err(tungstenite::Error::ConnectionClosed) | Err(tungstenite::Error::AlreadyClosed) => {
                    return closed("the matchmaker closed the connection".into());
                }
                Err(e) => return closed(e.to_string()),
            }
        }

        if !busy {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_server_messages() {
        let ev: ServerEvent = serde_json::from_str(r#"{"t":"room","code":"OREO-1234","protocol":1}"#).unwrap();
        assert!(matches!(ev, ServerEvent::Room { code } if code == "OREO-1234"));
        let ev: ServerEvent = serde_json::from_str(
            r#"{"t":"welcome","slot":1,"name":"Bo","players":[{"slot":0,"name":"Samuel"},{"slot":1,"name":"Bo"}],
               "game":{"emu":"psxp","version":"1","game":"aa","input_size":2},"code":"OREO-1234"}"#,
        )
        .unwrap();
        match ev {
            ServerEvent::Welcome { slot, players, game, .. } => {
                assert_eq!(slot, 1);
                assert_eq!(players.len(), 2);
                assert_eq!(game.input_size, 2);
            }
            other => panic!("{other:?}"),
        }
        let ev: ServerEvent = serde_json::from_str(r#"{"t":"pong","at":null}"#).unwrap();
        assert!(matches!(ev, ServerEvent::Pong {}));
        let ev: ServerEvent = serde_json::from_str(r#"{"t":"something_new","x":1}"#).unwrap();
        assert!(matches!(ev, ServerEvent::Unknown));
        let ev: ServerEvent = serde_json::from_str(r#"{"t":"error","code":"full","msg":"That room is full"}"#).unwrap();
        assert!(matches!(ev, ServerEvent::Error { code, .. } if code == "full"));
    }
}
