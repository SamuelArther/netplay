//! STUN: "what's my address on the internet?"
//!
//! Your computer only knows its address inside your house (like
//! 192.168.1.20). Your router swaps that for the house's internet address
//! when packets go out. To let a friend reach us directly, we need to know
//! that outside address. So we ask a public STUN server (Cloudflare runs a
//! free one): we send it a tiny "binding request" and it replies "I saw your
//! packet come from 203.0.113.5:54321".
//!
//! Important: we ask using the *same UDP socket* we'll play on, because the
//! router picks the outside port per socket.
//!
//! Format: RFC 5389. A 20-byte header, then "attributes". The address in the
//! reply is XOR-scrambled with a fixed "magic cookie" (so dumb routers that
//! rewrite addresses inside packets don't mess it up).

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

/// Cloudflare's free STUN server.
pub const DEFAULT_SERVER: &str = "stun.cloudflare.com:3478";

const MAGIC_COOKIE: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Build the 20-byte "what's my address?" request.
pub fn binding_request(txid: &[u8; 12]) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    // bytes 2-3: length of attributes = 0
    out[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
    out[8..20].copy_from_slice(txid);
    out
}

/// Read the address out of a STUN reply. `None` if it's not a successful
/// reply to *our* request (`txid` must match).
pub fn parse_binding_response(buf: &[u8], txid: &[u8; 12]) -> Option<SocketAddr> {
    if buf.len() < 20 {
        return None;
    }
    let kind = u16::from_be_bytes([buf[0], buf[1]]);
    let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    let cookie = u32::from_be_bytes(buf[4..8].try_into().unwrap());
    if kind != BINDING_SUCCESS || cookie != MAGIC_COOKIE || &buf[8..20] != txid || buf.len() < 20 + len {
        return None;
    }
    let mut attrs = &buf[20..20 + len];
    let mut plain = None;
    while attrs.len() >= 4 {
        let a_type = u16::from_be_bytes([attrs[0], attrs[1]]);
        let a_len = u16::from_be_bytes([attrs[2], attrs[3]]) as usize;
        let padded = (a_len + 3) & !3; // attributes are padded to 4 bytes
        if attrs.len() < 4 + a_len {
            return None;
        }
        let value = &attrs[4..4 + a_len];
        match a_type {
            ATTR_XOR_MAPPED_ADDRESS => return read_address(value, Some(txid)),
            ATTR_MAPPED_ADDRESS => plain = read_address(value, None),
            _ => {}
        }
        attrs = &attrs[(4 + padded).min(attrs.len())..];
    }
    plain // old servers only send the un-scrambled version
}

/// value = 0, family (1 = IPv4, 2 = IPv6), port (2 bytes), address.
/// If `xor_txid` is given, undo the XOR scrambling.
fn read_address(value: &[u8], xor_txid: Option<&[u8; 12]>) -> Option<SocketAddr> {
    if value.len() < 4 {
        return None;
    }
    let family = value[1];
    let mut port = u16::from_be_bytes([value[2], value[3]]);
    let cookie = MAGIC_COOKIE.to_be_bytes();
    if xor_txid.is_some() {
        port ^= (MAGIC_COOKIE >> 16) as u16;
    }
    let ip = match family {
        1 if value.len() >= 8 => {
            let mut b: [u8; 4] = value[4..8].try_into().unwrap();
            if xor_txid.is_some() {
                for i in 0..4 {
                    b[i] ^= cookie[i];
                }
            }
            IpAddr::V4(Ipv4Addr::from(b))
        }
        2 if value.len() >= 20 => {
            let mut b: [u8; 16] = value[4..20].try_into().unwrap();
            if let Some(txid) = xor_txid {
                let mut key = [0u8; 16];
                key[..4].copy_from_slice(&cookie);
                key[4..].copy_from_slice(txid);
                for i in 0..16 {
                    b[i] ^= key[i];
                }
            }
            IpAddr::V6(Ipv6Addr::from(b))
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

/// Ask `server` (like "stun.cloudflare.com:3478") what our outside address
/// is, using `sock`. Tries a few times within `timeout`. The socket must be
/// in blocking mode; its read timeout is put back afterwards.
pub fn query(sock: &UdpSocket, server: &str, timeout: Duration) -> io::Result<SocketAddr> {
    let want_v4 = sock.local_addr()?.is_ipv4();
    let server_addr = server
        .to_socket_addrs()?
        .find(|a| a.is_ipv4() == want_v4)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "STUN server has no usable address"))?;

    let txid: [u8; 12] = crate::util::random_bytes();
    let request = binding_request(&txid);
    let old_timeout = sock.read_timeout()?;
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 576];
    let result = loop {
        let now = Instant::now();
        if now >= deadline {
            break Err(io::Error::new(io::ErrorKind::TimedOut, "no reply from STUN server"));
        }
        sock.send_to(&request, server_addr)?;
        // wait up to 400 ms for this try, then send again
        let try_until = (now + Duration::from_millis(400)).min(deadline);
        let mut found = None;
        while found.is_none() {
            let left = try_until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            sock.set_read_timeout(Some(left))?;
            match sock.recv_from(&mut buf) {
                Ok((n, from)) if from == server_addr => found = parse_binding_response(&buf[..n], &txid),
                Ok(_) => {} // someone else; ignore
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => break,
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {} // Windows: ICMP noise
                Err(e) => {
                    let _ = sock.set_read_timeout(old_timeout);
                    return Err(e);
                }
            }
        }
        if let Some(addr) = found {
            break Ok(addr);
        }
    };
    sock.set_read_timeout(old_timeout)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const TXID: [u8; 12] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];

    fn reply(attrs: &[u8]) -> Vec<u8> {
        let mut v = BINDING_SUCCESS.to_be_bytes().to_vec();
        v.extend_from_slice(&(attrs.len() as u16).to_be_bytes());
        v.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
        v.extend_from_slice(&TXID);
        v.extend_from_slice(attrs);
        v
    }

    fn xor_v4_attr(ip: [u8; 4], port: u16) -> Vec<u8> {
        let c = MAGIC_COOKIE.to_be_bytes();
        let xport = port ^ 0x2112;
        let mut a = vec![0x00, 0x20, 0, 8, 0, 1];
        a.extend_from_slice(&xport.to_be_bytes());
        a.extend((0..4).map(|i| ip[i] ^ c[i]));
        a
    }

    #[test]
    fn request_layout() {
        let r = binding_request(&TXID);
        assert_eq!(&r[0..4], &[0, 1, 0, 0]);
        assert_eq!(&r[4..8], &[0x21, 0x12, 0xA4, 0x42]);
        assert_eq!(&r[8..], &TXID);
    }

    #[test]
    fn reads_xor_mapped_ipv4() {
        // an unknown attribute first (SOFTWARE, 5 bytes + 3 padding) to test skipping
        let mut attrs = vec![0x80, 0x22, 0, 5, b'h', b'e', b'l', b'l', b'o', 0, 0, 0];
        attrs.extend(xor_v4_attr([203, 0, 113, 5], 54321));
        let addr = parse_binding_response(&reply(&attrs), &TXID).unwrap();
        assert_eq!(addr, "203.0.113.5:54321".parse().unwrap());
    }

    #[test]
    fn reads_xor_mapped_ipv6() {
        let ip: Ipv6Addr = "2001:db8::1234".parse().unwrap();
        let mut key = MAGIC_COOKIE.to_be_bytes().to_vec();
        key.extend_from_slice(&TXID);
        let mut a = vec![0x00, 0x20, 0, 20, 0, 2];
        a.extend_from_slice(&(4000u16 ^ 0x2112).to_be_bytes());
        a.extend(ip.octets().iter().zip(&key).map(|(x, k)| x ^ k));
        let addr = parse_binding_response(&reply(&a), &TXID).unwrap();
        assert_eq!(addr, SocketAddr::new(IpAddr::V6(ip), 4000));
    }

    #[test]
    fn falls_back_to_plain_mapped_address() {
        let attrs = [0x00, 0x01, 0, 8, 0, 1, 0x1F, 0x90, 10, 0, 0, 7];
        assert_eq!(parse_binding_response(&reply(&attrs), &TXID), Some("10.0.0.7:8080".parse().unwrap()));
    }

    #[test]
    fn rejects_wrong_transaction_or_junk() {
        let good = reply(&xor_v4_attr([1, 2, 3, 4], 5));
        assert!(parse_binding_response(&good, &TXID).is_some());
        assert!(parse_binding_response(&good, &[0; 12]).is_none());
        assert!(parse_binding_response(&good[..19], &TXID).is_none());
        let mut truncated_attr = good.clone();
        truncated_attr.truncate(good.len() - 2);
        truncated_attr[3] -= 2;
        assert!(parse_binding_response(&truncated_attr, &TXID).is_none());
        assert!(parse_binding_response(b"NP\x01\x03\x00...................", &TXID).is_none());
    }
}
