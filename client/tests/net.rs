//! Real sockets, real WebSockets, real threads, all on this computer: a
//! mock matchmaker on 127.0.0.1, players finding each other through it,
//! hole punching over loopback (or using the relay), then a full rollback
//! game with packets deliberately lost and delayed.

mod common;

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::thread;
use std::time::Duration;

use common::{MockServer, play};
use netplay::testing::reference_hashes;
use netplay::transport::Lossy;
use netplay::{GameConfig, GameInfo, Lobby, LobbyOptions, NetError, PathKind, Session};

const INPUT: usize = 2;
const TICK: Duration = Duration::from_millis(4);

fn game() -> GameInfo {
    GameInfo::new("testemu", "1.0", b"pretend this is a ROM", INPUT as u8)
}

fn opts(server: &MockServer, name: &str, direct: bool) -> LobbyOptions {
    LobbyOptions {
        server: server.url.clone(),
        name: name.into(),
        stun_server: None, // no internet in this test
        direct,
        punch_time: Duration::from_secs(2),
        timeout: Duration::from_secs(5),
    }
}

/// Everyone joins `server`, the host starts, everyone connects and plays to
/// `target` with a lossy link. Checks every fingerprint against the perfect
/// run. Returns each player's paths to the others.
fn full_game(server: &MockServer, direct: &[bool], target: u32) -> Vec<Vec<(u8, PathKind)>> {
    let mut host = Lobby::create(opts(server, "Samuel", direct[0]), &game()).unwrap();
    assert!(host.code().starts_with("MOCK-"));
    assert!(host.is_host());
    let mut lobbies = vec![];
    for (i, &d) in direct.iter().enumerate().skip(1) {
        // lowercase code on purpose: joining is case-insensitive
        let l = Lobby::join(opts(server, &format!("P{}", i + 1), d), &game(), &host.code().to_lowercase()).unwrap();
        assert_eq!(l.slot() as usize, i);
        lobbies.push(l);
    }
    host.wait_for_players(direct.len(), Duration::from_secs(5)).unwrap();
    assert_eq!(host.players().len(), direct.len());
    let config = GameConfig { input_delay: 2, max_prediction: 8, hash_interval: 30 };
    host.start_game(config).unwrap();
    lobbies.insert(0, host);

    let done = Arc::new(AtomicUsize::new(0));
    let total = direct.len();
    let handles: Vec<_> = lobbies
        .into_iter()
        .enumerate()
        .map(|(i, mut lobby)| {
            let done = done.clone();
            thread::spawn(move || {
                let start = lobby.wait_for_start(Duration::from_secs(5)).unwrap();
                assert_eq!(start.config, config);
                assert_eq!(start.players.len(), total);
                let (transport, mut cfg) = lobby.connect(&start).unwrap();
                let paths: Vec<(u8, PathKind)> = start
                    .players
                    .iter()
                    .filter(|p| p.slot as usize != i)
                    .map(|p| (p.slot, transport.path(p.slot).unwrap()))
                    .collect();
                cfg.disconnect_ticks = 2000;
                // make the network worse on purpose: 10% lost, 12-20 ms late
                let lossy =
                    Lossy::new(transport, 0.10, Duration::from_millis(12), Duration::from_millis(8), 100 + i as u64);
                let session = Session::new(cfg, lossy).unwrap();
                let (hashes, stats) = play(session, INPUT, target, TICK, done, total);
                (paths, hashes, stats)
            })
        })
        .collect();

    let slots: Vec<u8> = (0..total as u8).collect();
    let reference = reference_hashes(&slots, INPUT, 2, target + 2000, 30);
    let mut all_paths = vec![];
    for (i, h) in handles.into_iter().enumerate() {
        let (paths, hashes, stats) = h.join().unwrap();
        assert!(hashes.keys().next_back().unwrap() >= &target);
        for (f, hash) in &hashes {
            assert_eq!(reference.get(f), Some(hash), "player {i} frame {f}");
        }
        assert!(stats.rollbacks > 0, "lossy link should cause rollbacks");
        assert!(stats.hashes_checked > 0);
        all_paths.push(paths);
    }
    all_paths
}

#[test]
fn two_players_direct_udp() {
    let server = MockServer::start();
    let paths = full_game(&server, &[true, true], 600);
    for p in paths {
        assert!(matches!(p[0].1, PathKind::Direct(_)), "expected a direct path, got {:?}", p[0].1);
    }
    assert_eq!(server.relayed(), 0, "direct games shouldn't use the relay");
}

#[test]
fn two_players_relay_only() {
    let server = MockServer::start();
    let paths = full_game(&server, &[false, false], 400);
    for p in paths {
        assert_eq!(p[0].1, PathKind::Relay);
    }
    assert!(server.relayed() > 500);
}

#[test]
fn three_players_mixed_paths() {
    // player 3 can't do direct (pretend strict firewall): the others reach
    // each other directly but use the relay for player 3
    let server = MockServer::start();
    let paths = full_game(&server, &[true, true, false], 450);
    assert!(matches!(paths[0][0], (1, PathKind::Direct(_))));
    assert_eq!(paths[0][1], (2, PathKind::Relay));
    assert!(matches!(paths[1][0], (0, PathKind::Direct(_))));
    assert_eq!(paths[1][1], (2, PathKind::Relay));
    assert_eq!(paths[2], vec![(0, PathKind::Relay), (1, PathKind::Relay)]);
}

fn server_error(r: Result<Lobby, NetError>) -> String {
    match r {
        Err(NetError::Server { code, .. }) => code,
        Err(e) => panic!("expected a server error, got {e}"),
        Ok(_) => panic!("expected an error, got a lobby"),
    }
}

#[test]
fn lobby_errors() {
    let server = MockServer::start();
    let host = Lobby::create(opts(&server, "Samuel", true), &game()).unwrap();

    let other_rom = GameInfo::new("testemu", "1.0", b"a different ROM", INPUT as u8);
    assert_eq!(server_error(Lobby::join(opts(&server, "Bo", true), &other_rom, host.code())), "wrong_game");

    let other_version = GameInfo { version: "2.0".into(), ..game() };
    assert_eq!(server_error(Lobby::join(opts(&server, "Bo", true), &other_version, host.code())), "wrong_version");

    assert_eq!(server_error(Lobby::join(opts(&server, "Bo", true), &game(), "NOPE-0000")), "no_room");

    let guest = Lobby::join(opts(&server, "Bo", true), &game(), host.code()).unwrap();
    assert!(matches!(guest.start_game(GameConfig::default()), Err(NetError::NotHost)));

    host.start_game(GameConfig::default()).unwrap();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(server_error(Lobby::join(opts(&server, "Late", true), &game(), host.code())), "started");
}

#[test]
fn unreachable_server_is_a_clean_error() {
    let o = LobbyOptions { server: "ws://127.0.0.1:1".into(), stun_server: None, ..Default::default() };
    assert!(matches!(Lobby::create(o, &game()), Err(NetError::Connect(_))));
}

#[test]
fn game_fingerprint_is_sha1() {
    // the well-known SHA-1 of "abc"
    assert_eq!(GameInfo::new("x", "1", b"abc", 1).sha1, "a9993e364706816aba3e25717850c26c9cd0d89d");
}
