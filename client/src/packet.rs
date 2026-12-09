//! The tiny messages players send each other during a game.
//!
//! Every packet starts with the same 5-byte header:
//!
//! ```text
//!  byte 0-1  "NP"          magic letters, so we can ignore random junk
//!  byte 2    version       bumps if the format ever changes
//!  byte 3    kind          what sort of packet this is (see `Packet`)
//!  byte 4    from          which player slot sent it (0 = host, 1, 2, 3)
//! ```
//!
//! All bigger numbers are "little-endian" (smallest byte first), which is
//! what x86 and ARM computers use natively.

/// Magic letters at the start of every packet.
pub const MAGIC: [u8; 2] = *b"NP";
/// Packet format version. Both sides must match.
pub const VERSION: u8 = 1;
/// Size of the header in bytes.
pub const HEADER_LEN: usize = 5;
/// The most frames of input we cram into one packet. Each packet re-sends
/// every input the other side hasn't confirmed yet (up to this many), so a
/// lost packet doesn't matter: the next one carries the same inputs again.
pub const MAX_FRAMES_PER_PACKET: usize = 32;

const KIND_PUNCH: u8 = 1;
const KIND_PUNCH_ACK: u8 = 2;
const KIND_INPUT: u8 = 3;
const KIND_QUIT: u8 = 4;

/// One packet, already decoded into something friendly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    /// "Can you hear me?" Sent many times while hole punching.
    /// `token` is the secret number the *receiver* told us about,
    /// so they know it's really meant for them.
    Punch { token: u32 },
    /// "Yes, I can hear you!" Reply to a punch. `token` is the receiver's
    /// secret number again.
    PunchAck { token: u32 },
    /// Button presses (plus some bookkeeping). This is 99% of the traffic.
    Input(InputPacket),
    /// "I'm leaving the game now." Polite goodbye.
    Quit,
}

/// The input packet: "here are my buttons for frames start, start+1, ...".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputPacket {
    /// "I have ALL of your inputs for frames before this one." Lets the other
    /// side stop re-sending things we already have.
    pub ack: u32,
    /// The frame the sender is currently on (used to keep both sides in step).
    pub frame: u32,
    /// How many frames the sender thinks it is ahead of us (can be negative).
    pub advantage: i8,
    /// Desync check: the sender's state hash at `hash_frame`
    /// (0 = no hash yet).
    pub hash_frame: u32,
    pub hash: u64,
    /// First frame number in `inputs`.
    pub start: u32,
    /// Bytes per frame of input (e.g. 1 for NES, 2 for SNES).
    pub input_size: u8,
    /// `count * input_size` bytes: the input for start, start+1, ...
    pub inputs: Vec<u8>,
}

impl InputPacket {
    /// How many frames of input are inside.
    pub fn count(&self) -> usize {
        if self.input_size == 0 { 0 } else { self.inputs.len() / self.input_size as usize }
    }

    /// The input bytes for one frame inside this packet (index 0 = `start`).
    pub fn frame_input(&self, i: usize) -> &[u8] {
        let n = self.input_size as usize;
        &self.inputs[i * n..(i + 1) * n]
    }
}

/// Things that can be wrong with a packet we received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PacketError {
    TooShort,
    NotOurs,
    WrongVersion(u8),
    UnknownKind(u8),
    BadLength,
}

impl Packet {
    /// Turn a packet into bytes to send. `from` = our player slot.
    pub fn encode(&self, from: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(32);
        out.extend_from_slice(&MAGIC);
        out.push(VERSION);
        match self {
            Packet::Punch { token } => {
                out.push(KIND_PUNCH);
                out.push(from);
                out.extend_from_slice(&token.to_le_bytes());
            }
            Packet::PunchAck { token } => {
                out.push(KIND_PUNCH_ACK);
                out.push(from);
                out.extend_from_slice(&token.to_le_bytes());
            }
            Packet::Input(p) => {
                out.push(KIND_INPUT);
                out.push(from);
                out.extend_from_slice(&p.ack.to_le_bytes());
                out.extend_from_slice(&p.frame.to_le_bytes());
                out.push(p.advantage as u8);
                out.extend_from_slice(&p.hash_frame.to_le_bytes());
                out.extend_from_slice(&p.hash.to_le_bytes());
                out.extend_from_slice(&p.start.to_le_bytes());
                out.push(p.count() as u8);
                out.push(p.input_size);
                out.extend_from_slice(&p.inputs);
            }
            Packet::Quit => {
                out.push(KIND_QUIT);
                out.push(from);
            }
        }
        out
    }

    /// Turn received bytes back into a packet. Returns (from slot, packet).
    pub fn decode(bytes: &[u8]) -> Result<(u8, Packet), PacketError> {
        if bytes.len() < HEADER_LEN {
            return Err(PacketError::TooShort);
        }
        if bytes[0..2] != MAGIC {
            return Err(PacketError::NotOurs);
        }
        if bytes[2] != VERSION {
            return Err(PacketError::WrongVersion(bytes[2]));
        }
        let kind = bytes[3];
        let from = bytes[4];
        let mut r = Reader { b: &bytes[HEADER_LEN..] };
        let packet = match kind {
            KIND_PUNCH => Packet::Punch { token: r.u32()? },
            KIND_PUNCH_ACK => Packet::PunchAck { token: r.u32()? },
            KIND_INPUT => {
                let ack = r.u32()?;
                let frame = r.u32()?;
                let advantage = r.u8()? as i8;
                let hash_frame = r.u32()?;
                let hash = r.u64()?;
                let start = r.u32()?;
                let count = r.u8()? as usize;
                let input_size = r.u8()?;
                let inputs = r.take(count * input_size as usize)?.to_vec();
                if count > MAX_FRAMES_PER_PACKET || input_size == 0 {
                    return Err(PacketError::BadLength);
                }
                Packet::Input(InputPacket { ack, frame, advantage, hash_frame, hash, start, input_size, inputs })
            }
            KIND_QUIT => Packet::Quit,
            other => return Err(PacketError::UnknownKind(other)),
        };
        if !r.b.is_empty() {
            return Err(PacketError::BadLength); // leftover bytes = something's off
        }
        Ok((from, packet))
    }
}

/// Little helper that reads numbers off the front of a byte slice.
struct Reader<'a> {
    b: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], PacketError> {
        if self.b.len() < n {
            return Err(PacketError::TooShort);
        }
        let (head, rest) = self.b.split_at(n);
        self.b = rest;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8, PacketError> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, PacketError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, PacketError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> InputPacket {
        InputPacket {
            ack: 41,
            frame: 50,
            advantage: -3,
            hash_frame: 0x1234_5678,
            hash: 0xDEAD_BEEF_CAFE_F00D,
            start: 45,
            input_size: 2,
            inputs: vec![1, 0, 2, 0, 3, 0, 0x80, 0x10],
        }
    }

    #[test]
    fn input_packet_round_trips() {
        let p = Packet::Input(sample());
        let bytes = p.encode(2);
        assert_eq!(&bytes[0..5], &[b'N', b'P', VERSION, KIND_INPUT, 2]);
        let (from, back) = Packet::decode(&bytes).unwrap();
        assert_eq!(from, 2);
        assert_eq!(back, p);
    }

    #[test]
    fn input_packet_layout_is_exact() {
        let bytes = Packet::Input(sample()).encode(1);
        // header 5 + ack 4 + frame 4 + adv 1 + hash_frame 4 + hash 8 + start 4 + count 1 + size 1 + 8 input bytes
        assert_eq!(bytes.len(), 5 + 4 + 4 + 1 + 4 + 8 + 4 + 1 + 1 + 8);
        assert_eq!(&bytes[5..9], &41u32.to_le_bytes());
        assert_eq!(bytes[13], (-3i8) as u8);
        assert_eq!(bytes[30], 4); // count = 8 bytes / 2 per frame
        assert_eq!(bytes[31], 2);
    }

    #[test]
    fn frame_input_slices_each_frame() {
        let p = sample();
        assert_eq!(p.count(), 4);
        assert_eq!(p.frame_input(0), &[1, 0]);
        assert_eq!(p.frame_input(3), &[0x80, 0x10]);
    }

    #[test]
    fn small_packets_round_trip() {
        for p in [Packet::Punch { token: 7 }, Packet::PunchAck { token: u32::MAX }, Packet::Quit] {
            let (from, back) = Packet::decode(&p.encode(3)).unwrap();
            assert_eq!((from, back), (3, p));
        }
    }

    #[test]
    fn junk_is_rejected() {
        assert_eq!(Packet::decode(b"NP"), Err(PacketError::TooShort));
        assert_eq!(Packet::decode(b"XX\x01\x01\x00\0\0\0\0"), Err(PacketError::NotOurs));
        assert_eq!(Packet::decode(b"NP\x09\x01\x00\0\0\0\0"), Err(PacketError::WrongVersion(9)));
        assert_eq!(Packet::decode(b"NP\x01\x63\x00"), Err(PacketError::UnknownKind(0x63)));
        // a STUN reply landing on the same socket is not one of ours
        assert_eq!(Packet::decode(&[0x01, 0x01, 0, 0, 0x21, 0x12, 0xA4, 0x42]), Err(PacketError::NotOurs));
    }

    #[test]
    fn cut_off_input_packet_is_rejected() {
        let bytes = Packet::Input(sample()).encode(0);
        for cut in HEADER_LEN..bytes.len() {
            assert!(Packet::decode(&bytes[..cut]).is_err(), "cut at {cut} should fail");
        }
        let mut extra = bytes.clone();
        extra.push(0);
        assert_eq!(Packet::decode(&extra), Err(PacketError::BadLength));
    }
}
