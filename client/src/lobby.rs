//! Getting players together and connected.
//!
//! The steps, start to finish:
//!
//! 1. **Open a UDP socket** (that's what game packets travel on) and ask a
//!    STUN server for our internet address.
//! 2. **Connect to the matchmaker** and either make a room (`Lobby::create`,
//!    you get a code like OREO-4827) or join one (`Lobby::join`).
//! 3. **Say hello** with which emulator, version and game (a SHA-1 of the
//!    ROM/disc) we have. The matchmaker refuses mismatches, and we double
//!    check its answer ourselves too.
//! 4. **Swap addresses** ("candidates") with everyone through the
//!    matchmaker: our home-network address, 127.0.0.1 (same computer), and
//!    our internet address from STUN. Each comes with a secret token.
//! 5. The host presses **start**. Everyone gets the same player list and
//!    settings.
//! 6. **Hole punching** (`Lobby::connect`): everyone fires "Punch" packets at
//!    each other's addresses for a few seconds. Sending a packet out makes
//!    your router let replies back in, so if both sides do it at once,
//!    usually a path opens up. When the other side answers "PunchAck", we
//!    have a direct connection.
//! 7. Anyone we couldn't reach directly gets the **relay**: packets go
//!    through the matchmaker instead. A bit slower, but always works.
//!
//! The result is a [`NetTransport`] for the rollback
//! [`Session`](crate::session::Session).

use std::collections::HashMap;
use std::fmt;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::packet::Packet;
use crate::session::SessionConfig;
use crate::signaling::{PlayerInfo, ServerEvent, Signaling};
use crate::transport::Transport;
use crate::{stun, util};

/// The matchmaker Samuel runs on Cloudflare.
pub const DEFAULT_SERVER: &str = "wss://netplay.sambonius.net";
/// Matches the server's PROTOCOL constant.
pub const PROTOCOL: u32 = 1;

/// Which game we're playing. Everyone in a room must have the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameInfo {
    /// Emulator name, e.g. "psxp".
    pub emu: String,
    /// Emulator version. Different versions might emulate slightly
    /// differently, which would desync.
    pub version: String,
    /// SHA-1 of the ROM / disc image, 40 lowercase hex letters.
    pub sha1: String,
    /// Bytes of input per player per frame.
    pub input_size: u8,
}

impl GameInfo {
    /// Fingerprint `rom` (the whole game file) with SHA-1.
    pub fn new(emu: &str, version: &str, rom: &[u8], input_size: u8) -> Self {
        GameInfo {
            emu: emu.into(),
            version: version.into(),
            sha1: sha1_smol::Sha1::from(rom).digest().to_string(),
            input_size,
        }
    }
}

/// Settings for connecting.
#[derive(Clone, Debug)]
pub struct LobbyOptions {
    /// Matchmaker address, `wss://...` (or `ws://...` for a local test one).
    pub server: String,
    /// Shown to the other players.
    pub name: String,
    /// STUN server to learn our internet address. `None` = don't ask
    /// (fine for same-house / same-computer games).
    pub stun_server: Option<String>,
    /// Try direct connections at all. `false` = always use the relay.
    pub direct: bool,
    /// How long to try hole punching before falling back to the relay.
    pub punch_time: Duration,
    /// How long to wait for the matchmaker to answer.
    pub timeout: Duration,
}

impl Default for LobbyOptions {
    fn default() -> Self {
        LobbyOptions {
            server: DEFAULT_SERVER.into(),
            name: "Player".into(),
            stun_server: Some(stun::DEFAULT_SERVER.into()),
            direct: true,
            punch_time: Duration::from_secs(3),
            timeout: Duration::from_secs(10),
        }
    }
}

/// The settings the host picks for everyone.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GameConfig {
    pub input_delay: u32,
    pub max_prediction: u32,
    pub hash_interval: u32,
}

impl Default for GameConfig {
    fn default() -> Self {
        let d = SessionConfig::new(&[0], 0, 1);
        GameConfig { input_delay: d.input_delay, max_prediction: d.max_prediction, hash_interval: d.hash_interval }
    }
}

/// What the host's start message said.
#[derive(Clone, Debug)]
pub struct StartInfo {
    pub players: Vec<PlayerInfo>,
    pub config: GameConfig,
}

/// Things that can happen in the lobby while waiting.
#[derive(Clone, Debug)]
pub enum LobbyEvent {
    Joined(PlayerInfo),
    Left { slot: u8 },
    Started(StartInfo),
    Error { code: String, msg: String },
    Closed(String),
}

#[derive(Debug)]
pub enum NetError {
    Io(io::Error),
    /// Couldn't talk to the matchmaker.
    Connect(String),
    /// The matchmaker said no (room full, wrong game...). `msg` is written
    /// for people, show it as-is.
    Server {
        code: String,
        msg: String,
    },
    /// The matchmaker connection dropped.
    Closed(String),
    Timeout(&'static str),
    /// The room's game doesn't match ours.
    WrongGame(String),
    NotHost,
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NetError::Io(e) => write!(f, "network error: {e}"),
            NetError::Connect(m) => write!(f, "{m}"),
            NetError::Server { msg, code } => write!(f, "{msg} ({code})"),
            NetError::Closed(m) => write!(f, "lost the matchmaker: {m}"),
            NetError::Timeout(what) => write!(f, "timed out waiting for {what}"),
            NetError::WrongGame(m) => write!(f, "{m}"),
            NetError::NotHost => write!(f, "only the host can start the game"),
        }
    }
}

impl std::error::Error for NetError {}

impl From<io::Error> for NetError {
    fn from(e: io::Error) -> Self {
        NetError::Io(e)
    }
}

/// A room we're in, before the game starts.
pub struct Lobby {
    sig: Signaling,
    sock: UdpSocket,
    token: u32,
    cands: Vec<SocketAddr>,
    public_addr: Option<SocketAddr>,
    slot: u8,
    code: String,
    players: Vec<PlayerInfo>,
    peer_cands: HashMap<u8, (u32, Vec<SocketAddr>)>,
    opts: LobbyOptions,
    input_size: u8,
    start: Option<StartInfo>,
}

impl Lobby {
    /// Make a new room and be its host (player 1, slot 0).
    pub fn create(opts: LobbyOptions, game: &GameInfo) -> Result<Lobby, NetError> {
        Self::open(opts, game, "/create".into())
    }

    /// Join a friend's room by its code (like "OREO-4827"; any case).
    pub fn join(opts: LobbyOptions, game: &GameInfo, code: &str) -> Result<Lobby, NetError> {
        let code = code.trim().to_uppercase();
        Self::open(opts, game, format!("/join/{code}"))
    }

    fn open(opts: LobbyOptions, game: &GameInfo, path: String) -> Result<Lobby, NetError> {
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        let public_addr = match (&opts.stun_server, opts.direct) {
            (Some(server), true) => stun::query(&sock, server, Duration::from_millis(1500)).ok(),
            _ => None,
        };
        sock.set_nonblocking(true)?;
        let port = sock.local_addr()?.port();
        let mut cands = Vec::new();
        if opts.direct {
            if let Some(ip) = lan_ip() {
                cands.push(SocketAddr::new(ip, port));
            }
            cands.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
            if let Some(p) = public_addr.filter(|p| !cands.contains(p)) {
                cands.push(p);
            }
        }

        let url = format!("{}{}", opts.server.trim_end_matches('/'), path);
        let sig = Signaling::connect(&url).map_err(NetError::Connect)?;
        let code = wait_for(&sig, opts.timeout, "the room", |ev| match ev {
            ServerEvent::Room { code } => Some(code),
            _ => None,
        })?;

        let mut hello = json!({
            "t": "hello",
            "protocol": PROTOCOL,
            "emu": game.emu,
            "version": game.version,
            "game": game.sha1,
            "input_size": game.input_size,
            "name": opts.name,
        });
        // Developers' test runs carry a pass so they don't use up the
        // one-game-per-15-minutes limit. Players never set this.
        if let Ok(pass) = std::env::var("NETPLAY_TEST_KEY") {
            hello["pass"] = json!(pass);
        }
        sig.send_json(&hello);
        let (slot, players, room_game) = wait_for(&sig, opts.timeout, "the welcome", |ev| match ev {
            ServerEvent::Welcome { slot, players, game, .. } => Some((slot, players, game)),
            _ => None,
        })?;
        // Trust, but check: the server should have refused a mismatch already.
        if room_game.emu != game.emu
            || room_game.version != game.version
            || room_game.game != game.sha1
            || room_game.input_size != game.input_size as u32
        {
            return Err(NetError::WrongGame(format!(
                "the room is playing {} {} game {} but we have {} {} game {}",
                room_game.emu, room_game.version, room_game.game, game.emu, game.version, game.sha1
            )));
        }

        let lobby = Lobby {
            sig,
            sock,
            token: util::random_u64() as u32,
            cands,
            public_addr,
            slot,
            code,
            players,
            peer_cands: HashMap::new(),
            opts,
            input_size: game.input_size,
            start: None,
        };
        lobby.send_cands(json!("all"));
        Ok(lobby)
    }

    /// The room code to tell your friends.
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Our slot: 0 = host / player 1, 1 = player 2, ...
    pub fn slot(&self) -> u8 {
        self.slot
    }

    pub fn is_host(&self) -> bool {
        self.slot == 0
    }

    pub fn players(&self) -> &[PlayerInfo] {
        &self.players
    }

    /// Our internet address according to STUN (if we asked).
    pub fn public_addr(&self) -> Option<SocketAddr> {
        self.public_addr
    }

    /// Our addresses we tell other players about.
    pub fn candidates(&self) -> &[SocketAddr] {
        &self.cands
    }

    fn send_cands(&self, to: Value) {
        let addrs: Vec<String> = self.cands.iter().map(|a| a.to_string()).collect();
        self.sig.send_json(&json!({
            "t": "signal",
            "to": to,
            "data": { "kind": "cands", "token": self.token, "addrs": addrs },
        }));
    }

    /// Check for news (people joining/leaving, the start). Call this
    /// regularly (every frame is fine) while in the lobby screen.
    pub fn poll(&mut self) -> Vec<LobbyEvent> {
        let mut out = Vec::new();
        while let Some(ev) = self.sig.try_event() {
            self.handle(ev, &mut out);
        }
        out
    }

    fn handle(&mut self, ev: ServerEvent, out: &mut Vec<LobbyEvent>) {
        match ev {
            ServerEvent::Joined { slot, name } => {
                self.players.retain(|p| p.slot != slot);
                let p = PlayerInfo { slot, name };
                self.players.push(p.clone());
                self.players.sort_by_key(|p| p.slot);
                // they missed our addresses (sent before they arrived)
                self.send_cands(json!(slot));
                out.push(LobbyEvent::Joined(p));
            }
            ServerEvent::Left { slot, .. } => {
                self.players.retain(|p| p.slot != slot);
                self.peer_cands.remove(&slot);
                out.push(LobbyEvent::Left { slot });
            }
            ServerEvent::Signal { from, data } => {
                if data["kind"] == "cands" {
                    let token = data["token"].as_u64().unwrap_or(0) as u32;
                    let addrs = data["addrs"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|s| s.as_str()?.parse().ok()).take(8).collect())
                        .unwrap_or_default();
                    self.peer_cands.insert(from, (token, addrs));
                }
            }
            ServerEvent::Start { players, config } => {
                let config = serde_json::from_value(config).unwrap_or_default();
                self.players = players.clone();
                let s = StartInfo { players, config };
                self.start = Some(s.clone());
                out.push(LobbyEvent::Started(s));
            }
            ServerEvent::Error { code, msg } => out.push(LobbyEvent::Error { code, msg }),
            ServerEvent::Closed { reason } => out.push(LobbyEvent::Closed(reason)),
            _ => {}
        }
    }

    /// Host only: start the game for everyone in the room now.
    pub fn start_game(&self, config: GameConfig) -> Result<(), NetError> {
        if !self.is_host() {
            return Err(NetError::NotHost);
        }
        self.sig.send_json(&json!({ "t": "start", "config": config }));
        Ok(())
    }

    /// Wait (handling lobby news) until there are at least `count` players.
    pub fn wait_for_players(&mut self, count: usize, timeout: Duration) -> Result<(), NetError> {
        self.wait_until(timeout, "players", |l| l.players.len() >= count)
    }

    /// Wait (handling lobby news) until the host starts the game.
    pub fn wait_for_start(&mut self, timeout: Duration) -> Result<StartInfo, NetError> {
        self.wait_until(timeout, "the host to start", |l| l.start.is_some())?;
        Ok(self.start.clone().unwrap())
    }

    fn wait_until(
        &mut self,
        timeout: Duration,
        what: &'static str,
        done: impl Fn(&Lobby) -> bool,
    ) -> Result<(), NetError> {
        let deadline = Instant::now() + timeout;
        loop {
            for ev in self.poll() {
                match ev {
                    LobbyEvent::Error { code, msg } => return Err(NetError::Server { code, msg }),
                    LobbyEvent::Closed(r) => return Err(NetError::Closed(r)),
                    _ => {}
                }
            }
            if done(self) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(NetError::Timeout(what));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// The game has started: punch holes to everyone, then hand back the
    /// transport and the session settings to play with.
    pub fn connect(mut self, start: &StartInfo) -> Result<(NetTransport, SessionConfig), NetError> {
        let me = self.slot;
        let mut paths = Paths { me, token: self.token, peers: HashMap::new() };
        for p in &start.players {
            if p.slot != me {
                paths.peers.insert(p.slot, PeerPath::default());
            }
        }

        if self.opts.direct {
            let deadline = Instant::now() + self.opts.punch_time;
            let mut next_punch = Instant::now();
            let mut buf = [0u8; 1500];
            loop {
                // late address notes still count
                let mut news = Vec::new();
                while let Some(ev) = self.sig.try_event() {
                    self.handle(ev, &mut news);
                }
                for (slot, path) in paths.peers.iter_mut() {
                    if let Some((token, addrs)) = self.peer_cands.get(slot) {
                        path.token = Some(*token);
                        for a in addrs {
                            if !path.targets.contains(a) {
                                path.targets.push(*a);
                            }
                        }
                    }
                }

                let now = Instant::now();
                if now >= next_punch {
                    next_punch = now + Duration::from_millis(40);
                    for path in paths.peers.values() {
                        if let (None, Some(token)) = (path.direct, path.token) {
                            let punch = Packet::Punch { token }.encode(me);
                            for a in &path.targets {
                                let _ = self.sock.send_to(&punch, a);
                            }
                        }
                    }
                }

                loop {
                    match self.sock.recv_from(&mut buf) {
                        Ok((n, from)) => {
                            paths.on_udp(&self.sock, from, &buf[..n]);
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == ErrorKind::ConnectionReset => continue,
                        Err(_) => break,
                    }
                }

                if paths.peers.values().all(|p| p.direct.is_some()) || Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
        }

        let mut cfg =
            SessionConfig::new(&start.players.iter().map(|p| p.slot).collect::<Vec<_>>(), me, self.input_size as usize);
        cfg.input_delay = start.config.input_delay;
        cfg.max_prediction = start.config.max_prediction;
        cfg.hash_interval = start.config.hash_interval;
        let transport = NetTransport {
            sock: self.sock,
            sig: self.sig,
            paths,
            answer_punches: self.opts.direct,
            buf: vec![0; 1500],
        };
        Ok((transport, cfg))
    }
}

/// Wait for the first server message `pick` likes. Errors and closes end
/// the wait early.
fn wait_for<T>(
    sig: &Signaling,
    timeout: Duration,
    what: &'static str,
    mut pick: impl FnMut(ServerEvent) -> Option<T>,
) -> Result<T, NetError> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(NetError::Timeout(what));
        }
        match sig.next_event(left) {
            Some(ServerEvent::Error { code, msg }) => return Err(NetError::Server { code, msg }),
            Some(ServerEvent::Closed { reason }) => return Err(NetError::Closed(reason)),
            Some(ev) => {
                if let Some(v) = pick(ev) {
                    return Ok(v);
                }
            }
            None => return Err(NetError::Timeout(what)),
        }
    }
}

/// Our address on the home network. Trick: "connecting" a UDP socket sends
/// nothing, but makes the computer pick which network card it would use.
fn lan_ip() -> Option<IpAddr> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((Ipv4Addr::new(8, 8, 8, 8), 80)).ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}

/// How we reach one other player.
#[derive(Clone, Debug, Default)]
struct PeerPath {
    /// Their secret token (from their address note).
    token: Option<u32>,
    /// Addresses to punch.
    targets: Vec<SocketAddr>,
    /// Addresses that proved they're really them (sent our token back).
    heard: Vec<SocketAddr>,
    /// Where we send directly. `None` = use the relay.
    direct: Option<SocketAddr>,
}

/// The punching bookkeeping, shared by the punch phase and the game.
struct Paths {
    me: u8,
    token: u32,
    peers: HashMap<u8, PeerPath>,
}

impl Paths {
    /// Handle one UDP packet. Punches are answered here; a game packet from
    /// a known address is returned for the session.
    fn on_udp(&mut self, sock: &UdpSocket, from: SocketAddr, bytes: &[u8]) -> Option<u8> {
        let Ok((slot, packet)) = Packet::decode(bytes) else { return None };
        let me = self.me;
        let my_token = self.token;
        let peer = self.peers.get_mut(&slot)?;
        match packet {
            Packet::Punch { token } if token == my_token => {
                // They can reach us from `from`. Answer there, and also punch
                // back there (it may be an address they didn't know they had).
                if !peer.heard.contains(&from) {
                    peer.heard.push(from);
                }
                if !peer.targets.contains(&from) {
                    peer.targets.push(from);
                }
                if let Some(t) = peer.token {
                    let _ = sock.send_to(&Packet::PunchAck { token: t }.encode(me), from);
                }
                None
            }
            Packet::PunchAck { token } if token == my_token => {
                // Our punch got through and they answered: direct path!
                if !peer.heard.contains(&from) {
                    peer.heard.push(from);
                }
                if peer.direct.is_none() {
                    peer.direct = Some(from);
                }
                None
            }
            Packet::Punch { .. } | Packet::PunchAck { .. } => None,
            _ => (peer.heard.contains(&from) || peer.direct == Some(from)).then_some(slot),
        }
    }
}

/// How packets to one player travel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathKind {
    Direct(SocketAddr),
    Relay,
}

/// The real network transport: UDP straight to players we could punch
/// through to, the matchmaker relay for everyone else. We always listen on
/// both, so it's fine if two players picked different paths.
pub struct NetTransport {
    sock: UdpSocket,
    sig: Signaling,
    paths: Paths,
    answer_punches: bool,
    buf: Vec<u8>,
}

impl NetTransport {
    /// How we're sending to player `slot`.
    pub fn path(&self, slot: u8) -> Option<PathKind> {
        let p = self.paths.peers.get(&slot)?;
        Some(match p.direct {
            Some(a) => PathKind::Direct(a),
            None => PathKind::Relay,
        })
    }

    /// News from the matchmaker during the game (mostly `Left`).
    pub fn poll_event(&mut self) -> Option<ServerEvent> {
        self.sig.try_event()
    }

    /// Send a small JSON note to player `to` through the matchmaker (it
    /// arrives as a `ServerEvent::Signal`). Handy for chat or end-of-game
    /// stats. Not for game inputs: those go through the session.
    pub fn send_note(&self, to: u8, data: Value) {
        self.sig.send_json(&json!({ "t": "signal", "to": to, "data": data }));
    }
}

impl Transport for NetTransport {
    fn send(&mut self, to: u8, packet: &[u8]) {
        match self.paths.peers.get(&to).and_then(|p| p.direct) {
            Some(addr) => {
                let _ = self.sock.send_to(packet, addr);
            }
            None => self.sig.send_relay(to, packet),
        }
    }

    fn recv(&mut self) -> Option<(u8, Vec<u8>)> {
        loop {
            match self.sock.recv_from(&mut self.buf) {
                Ok((n, from)) => {
                    let bytes = &self.buf[..n];
                    // keep answering punches from players still punching
                    if !self.answer_punches && matches!(Packet::decode(bytes), Ok((_, Packet::Punch { .. }))) {
                        continue;
                    }
                    if let Some(slot) = self.paths.on_udp(&self.sock, from, bytes) {
                        return Some((slot, bytes.to_vec()));
                    }
                }
                Err(e) if e.kind() == ErrorKind::ConnectionReset => continue, // Windows ICMP noise
                Err(_) => break,                                              // WouldBlock = nothing left
            }
        }
        self.sig.try_relay()
    }
}
