use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ring::{aead, hmac, rand};
use socket2::Socket;

pub const DEFAULT_PORT: u16 = 46040;
pub const VIDEO: u8 = 1;
pub const AUDIO: u8 = 2;
pub const FEC: u8 = 3;
pub const HELLO: u8 = 4;
pub const MAX_PAYLOAD: usize = 1150;
pub const MAX_PACKET: usize = 27 + MAX_PAYLOAD + 16;
const MAGIC: &[u8; 4] = b"PCE1";
const HEADER: usize = 27;
pub type Secret = [u8; 32];
pub type StreamId = [u8; 14];

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    rand::SecureRandom::fill(&rand::SystemRandom::new(), &mut bytes)
        .map_err(|_| anyhow!("Windows не зміг згенерувати випадковий ключ"))?;
    Ok(bytes)
}

pub fn invite(address: &str, port: u16, secret: &Secret) -> String {
    let host = if address.contains(':') && !address.starts_with('[') {
        format!("[{address}]")
    } else {
        address.to_owned()
    };
    let base = format!("{host}:{port}/{}", URL_SAFE_NO_PAD.encode(secret));
    match crate::nat::encode_access_tag() {
        Some(tag) => format!("{base}#{tag}"),
        None => base,
    }
}

pub fn parse_invite(value: &str) -> Result<(SocketAddr, Secret)> {
    let trimmed = value.trim();
    let (main, access) = match trimmed.split_once('#') {
        Some((main, tag)) => (main, Some(tag)),
        None => (trimmed, None),
    };
    let (address, encoded) = main
        .rsplit_once('/')
        .context("Вставте повне запрошення")?;
    let key: Secret = URL_SAFE_NO_PAD
        .decode(encoded)
        .ok()
        .and_then(|key| key.try_into().ok())
        .context("Некоректний ключ запрошення")?;
    let endpoint = address
        .to_socket_addrs()
        .context("Некоректна адреса отримувача")?
        .find(SocketAddr::is_ipv4)
        .context("Запрошення має містити адресу IPv4")?;
    if endpoint.ip().is_unspecified() || endpoint.port() == 0 {
        bail!("Вкажіть доступну адресу й порт отримувача");
    }
    // Ключ із запрошення приймається лише вперше: наявний ключ чужий код не перезапише.
    if !crate::nat::has_access() {
        if let Some(tag) = access.filter(|tag| !tag.is_empty()) {
            let _ = crate::nat::import_access_tag(tag);
        }
    }
    Ok((endpoint, key))
}

pub fn default_address() -> String {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| {
            socket.connect("192.0.2.1:80")?;
            socket.local_addr()
        })
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into())
}

pub fn sender_socket() -> io::Result<UdpSocket> {
    UdpSocket::bind("0.0.0.0:0")
}

/// Ідентифікатор кімнати для обміну адресами; ключ шифрування з нього отримати неможливо.
pub fn room(secret: &Secret) -> String {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, secret), b"pacecast-room")
        .as_ref()[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[allow(dead_code)]
pub fn sender(address: SocketAddr) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect(address)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

pub fn receiver(port: u16) -> io::Result<UdpSocket> {
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let socket = Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
    socket.set_recv_buffer_size(192 * 1024)?;
    socket.bind(&addr.into())?;
    let socket: UdpSocket = socket.into();
    socket.set_read_timeout(Some(Duration::from_millis(2)))?;
    Ok(socket)
}

fn traffic_key(secret: &Secret, id: &StreamId) -> aead::LessSafeKey {
    let derived = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, secret), id);
    aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::CHACHA20_POLY1305, derived.as_ref()).unwrap(),
    )
}

fn nonce(lane: u8, counter: u64) -> aead::Nonce {
    let mut bytes = [0; 12];
    bytes[0] = lane;
    bytes[4..].copy_from_slice(&counter.to_be_bytes());
    aead::Nonce::assume_unique_for_key(bytes)
}

pub struct Sealer {
    key: aead::LessSafeKey,
    id: StreamId,
    lane: u8,
    counter: u64,
    packet: Vec<u8>,
}

impl Sealer {
    pub fn new(secret: &Secret, id: StreamId, lane: u8) -> Self {
        Self {
            key: traffic_key(secret, &id),
            id,
            lane,
            counter: 0,
            packet: Vec::with_capacity(MAX_PACKET),
        }
    }

    pub fn next_counter(&self) -> u64 {
        self.counter + 1
    }

    pub fn send(&mut self, socket: &UdpSocket, prefix: &[u8], payload: &[u8]) -> io::Result<()> {
        self.seal(prefix, payload)?;
        socket.send(&self.packet)?;
        Ok(())
    }

    pub fn send_to(&mut self, socket: &UdpSocket, target: SocketAddr, prefix: &[u8], payload: &[u8]) -> io::Result<()> {
        self.seal(prefix, payload)?;
        socket.send_to(&self.packet, target)?;
        Ok(())
    }

    fn seal(&mut self, prefix: &[u8], payload: &[u8]) -> io::Result<()> {
        self.counter += 1;
        self.packet.clear();
        self.packet.extend_from_slice(MAGIC);
        self.packet.extend_from_slice(&self.id);
        self.packet.push(self.lane);
        self.packet.extend_from_slice(&self.counter.to_be_bytes());
        self.packet.extend_from_slice(prefix);
        self.packet.extend_from_slice(payload);
        let (header, body) = self.packet.split_at_mut(HEADER);
        let tag = self
            .key
            .seal_in_place_separate_tag(
                nonce(self.lane, self.counter),
                aead::Aad::from(header),
                body,
            )
            .map_err(|_| io::Error::other("Помилка шифрування"))?;
        self.packet.extend_from_slice(tag.as_ref());
        Ok(())
    }
}

pub fn packet_id(packet: &[u8]) -> Option<StreamId> {
    if !(HEADER + 16..=MAX_PACKET).contains(&packet.len()) || !packet.starts_with(MAGIC) {
        return None;
    }
    packet[4..18].try_into().ok()
}

pub struct Opener {
    key: aead::LessSafeKey,
    windows: [(u64, u64); 4],
}

impl Opener {
    pub fn new(secret: &Secret, id: &StreamId) -> Self {
        Self {
            key: traffic_key(secret, id),
            windows: [(0, 0); 4],
        }
    }

    pub fn open<'a>(&mut self, packet: &'a mut [u8]) -> Option<(u8, u64, &'a [u8])> {
        let (header, body) = packet.split_at_mut(HEADER);
        let lane = header[18];
        let index = match lane {
            VIDEO => 0,
            AUDIO => 1,
            FEC => 2,
            HELLO => 3,
            _ => return None,
        };
        let counter = u64::from_be_bytes(header[19..27].try_into().ok()?);
        let (last, mask) = self.windows[index];
        if counter == 0 {
            return None;
        }
        if counter <= last {
            let back = last - counter;
            if back >= 64 || (mask >> back) & 1 == 1 {
                return None;
            }
        }
        let data = self
            .key
            .open_in_place(nonce(lane, counter), aead::Aad::from(header), body)
            .ok()?;
        self.windows[index] = if counter > last {
            let shift = counter - last;
            let shifted = if shift >= 64 { 0 } else { mask << shift };
            (counter, shifted | 1)
        } else {
            (last, mask | (1 << (last - counter)))
        };
        Some((lane, counter, data))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_datagrams_reject_tampering_replays_and_wrong_keys() {
        let sink = receiver(0).unwrap();
        let address = SocketAddr::from(([127, 0, 0, 1], sink.local_addr().unwrap().port()));
        let socket = sender(address).unwrap();
        let secret = [17; 32];
        let id = [50; 14];
        let (decoded, key) = parse_invite(&invite("127.0.0.1", address.port(), &secret)).unwrap();
        assert_eq!((decoded, key), (address, secret));
        let mut sealer = Sealer::new(&secret, id, VIDEO);
        sealer.send(&socket, b"frame", b"test").unwrap();
        let mut packet = [0; MAX_PACKET];
        let size = sink.recv(&mut packet).unwrap();
        let mut damaged = packet;
        damaged[HEADER] ^= 1;
        let mut opener = Opener::new(&secret, &id);
        assert_eq!(packet_id(&packet[..size]), Some(id));
        assert!(opener.open(&mut damaged[..size]).is_none());
        assert!(Opener::new(&[1; 32], &id)
            .open(&mut packet[..size].to_vec())
            .is_none());
        assert_eq!(
            opener.open(&mut packet[..size].to_vec()),
            Some((VIDEO, 1, &b"frametest"[..]))
        );
        assert!(opener.open(&mut packet[..size]).is_none());
    }
}
