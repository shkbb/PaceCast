//! Підключення з різних мереж без VPN: STUN + обмін адресами + одночасне пробивання NAT.
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::{diagnostics, wire};

const RENDEZVOUS_HOST: &str = "x96.tail5c3946.ts.net";
const RENDEZVOUS_PORT: u16 = 10000;
const RENDEZVOUS_PATH: &str = "/pacecast";
const STUN_SERVERS: [&str; 3] = [
    "stun.l.google.com:19302",
    "stun1.l.google.com:19302",
    "stun.cloudflare.com:3478",
];
const COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
const HELLO_BODY: &[u8] = b"H";

/// Публічна адреса цього сокета, яку бачить інтернет. Сокет має бути ще не підключений.
pub fn stun(socket: &UdpSocket) -> Option<SocketAddr> {
    let previous = socket.read_timeout().ok().flatten();
    let result = stun_inner(socket);
    let _ = socket.set_read_timeout(previous);
    result
}

fn stun_inner(socket: &UdpSocket) -> Option<SocketAddr> {
    let mut request = [0u8; 20];
    request[1] = 1;
    request[4..8].copy_from_slice(&COOKIE);
    request[8..20].copy_from_slice(&wire::random::<12>().ok()?);
    let mut sent = 0;
    for server in STUN_SERVERS {
        if let Some(address) = server.to_socket_addrs().ok().and_then(|mut a| a.find(SocketAddr::is_ipv4)) {
            sent += socket.send_to(&request, address).is_ok() as u32;
        }
    }
    if sent == 0 {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(900);
    let mut buffer = [0u8; 512];
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        socket.set_read_timeout(Some(left.max(Duration::from_millis(1)))).ok()?;
        let Ok((size, _)) = socket.recv_from(&mut buffer) else { break };
        if let Some(address) = parse_stun(&buffer[..size], &request[8..20]) {
            return Some(address);
        }
    }
    None
}

fn parse_stun(packet: &[u8], transaction: &[u8]) -> Option<SocketAddr> {
    if packet.len() < 20 || packet[..2] != [0x01, 0x01] || packet[4..8] != COOKIE || &packet[8..20] != transaction {
        return None;
    }
    let end = (20 + usize::from(u16::from_be_bytes([packet[2], packet[3]]))).min(packet.len());
    let mut at = 20;
    let mut plain = None;
    while at + 4 <= end {
        let kind = u16::from_be_bytes([packet[at], packet[at + 1]]);
        let size = usize::from(u16::from_be_bytes([packet[at + 2], packet[at + 3]]));
        let value = packet.get(at + 4..at + 4 + size)?;
        if (kind == 0x0020 || kind == 0x0001) && size >= 8 && value[1] == 1 {
            let xor = kind == 0x0020;
            let mut port = u16::from_be_bytes([value[2], value[3]]);
            let mut ip = [value[4], value[5], value[6], value[7]];
            if xor {
                port ^= 0x2112;
                for (byte, key) in ip.iter_mut().zip(COOKIE) {
                    *byte ^= key;
                }
            }
            let address = SocketAddr::from((ip, port));
            if xor {
                return Some(address);
            }
            plain = Some(address);
        }
        at += 4 + size.div_ceil(4) * 4;
    }
    plain
}

fn request(path: &str) -> Option<(u32, String)> {
    crate::update::fetch_text(RENDEZVOUS_HOST, RENDEZVOUS_PORT, &format!("{RENDEZVOUS_PATH}{path}")).ok()
}

/// Фоновий обмін адресами: публікує нашу публічну адресу й шукає адресу співрозмовника.
pub struct Rendezvous {
    pub peer: Arc<Mutex<Option<SocketAddr>>>,
    stop: Arc<AtomicBool>,
}

impl Rendezvous {
    pub fn start(room: String, role: &'static str, public: SocketAddr) -> Self {
        let peer = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        thread::spawn({
            let peer = Arc::clone(&peer);
            let stop = Arc::clone(&stop);
            move || {
                let mut failures = 0;
                let mut last_put = None::<Instant>;
                while !stop.load(Relaxed) && failures < 4 {
                    if last_put.is_none_or(|at| at.elapsed() > Duration::from_secs(2)) {
                        last_put = Some(Instant::now());
                        match request(&format!("/v1/put?room={room}&role={role}&addr={public}")) {
                            Some((200, _)) => failures = 0,
                            _ => failures += 1,
                        }
                    }
                    if let Some((200, body)) = request(&format!("/v1/get?room={room}&role={role}")) {
                        if let Ok(address) = body.trim().parse::<SocketAddr>() {
                            *peer.lock().unwrap() = Some(address);
                        }
                    }
                    thread::sleep(Duration::from_millis(400));
                }
                if failures >= 4 {
                    diagnostics::warn!("nat.rendezvous", "сервіс обміну адресами недоступний");
                }
            }
        });
        Self { peer, stop }
    }

    pub fn peer(&self) -> Option<SocketAddr> {
        *self.peer.lock().unwrap()
    }
}

impl Drop for Rendezvous {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
    }
}

pub fn hello(sealer: &mut wire::Sealer, socket: &UdpSocket, target: SocketAddr) {
    let _ = sealer.send_to(socket, target, &[], HELLO_BODY);
}

/// Стрімер: знаходить шлях до глядача (напряму або через NAT) і повертає підключений сокет.
pub fn connect_peer(
    direct: SocketAddr,
    secret: &wire::Secret,
    id: wire::StreamId,
    running: &dyn Fn() -> bool,
    status: &dyn Fn(String),
) -> Result<UdpSocket> {
    let socket = wire::sender_socket()?;
    status("Шукаю шлях до глядача…".into());
    let public = stun(&socket);
    diagnostics::info!("nat.stun", "streamer public={public:?}");
    let exchange = public.map(|public| Rendezvous::start(wire::room(secret), "s", public));
    let mut sealer = wire::Sealer::new(secret, id, wire::HELLO);
    let mut openers: Vec<(wire::StreamId, wire::Opener)> = Vec::new();
    socket.set_read_timeout(Some(Duration::from_millis(80)))?;
    let started = Instant::now();
    let mut buffer = [0u8; wire::MAX_PACKET + 1];
    while running() && started.elapsed() < Duration::from_secs(12) {
        hello(&mut sealer, &socket, direct);
        let found = exchange.as_ref().and_then(Rendezvous::peer);
        if let Some(address) = found.filter(|address| *address != direct) {
            hello(&mut sealer, &socket, address);
        }
        let Ok((size, source)) = socket.recv_from(&mut buffer) else { continue };
        let packet = &mut buffer[..size];
        let Some(peer_id) = wire::packet_id(packet) else { continue };
        let position = match openers.iter().position(|(known, _)| *known == peer_id) {
            Some(position) => position,
            None => {
                openers.push((peer_id, wire::Opener::new(secret, &peer_id)));
                openers.len() - 1
            }
        };
        if matches!(openers[position].1.open(packet), Some((wire::HELLO, _, _))) {
            diagnostics::info!("nat.connected", "streamer path={source} direct={}", source == direct);
            socket.connect(source)?;
            socket.set_read_timeout(None)?;
            socket.set_nonblocking(true)?;
            return Ok(socket);
        }
    }
    diagnostics::warn!("nat.fallback", "глядач не відповів, відправляю напряму на {direct}");
    socket.connect(direct)?;
    socket.set_read_timeout(None)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// Глядач: публікує адресу, пробиває NAT назустріч стрімеру. Повертає обмін адресами.
pub fn viewer_setup(socket: &UdpSocket, secret: &wire::Secret) -> Option<Rendezvous> {
    let public = stun(socket);
    diagnostics::info!("nat.stun", "viewer public={public:?}");
    public.map(|public| Rendezvous::start(wire::room(secret), "v", public))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xor_mapped_address() {
        let transaction = [9u8; 12];
        let mut packet = vec![0x01, 0x01, 0, 12, 0x21, 0x12, 0xA4, 0x42];
        packet.extend_from_slice(&transaction);
        // 203.0.113.7:40000 у XOR-вигляді
        let port = 40000u16 ^ 0x2112;
        let ip = [203 ^ 0x21, 0 ^ 0x12, 113 ^ 0xA4, 7 ^ 0x42];
        packet.extend_from_slice(&[0, 0x20, 0, 8, 0, 1]);
        packet.extend_from_slice(&port.to_be_bytes());
        packet.extend_from_slice(&ip);
        assert_eq!(parse_stun(&packet, &transaction), Some("203.0.113.7:40000".parse().unwrap()));
        assert_eq!(parse_stun(&packet, &[1; 12]), None);
    }

    #[test]
    fn streamer_finds_viewer_through_hello_handshake() {
        let secret = [5u8; 32];
        let viewer = wire::receiver(0).unwrap();
        let port = viewer.local_addr().unwrap().port();
        let direct = SocketAddr::from(([127, 0, 0, 1], port));
        let stop = Arc::new(AtomicBool::new(false));
        let echo = thread::spawn({
            let stop = Arc::clone(&stop);
            move || {
                let mut sealer = wire::Sealer::new(&secret, [1; 14], wire::HELLO);
                let mut buffer = [0u8; wire::MAX_PACKET + 1];
                while !stop.load(Relaxed) {
                    if let Ok((_, from)) = viewer.recv_from(&mut buffer) {
                        hello(&mut sealer, &viewer, from);
                    }
                }
            }
        });
        let socket = connect_peer(direct, &secret, [2; 14], &|| true, &|_| {}).unwrap();
        assert_eq!(socket.peer_addr().unwrap(), direct);
        stop.store(true, Relaxed);
        echo.join().unwrap();
    }
}