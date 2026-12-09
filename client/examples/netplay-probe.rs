//! netplay-probe: test netplay between two real computers.
//!
//!   netplay-probe host          make a room, print its code
//!   netplay-probe join CODE     join that room
//!   netplay-probe               (double-click) asks which one
//!
//! Both sides play the pretend `CounterGame` through the real matchmaker,
//! real STUN, real hole punching (or the relay) for about 60 seconds, with
//! rollback and desync checks, then print what happened in plain English and
//! save it to `netplay-probe-log.txt` next to the exe.
//!
//! Console only: no windows, no sound.
//!
//! Build a self-contained exe (no Rust or Visual C++ runtime needed on the
//! other PC):
//!   set RUSTFLAGS=-C target-feature=+crt-static
//!   cargo build --release --example netplay-probe

use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::net::{Ipv4Addr, UdpSocket};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use netplay::packet::Packet;
use netplay::signaling::ServerEvent;
use netplay::testing::{CounterGame, scripted_input};
use netplay::{
    Advance, GameConfig, GameInfo, Lobby, LobbyOptions, NetTransport, PathKind, Session, SessionError, Transport,
};
use serde_json::json;

const INPUT: usize = 2;
const FPS: u32 = 60;
/// About 60 seconds of game.
const TARGET_FRAME: u32 = 60 * FPS;
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    let mut log = Log::new();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = match args.first().map(|s| s.to_lowercase()) {
        Some(m) if m == "host" => Mode::Host,
        Some(m) if m == "join" && args.len() >= 2 => Mode::Join(args[1].clone()),
        Some(_) => {
            println!("usage:  netplay-probe host");
            println!("        netplay-probe join CODE");
            return;
        }
        None => ask_mode(),
    };
    let ok = run(mode, &mut log);
    log.save();
    if !ok {
        std::process::exit(1);
    }
    // double-clicked: keep the window open so the result can be read
    if args.is_empty() {
        println!();
        println!("Press Enter to close.");
        let _ = std::io::stdin().lock().read_line(&mut String::new());
    }
}

enum Mode {
    Host,
    Join(String),
}

fn ask_mode() -> Mode {
    println!("netplay-probe {VERSION}");
    println!("Type H and press Enter to HOST,");
    println!("or type the room code your friend gave you (like OREO-4827) to JOIN:");
    print!("> ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    let line = line.trim();
    if line.eq_ignore_ascii_case("h") || line.eq_ignore_ascii_case("host") || line.is_empty() {
        Mode::Host
    } else {
        Mode::Join(line.to_string())
    }
}

fn run(mode: Mode, log: &mut Log) -> bool {
    log.line(&format!("netplay-probe {VERSION}, {}", now_text()));

    // 1. What kind of router are we behind?
    let nat = nat_check();
    log.line(&format!("Router check: {nat}"));

    // 2. Meet up through the matchmaker.
    let game = GameInfo::new("netplay-probe", VERSION, b"netplay-probe CounterGame", INPUT as u8);
    let opts = LobbyOptions {
        name: match mode {
            Mode::Host => "host".into(),
            Mode::Join(_) => "guest".into(),
        },
        punch_time: Duration::from_secs(5),
        timeout: Duration::from_secs(20),
        ..Default::default()
    };
    let lobby = match &mode {
        Mode::Host => Lobby::create(opts, &game),
        Mode::Join(code) => Lobby::join(opts, &game, code),
    };
    let mut lobby = match lobby {
        Ok(l) => l,
        Err(e) => {
            log.line(&format!("FAILED to get into a room: {e}"));
            return false;
        }
    };
    log.line(&format!(
        "Internet address (from STUN): {}",
        lobby.public_addr().map_or("unknown".into(), |a| a.to_string())
    ));

    if lobby.is_host() {
        let code = lobby.code().to_string();
        let spaced: String = code.chars().flat_map(|c| [c, ' ']).collect();
        let bar = "=".repeat(spaced.len() + 8);
        println!();
        println!("  {bar}");
        println!("  ||  {}  ||", " ".repeat(spaced.len()));
        println!("  ||  {spaced}  ||");
        println!("  ||  {}  ||", " ".repeat(spaced.len()));
        println!("  {bar}");
        println!();
        println!("  On the other PC run:   netplay-probe join {code}");
        println!("  (or double-click it and type {code})");
        println!();
        log.quiet(&format!("Hosting room {code}"));
        println!("Waiting for the other player (up to 15 minutes)...");
        if let Err(e) = lobby.wait_for_players(2, Duration::from_secs(15 * 60)) {
            log.line(&format!("FAILED: nobody joined ({e})"));
            return false;
        }
        if let Err(e) = lobby.start_game(GameConfig::default()) {
            log.line(&format!("FAILED to start: {e}"));
            return false;
        }
    } else {
        log.line(&format!("Joined room {} as player {}", lobby.code(), lobby.slot() + 1));
    }

    let start = match lobby.wait_for_start(Duration::from_secs(30)) {
        Ok(s) => s,
        Err(e) => {
            log.line(&format!("FAILED waiting for the start: {e}"));
            return false;
        }
    };
    let me = lobby.slot();
    let Some(peer) = start.players.iter().map(|p| p.slot).find(|&s| s != me) else {
        log.line("FAILED: the other player left before the start");
        return false;
    };

    // 3. Hole punching.
    println!("Connecting (hole punching, up to 5 seconds)...");
    let (transport, cfg) = match lobby.connect(&start) {
        Ok(x) => x,
        Err(e) => {
            log.line(&format!("FAILED to connect: {e}"));
            return false;
        }
    };
    let connection = match transport.path(peer) {
        Some(PathKind::Direct(addr)) => format!("DIRECT (hole punch worked, talking straight to {addr})"),
        _ => "RELAY (hole punch didn't get through, going via netplay.sambonius.net)".to_string(),
    };
    log.line(&format!("Connection: {connection}"));

    // 4. Play for about a minute.
    println!("Playing a pretend game for about 60 seconds...");
    let mut session = Session::new(cfg, Probe::new(transport)).expect("session settings");
    let mut emu = CounterGame::default();
    let tick = Duration::from_secs(1) / FPS;
    let mut next = Instant::now();
    let mut next_report = Instant::now() + Duration::from_secs(5);
    let mut finished_at: Option<Instant> = None;
    let mut error: Option<SessionError> = None;
    let started = Instant::now();
    loop {
        let input = scripted_input(me, session.current_frame(), INPUT);
        match session.advance(&mut emu, &input) {
            Ok(Advance::Ran { .. }) | Ok(Advance::Waiting(_)) => {}
            Err(SessionError::PeerQuit { .. }) if finished_at.is_some() => break,
            Err(e) => {
                error = Some(e);
                break;
            }
        }
        if finished_at.is_none() && session.final_hashes().keys().next_back().is_some_and(|&f| f >= TARGET_FRAME) {
            finished_at = Some(Instant::now());
        }
        // keep going 2 more seconds so the other side gets our last inputs
        if finished_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(2)) {
            break;
        }
        if started.elapsed() > Duration::from_secs(180) {
            error = Some(SessionError::Disconnected { slot: peer });
            break;
        }
        if Instant::now() >= next_report {
            next_report += Duration::from_secs(5);
            let s = session.stats();
            println!(
                "  {:>3}s  frame {:>4}/{TARGET_FRAME}  ping {}  rollbacks {}",
                started.elapsed().as_secs(),
                session.current_frame(),
                session.transport().ping_short(),
                s.rollbacks
            );
        }
        next += tick;
        match next.checked_duration_since(Instant::now()) {
            Some(wait) => thread::sleep(wait),
            None => next = Instant::now(), // fell behind; don't try to catch up in a burst
        }
    }

    // 5. Swap packet counts so we can work out packet loss both ways.
    let probe = session.transport();
    let my_sent = probe.sent_counted;
    let my_recv = probe.recv_counted;
    probe.inner.send_note(peer, json!({"kind": "probe_counts", "sent": my_sent}));
    let mut their_sent: Option<u64> = None;
    let wait_until = Instant::now() + Duration::from_secs(4);
    while their_sent.is_none() && Instant::now() < wait_until {
        // keep draining packets so the relay channel doesn't pile up
        while session.transport_mut().recv().is_some() {}
        while let Some(ev) = session.transport_mut().inner.poll_event() {
            if let ServerEvent::Signal { data, .. } = ev
                && data["kind"] == "probe_counts"
            {
                their_sent = data["sent"].as_u64();
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    session.quit();

    // 6. The verdict.
    let s = session.stats().clone();
    let probe = session.transport();
    log.line("");
    log.line("================ RESULT ================");
    log.line(&format!("Connection:   {connection}"));
    log.line(&format!("Router check: {nat}"));
    log.line(&format!("Ping:         {}", probe.ping_text()));
    let loss = match their_sent {
        Some(sent) if sent > 0 => {
            let lost = sent.saturating_sub(my_recv);
            format!("{:.1}% of their packets never reached us ({lost} of {sent})", lost as f64 * 100.0 / sent as f64)
        }
        _ => "unknown (the other side didn't send its count)".into(),
    };
    log.line(&format!("Packet loss:  {loss}"));
    log.line(&format!(
        "Rollbacks:    {} (biggest {} frames, {} frames re-run in total)",
        s.rollbacks, s.max_rollback, s.replayed_frames
    ));
    log.line(&format!("Waits:        {} for the other player, {} for time sync", s.peer_waits, s.sync_waits));
    log.line(&format!("Frames:       {} played, {} desync checks passed", s.frames, s.hashes_checked));
    let verdict = match &error {
        None if s.hashes_checked > 0 => {
            log.line("Sync:         IN SYNC ✅");
            true
        }
        None => {
            log.line("Sync:         no desync checks happened (game too short?) ❌");
            false
        }
        Some(e @ SessionError::Desync { .. }) => {
            log.line(&format!("Sync:         DESYNC ❌  ({e})"));
            false
        }
        Some(e) => {
            log.line(&format!("Sync:         didn't finish ❌  ({e})"));
            false
        }
    };
    log.line("========================================");
    verdict
}

/// Ask two different STUN servers what our address is, from one socket.
/// Same outside port both times = a friendly router (hole punching should
/// work). Different ports = "symmetric" NAT (common on phone hotspots), where
/// punching usually fails and the relay takes over.
fn nat_check() -> String {
    let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else { return "couldn't open a socket".into() };
    let t = Duration::from_millis(1500);
    let a = netplay::stun::query(&sock, "stun.cloudflare.com:3478", t);
    let b = netplay::stun::query(&sock, "stun.l.google.com:19302", t);
    match (a, b) {
        (Ok(a), Ok(b)) if a == b => {
            format!("friendly router (same outside address {a} for everyone), direct should work")
        }
        (Ok(a), Ok(b)) => format!(
            "strict \"symmetric\" router (outside address changes: {a} vs {b}), direct may fail, relay will cover it"
        ),
        (Ok(a), Err(_)) | (Err(_), Ok(a)) => format!("outside address {a} (only one STUN server answered)"),
        (Err(e), Err(_)) => format!("STUN blocked or offline ({e}), relay will be used"),
    }
}

/// Wraps the real transport to measure ping and count packets.
struct Probe {
    inner: NetTransport,
    /// (newest input frame in a packet, when we first sent it)
    in_flight: VecDeque<(u32, Instant)>,
    newest_sent: Option<u32>,
    rtts_ms: Vec<f64>,
    /// Input packets sent / received while the sender was before
    /// TARGET_FRAME. Both sides count the same window, so comparing gives
    /// exact packet loss.
    sent_counted: u64,
    recv_counted: u64,
}

impl Probe {
    fn new(inner: NetTransport) -> Self {
        Probe {
            inner,
            in_flight: VecDeque::new(),
            newest_sent: None,
            rtts_ms: Vec::new(),
            sent_counted: 0,
            recv_counted: 0,
        }
    }

    fn ping_short(&self) -> String {
        let mut v = self.rtts_ms.clone();
        v.sort_by(|a, b| a.total_cmp(b));
        v.get(v.len() / 2).map_or("?".into(), |m| format!("{m:.0} ms"))
    }

    /// Median round trip. Includes up to one frame (16 ms) of the other
    /// side waiting for its next tick to answer.
    fn ping_text(&self) -> String {
        if self.rtts_ms.is_empty() {
            return "not measured yet".into();
        }
        let mut v = self.rtts_ms.clone();
        v.sort_by(|a, b| a.total_cmp(b));
        let median = v[v.len() / 2];
        let worst = v[v.len() * 95 / 100];
        format!("{median:.0} ms round trip (95% under {worst:.0} ms; measured at game speed, so never below ~17 ms)")
    }
}

impl Transport for Probe {
    fn send(&mut self, to: u8, packet: &[u8]) {
        if let Ok((_, Packet::Input(p))) = Packet::decode(packet) {
            if p.frame < TARGET_FRAME {
                self.sent_counted += 1;
            }
            if p.count() > 0 {
                let newest = p.start + p.count() as u32 - 1;
                if self.newest_sent.is_none_or(|n| newest > n) {
                    self.newest_sent = Some(newest);
                    self.in_flight.push_back((newest, Instant::now()));
                }
            }
        }
        self.inner.send(to, packet)
    }

    fn recv(&mut self) -> Option<(u8, Vec<u8>)> {
        let got = self.inner.recv();
        if let Some((_, bytes)) = &got
            && let Ok((_, Packet::Input(p))) = Packet::decode(bytes)
        {
            if p.frame < TARGET_FRAME {
                self.recv_counted += 1;
            }
            // they now have every input before p.ack: time the newest one
            let mut acked = None;
            while self.in_flight.front().is_some_and(|&(f, _)| f < p.ack) {
                acked = self.in_flight.pop_front();
            }
            if let Some((_, sent_at)) = acked {
                self.rtts_ms.push(sent_at.elapsed().as_secs_f64() * 1000.0);
            }
        }
        got
    }
}

/// Prints to the console and remembers it for the log file.
struct Log {
    text: String,
}

impl Log {
    fn new() -> Self {
        Log { text: String::new() }
    }
    fn line(&mut self, s: &str) {
        println!("{s}");
        self.quiet(s);
    }
    fn quiet(&mut self, s: &str) {
        self.text.push_str(s);
        self.text.push_str("\r\n");
    }
    /// Append to netplay-probe-log.txt next to the exe.
    fn save(&self) {
        let path = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("netplay-probe-log.txt")))
            .unwrap_or_else(|| "netplay-probe-log.txt".into());
        let r = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| f.write_all(format!("{}\r\n", self.text).as_bytes()));
        match r {
            Ok(()) => println!("(saved to {})", path.display()),
            Err(e) => println!("(couldn't save the log to {}: {e})", path.display()),
        }
    }
}

/// "2026-12-09 14:03:22 UTC" without pulling in a date library.
fn now_text() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // days since 1970-01-01 -> year/month/day (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC", rem / 3600, rem % 3600 / 60, rem % 60)
}
