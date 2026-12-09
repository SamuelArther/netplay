//! Whole games played over the pretend network, checked against a perfect
//! offline run. If rollback ever gets something wrong, the fingerprints
//! won't match the reference and these fail.

use std::collections::BTreeMap;

use netplay::testing::{CounterGame, reference_hashes, scripted_input};
use netplay::transport::sim::{Conditions, SimEndpoint, SimNet};
use netplay::{Advance, Session, SessionConfig, SessionError, Stats};

const INPUT: usize = 2;

struct Player {
    session: Session<SimEndpoint>,
    emu: CounterGame,
    start_tick: u64,
    slot: u8,
}

fn players(net: &SimNet, slots: &[u8], tweak: impl Fn(&mut SessionConfig)) -> Vec<Player> {
    slots
        .iter()
        .map(|&slot| {
            let mut cfg = SessionConfig::new(slots, slot, INPUT);
            tweak(&mut cfg);
            Player {
                session: Session::new(cfg, net.endpoint(slot)).unwrap(),
                emu: CounterGame::default(),
                start_tick: 0,
                slot,
            }
        })
        .collect()
}

/// Tick everyone (16 ms of fake time per tick) until every player has a
/// final fingerprint at or past `target`. Returns each player's stats.
fn play_until(net: &SimNet, ps: &mut [Player], target: u32) -> Vec<Stats> {
    for tick in 0..20_000u64 {
        net.advance(16);
        for p in ps.iter_mut() {
            if tick < p.start_tick {
                continue;
            }
            let input = scripted_input(p.slot, p.session.current_frame(), INPUT);
            p.session.advance(&mut p.emu, &input).unwrap_or_else(|e| panic!("player {} failed: {e}", p.slot));
        }
        if ps.iter().all(|p| p.session.final_hashes().keys().next_back().is_some_and(|&f| f >= target)) {
            return ps.iter().map(|p| p.session.stats().clone()).collect();
        }
    }
    panic!("game never reached frame {target}");
}

/// Every final fingerprint every player has must equal the perfect run's.
fn check_against_reference(ps: &[Player], slots: &[u8]) {
    let top = ps.iter().map(|p| p.session.current_frame()).max().unwrap() + 1;
    let interval = ps[0].session.config().hash_interval;
    let delay = ps[0].session.config().input_delay;
    let reference: BTreeMap<u32, u64> = reference_hashes(slots, INPUT, delay, top, interval);
    for p in ps {
        assert!(!p.session.final_hashes().is_empty());
        for (f, h) in p.session.final_hashes() {
            assert_eq!(reference.get(f), Some(h), "player {} frame {f} differs from the perfect run", p.slot);
        }
    }
}

#[test]
fn perfect_network_two_players_never_rolls_back() {
    let net = SimNet::new(1, Conditions::new(0.0, 8, 0));
    let mut ps = players(&net, &[0, 1], |_| {});
    let stats = play_until(&net, &mut ps, 600);
    check_against_reference(&ps, &[0, 1]);
    for s in &stats {
        assert_eq!(s.rollbacks, 0, "inputs arrive within the 2-frame delay, nothing to fix");
        assert!(s.hashes_checked >= 9);
    }
}

#[test]
fn laggy_lossy_network_rolls_back_and_stays_in_sync() {
    // 60 ms each way, up to 30 ms jitter (so packets arrive out of order),
    // 10% lost, 5% duplicated
    let net = SimNet::new(7, Conditions::new(0.10, 60, 30).with_duplicates(0.05));
    let mut ps = players(&net, &[0, 1], |_| {});
    let stats = play_until(&net, &mut ps, 1200);
    check_against_reference(&ps, &[0, 1]);
    for (p, s) in ps.iter().zip(&stats) {
        assert!(s.rollbacks > 50, "expected lots of rollbacks, got {}", s.rollbacks);
        assert!(s.max_rollback <= 8, "never more than max_prediction frames");
        assert!(s.hashes_checked >= 15);
        // every replayed frame really was re-run by the emulator
        assert_eq!(p.emu.replayed, s.replayed_frames);
        assert_eq!(p.emu.shown, s.frames as u64);
    }
}

#[test]
fn four_players_bad_network() {
    let net = SimNet::new(99, Conditions::new(0.15, 40, 40).with_duplicates(0.02));
    let mut ps = players(&net, &[0, 1, 2, 3], |_| {});
    let stats = play_until(&net, &mut ps, 900);
    check_against_reference(&ps, &[0, 1, 2, 3]);
    assert!(stats.iter().all(|s| s.rollbacks > 0));
}

#[test]
fn players_with_a_gap_in_slots() {
    // someone in slot 1 left the lobby before the start: slots 0, 2, 3 play
    let net = SimNet::new(5, Conditions::new(0.05, 30, 10));
    let mut ps = players(&net, &[0, 2, 3], |_| {});
    play_until(&net, &mut ps, 600);
    check_against_reference(&ps, &[0, 2, 3]);
}

#[test]
fn terrible_network_still_correct() {
    let net = SimNet::new(1234, Conditions::new(0.35, 100, 80).with_duplicates(0.10));
    let mut ps = players(&net, &[0, 1], |_| {});
    let stats = play_until(&net, &mut ps, 600);
    check_against_reference(&ps, &[0, 1]);
    assert!(stats.iter().all(|s| s.peer_waits > 0), "should have had to wait sometimes");
}

#[test]
fn one_sided_lag() {
    // 0 -> 1 is fine, 1 -> 0 is awful
    let net = SimNet::new(3, Conditions::new(0.0, 5, 0));
    net.set_link(1, 0, Conditions::new(0.3, 120, 40));
    let mut ps = players(&net, &[0, 1], |_| {});
    play_until(&net, &mut ps, 600);
    check_against_reference(&ps, &[0, 1]);
}

#[test]
fn zero_input_delay_and_other_settings() {
    let net = SimNet::new(11, Conditions::new(0.05, 30, 20));
    let mut ps = players(&net, &[0, 1], |c| {
        c.input_delay = 0;
        c.max_prediction = 4;
        c.hash_interval = 17;
    });
    let stats = play_until(&net, &mut ps, 17 * 30);
    check_against_reference(&ps, &[0, 1]);
    assert!(stats.iter().all(|s| s.max_rollback <= 4));
}

#[test]
fn late_starter_catches_up_and_time_sync_kicks_in() {
    let net = SimNet::new(8, Conditions::new(0.0, 20, 5));
    let mut ps = players(&net, &[0, 1], |_| {});
    ps[1].start_tick = 40; // player 2's emulator took longer to boot
    let stats = play_until(&net, &mut ps, 900);
    check_against_reference(&ps, &[0, 1]);
    assert!(stats[0].peer_waits > 0, "player 1 had to wait at the start");
    // after the start both should be running level: the gap in frames is small
    let gap = ps[0].session.current_frame() as i64 - ps[1].session.current_frame() as i64;
    assert!(gap.abs() <= 4, "frame gap {gap} should be tiny once synced");
}

#[test]
fn time_sync_evens_out_a_faster_player() {
    // player 0 ticks twice as often for a while (like a PC running fast);
    // without time sync it would sit at max_prediction the whole time
    let net = SimNet::new(21, Conditions::new(0.0, 30, 0));
    let mut ps = players(&net, &[0, 1], |_| {});
    for tick in 0..2000u64 {
        net.advance(8);
        let p = &mut ps[0];
        let i = scripted_input(0, p.session.current_frame(), INPUT);
        p.session.advance(&mut p.emu, &i).unwrap();
        if tick % 2 == 0 {
            let p = &mut ps[1];
            let i = scripted_input(1, p.session.current_frame(), INPUT);
            p.session.advance(&mut p.emu, &i).unwrap();
        }
    }
    assert!(ps[0].session.stats().sync_waits > 0 || ps[0].session.stats().peer_waits > 0);
    check_against_reference(&ps, &[0, 1]);
}

#[test]
fn desync_is_caught_by_everyone() {
    let net = SimNet::new(2, Conditions::new(0.05, 30, 10));
    let mut ps = players(&net, &[0, 1], |_| {});
    ps[1].emu.bug_at = Some(100); // player 2's emulator glitches on frame 100
    let mut errors: Vec<Option<SessionError>> = vec![None, None];
    for _ in 0..3000 {
        net.advance(16);
        for (i, p) in ps.iter_mut().enumerate() {
            if errors[i].is_some() {
                continue;
            }
            let input = scripted_input(p.slot, p.session.current_frame(), INPUT);
            if let Err(e) = p.session.advance(&mut p.emu, &input) {
                errors[i] = Some(e);
            }
        }
        if errors.iter().all(|e| e.is_some()) {
            break;
        }
    }
    for (i, e) in errors.iter().enumerate() {
        match e {
            Some(SessionError::Desync { frame, local, remote, slot }) => {
                assert_eq!(*frame, 120, "first checking frame after the glitch");
                assert_ne!(local, remote);
                assert_eq!(*slot as usize, 1 - i);
            }
            other => panic!("player {i} expected a desync, got {other:?}"),
        }
    }
    // once stopped, it stays stopped
    let p = &mut ps[0];
    assert!(p.session.advance(&mut p.emu, &[0, 0]).is_err());
}

#[test]
fn disconnect_is_noticed() {
    let net = SimNet::new(4, Conditions::new(0.0, 10, 0));
    let mut ps = players(&net, &[0, 1], |c| c.disconnect_ticks = 120);
    let mut result = None;
    for tick in 0..2000 {
        net.advance(16);
        for p in ps.iter_mut() {
            if p.slot == 1 && tick > 300 {
                continue; // player 2's internet dies
            }
            let input = scripted_input(p.slot, p.session.current_frame(), INPUT);
            if let Err(e) = p.session.advance(&mut p.emu, &input) {
                result = Some((tick, e));
            }
        }
        if result.is_some() {
            break;
        }
    }
    let (tick, e) = result.expect("should have noticed");
    assert_eq!(e, SessionError::Disconnected { slot: 1 });
    assert!((420..=425).contains(&tick), "noticed at tick {tick}");
}

#[test]
fn quitting_tells_the_others() {
    let net = SimNet::new(6, Conditions::new(0.0, 10, 0));
    let mut ps = players(&net, &[0, 1], |_| {});
    for _ in 0..100 {
        net.advance(16);
        for p in ps.iter_mut() {
            let input = scripted_input(p.slot, p.session.current_frame(), INPUT);
            p.session.advance(&mut p.emu, &input).unwrap();
        }
    }
    ps[1].session.quit();
    net.advance(16);
    let p = &mut ps[0];
    assert_eq!(p.session.advance(&mut p.emu, &[0, 0]), Err(SessionError::PeerQuit { slot: 1 }));
}

#[test]
fn garbage_packets_are_ignored() {
    use netplay::Transport;
    let net = SimNet::new(9, Conditions::new(0.0, 10, 0));
    let mut ps = players(&net, &[0, 1], |_| {});
    let mut evil = net.endpoint(1);
    for tick in 0..400 {
        net.advance(16);
        if tick % 3 == 0 {
            evil.send(0, b"NP\x01\x03\x01garbage");
            evil.send(0, &[0xFF; 40]);
        }
        for p in ps.iter_mut() {
            let input = scripted_input(p.slot, p.session.current_frame(), INPUT);
            p.session.advance(&mut p.emu, &input).unwrap();
        }
    }
    assert!(ps[0].session.stats().bad_packets > 100);
    check_against_reference(&ps, &[0, 1]);
}

#[test]
fn rollback_shows_each_frame_exactly_once() {
    // whatever happens, the player sees frames 0, 1, 2, ... in order, once each
    let net = SimNet::new(17, Conditions::new(0.2, 50, 50));
    let mut ps = players(&net, &[0, 1], |_| {});
    let mut seen = vec![Vec::new(), Vec::new()];
    for _ in 0..1500 {
        net.advance(16);
        for (i, p) in ps.iter_mut().enumerate() {
            let input = scripted_input(p.slot, p.session.current_frame(), INPUT);
            if let Advance::Ran { frame, .. } = p.session.advance(&mut p.emu, &input).unwrap() {
                seen[i].push(frame);
            }
        }
    }
    for s in &seen {
        assert!(s.len() > 500);
        assert!(s.iter().enumerate().all(|(i, &f)| f == i as u32));
    }
}
