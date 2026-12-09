//! netplay: rollback netcode for Samuel's emulators.
//!
//! See README.md for how the pieces fit together.

pub mod lobby;
pub mod packet;
pub mod session;
pub mod signaling;
pub mod stun;
pub mod testing;
pub mod transport;
mod util;

pub use lobby::{GameConfig, GameInfo, Lobby, LobbyEvent, LobbyOptions, NetError, NetTransport, PathKind, StartInfo};
pub use session::{Advance, Emulator, Session, SessionConfig, SessionError, Stats, WaitReason};
pub use transport::Transport;
