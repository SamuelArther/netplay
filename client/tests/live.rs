//! The real deal: two players on this computer meet through the live
//! matchmaker at netplay.sambonius.net, ask Cloudflare's STUN server for
//! their internet address, punch holes, and play. Then again, forced
//! through the live relay.
//!
//! Skipped (passes with a note) if the server can't be reached at all, so
//! the rest of the suite still works offline. Set NETPLAY_SKIP_LIVE=1 to
//! skip on purpose.

mod common;

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::thread;
use std::time::Duration;

use common::play;
use netplay::lobby::DEFAULT_SERVER;
use netplay::testing::reference_hashes;
use netplay::{GameConfig, GameInfo, Lobby, LobbyOptions, NetError, PathKind, Session};

const INPUT: usize = 2;

fn game() -> GameInfo {
    GameInfo::new("netplay-live-test", "1.0", b"live test pretend ROM", INPUT as u8)
}

fn opts(name: &str, direct: bool) -> LobbyOptions {
    LobbyOptions { name: name.into(), direct, timeout: Duration::from_secs(15), ..Default::default() }
}

/// Make a room on the live server, or `None` if we're offline.
fn create(o: LobbyOptions) -> Option<Lobby> {
    if std::env::var_os("NETPLAY_SKIP_LIVE").is_some() {
        eprintln!("NETPLAY_SKIP_LIVE set: skipping live test");
        return None;
    }
    match Lobby::create(o, &game()) {
        Ok(l) => Some(l),
        Err(NetError::Connect(e)) => {
            eprintln!("can't reach {DEFAULT_SERVER} ({e}): skipping live test");
            None
        }
        Err(e) => panic!("live server answered but failed: {e}"),
    }
}

fn live_game(direct: bool, target: u32) -> Option<Vec<PathKind>> {
    let mut host = create(opts("Samuel", direct))?;
    let guest = Lobby::join(opts("Tester", direct), &game(), host.code()).unwrap();
    eprintln!("room {} host cands {:?} guest cands {:?}", host.code(), host.candidates(), guest.candidates());
    if direct {
        assert!(host.public_addr().is_some(), "STUN should find our internet address");
    }
    host.wait_for_players(2, Duration::from_secs(10)).unwrap();
    let config = GameConfig { input_delay: 2, max_prediction: 8, hash_interval: 30 };
    host.start_game(config).unwrap();

    let done = Arc::new(AtomicUsize::new(0));
    let handles: Vec<_> = [host, guest]
        .into_iter()
        .map(|mut lobby| {
            let done = done.clone();
            thread::spawn(move || {
                let start = lobby.wait_for_start(Duration::from_secs(10)).unwrap();
                let other = 1 - lobby.slot();
                let (transport, cfg) = lobby.connect(&start).unwrap();
                let path = transport.path(other).unwrap();
                let session = Session::new(cfg, transport).unwrap();
                let (hashes, stats) = play(session, INPUT, target, Duration::from_millis(8), done, 2);
                (path, hashes, stats)
            })
        })
        .collect();

    let reference = reference_hashes(&[0, 1], INPUT, 2, target + 3000, 30);
    let mut paths = vec![];
    for h in handles {
        let (path, hashes, stats) = h.join().unwrap();
        eprintln!("path {path:?}: {stats:?}");
        assert!(hashes.keys().next_back().unwrap() >= &target);
        for (f, hash) in &hashes {
            assert_eq!(reference.get(f), Some(hash), "frame {f}");
        }
        assert!(stats.hashes_checked > 0);
        paths.push(path);
    }
    Some(paths)
}

#[test]
fn live_direct_with_stun_and_punching() {
    if let Some(paths) = live_game(true, 300) {
        for p in paths {
            assert!(matches!(p, PathKind::Direct(_)), "same computer should always punch through, got {p:?}");
        }
    }
}

#[test]
fn live_relay() {
    if let Some(paths) = live_game(false, 240) {
        assert_eq!(paths, vec![PathKind::Relay, PathKind::Relay]);
    }
}

#[test]
fn live_wrong_game_is_refused() {
    let Some(host) = create(opts("Samuel", false)) else { return };
    let other = GameInfo::new("netplay-live-test", "1.0", b"some other ROM", INPUT as u8);
    match Lobby::join(opts("Bo", false), &other, host.code()) {
        Err(NetError::Server { code, msg }) => {
            assert_eq!(code, "wrong_game");
            assert!(msg.contains("same ROM"), "{msg}");
        }
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("should have been refused"),
    }
}
