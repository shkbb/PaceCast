//! Підключення з різних мереж без VPN: STUN + обмін адресами + одночасне пробивання NAT.
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::{diagnostics, wire};

const STUN_SERVERS: [&str; 3] = [
    "stun.l.google.com:19302",
    "stun1.l.google.com:19302",
    "stun.cloudflare.com:3478",
];
const COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
const HELLO_BODY: &[u8] = b"H";

/// Неблокуючий STUN-зонд на спільному UDP-сокеті (без затримки старту та без втрати пакетів).
pub struct StunProbe {
    tx: [u8; 12],
    done: bool,
}

impl StunProbe {
    pub fn spawn(socket: &UdpSocket) -> Self {
        let tx = wire::random::<12>().unwrap_or([0x5A; 12]);
        if let Ok(clone) = socket.try_clone() {
            thread::spawn(move || {
                let mut request = [0u8; 20];
                request[1] = 1;
                request[4..8].copy_from_slice(&COOKIE);
                request[8..20].copy_from_slice(&tx);
                for server in STUN_SERVERS {
                    if let Ok(addrs) = server.to_socket_addrs() {
                        for address in addrs.filter(SocketAddr::is_ipv4) {
                            let _ = clone.send_to(&request, address);
                            break;
                        }
                    }
                }
            });
        }
        Self { tx, done: false }
    }

    pub fn is_stun_packet(packet: &[u8]) -> bool {
        packet.len() >= 20 && packet[4..8] == COOKIE
    }

    pub fn inspect(&mut self, packet: &[u8]) -> Option<SocketAddr> {
        if self.done {
            return None;
        }
        let addr = parse_stun(packet, &self.tx)?;
        self.done = true;
        Some(addr)
    }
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

#[derive(Clone)]
struct Endpoint {
    raw: String,
    host: String,
    port: u16,
    prefix: String,
    token: String,
}

fn parse_endpoint(raw: &str, token: String) -> Option<Endpoint> {
    let value = raw.trim().trim_start_matches("https://");
    if value.is_empty() || value.len() > 200 || token.len() > 200 {
        return None;
    }
    let (authority, path) = value.find('/').map_or((value, ""), |at| value.split_at(at));
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().ok()?),
        None => (authority, 443),
    };
    if host.is_empty() || port == 0 || host.contains([' ', '\\', '\r', '\n']) {
        return None;
    }
    let prefix = path.trim_end_matches('/').to_owned();
    let canonical = if port == 443 {
        format!("{host}{prefix}")
    } else {
        format!("{host}:{port}{prefix}")
    };
    Some(Endpoint {
        raw: canonical,
        host: host.to_owned(),
        port,
        prefix,
        token,
    })
}

fn access_file() -> Option<std::path::PathBuf> {
    Some(
        std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("PaceCast")
            .join("access.txt"),
    )
}

fn parse_two_lines(content: &str) -> Option<Endpoint> {
    let mut lines = content.lines().map(str::trim).filter(|line| !line.is_empty());
    let url = lines.next()?;
    let token = lines.next().unwrap_or_default().to_owned();
    parse_endpoint(url, token)
}

fn endpoint_store() -> &'static Mutex<Option<Endpoint>> {
    use std::sync::OnceLock;
    static STORE: OnceLock<Mutex<Option<Endpoint>>> = OnceLock::new();
    STORE.get_or_init(|| {
        let loaded = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("rendezvous.txt")))
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| parse_two_lines(&text))
            .or_else(|| {
                access_file()
                    .and_then(|path| std::fs::read_to_string(path).ok())
                    .and_then(|text| parse_two_lines(&text))
            });
        Mutex::new(loaded)
    })
}

fn endpoint() -> Option<Endpoint> {
    endpoint_store().lock().unwrap().clone()
}

/// Кодує локальний ключ сервісу обміну в хвіст запрошення, щоб друг отримав доступ автоматично.
/// Чи вже збережено ключ доступу до сервісу обміну.
pub fn has_access() -> bool {
    endpoint().is_some()
}

/// Кодує локальний ключ сервісу обміну в хвіст запрошення, щоб друг отримав доступ автоматично.
pub fn encode_access_tag() -> Option<String> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let cfg = endpoint()?;
    Some(URL_SAFE_NO_PAD.encode(format!("{}\n{}", cfg.raw, cfg.token)))
}

/// Імпортує й зберігає ключ сервісу обміну в `%LOCALAPPDATA%\PaceCast\access.txt` (переживає всі автооновлення).
pub fn import_access_tag(encoded: &str) -> Result<()> {
    use anyhow::{anyhow, Context};
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded.trim())
        .context("Некоректний ключ доступу")?;
    let text = String::from_utf8(bytes).context("Некоректний формат ключа доступу")?;
    let cfg = parse_two_lines(&text).ok_or_else(|| anyhow!("Некоректні параметри сервісу обміну"))?;
    if let Some(path) = access_file() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&path, format!("{}\n{}\n", cfg.raw, cfg.token))
            .context("Не вдалося зберегти ключ доступу")?;
    }
    *endpoint_store().lock().unwrap() = Some(cfg);
    Ok(())
}

fn request(path: &str) -> Option<(u32, String)> {
    let cfg = endpoint()?;
    let headers = if cfg.token.is_empty() {
        String::new()
    } else {
        format!("X-PaceCast-Token: {}\r\n", cfg.token)
    };
    crate::update::fetch_text(&cfg.host, cfg.port, &format!("{}{path}", cfg.prefix), &headers).ok()
}

/// Фоновий обмін адресами: публікує нашу публічну адресу й шукає адресу співрозмовника.
pub struct Rendezvous {
    pub peer: Arc<Mutex<Option<SocketAddr>>>,
    stop: Arc<AtomicBool>,
}

impl Rendezvous {
    pub fn start(room: String, role: &'static str, public: SocketAddr) -> Self {
        if endpoint().is_none() {
            return Self { peer: Arc::new(Mutex::new(None)), stop: Arc::new(AtomicBool::new(true)) };
        }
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
    running: &dyn Fn() -> bool,
    status: &dyn Fn(String),
) -> Result<(UdpSocket, &'static str)> {
    let socket = wire::sender_socket()?;
    status("Шукаю шлях до глядача…".into());
    let hello_id: wire::StreamId = wire::random()?;
    let mut sealer = wire::Sealer::new(secret, hello_id, wire::HELLO);
    let mut openers: Vec<(wire::StreamId, wire::Opener)> = Vec::new();
    let mut probe = None::<StunProbe>;
    let mut exchange = None::<Rendezvous>;
    socket.set_read_timeout(Some(Duration::from_millis(25)))?;
    let started = Instant::now();
    let mut last_send = Instant::now() - Duration::from_secs(1);
    let mut buffer = [0u8; wire::MAX_PACKET + 1];
    while running() && started.elapsed() < Duration::from_secs(12) {
        if probe.is_none() && !direct.ip().is_loopback() && started.elapsed() >= Duration::from_millis(25) {
            probe = Some(StunProbe::spawn(&socket));
            socket.set_read_timeout(Some(Duration::from_millis(80)))?;
        }
        if last_send.elapsed() >= Duration::from_millis(80) {
            last_send = Instant::now();
            hello(&mut sealer, &socket, direct);
            let found = exchange.as_ref().and_then(Rendezvous::peer);
            if let Some(address) = found.filter(|address| *address != direct) {
                hello(&mut sealer, &socket, address);
            }
        }
        let Ok((size, source)) = socket.recv_from(&mut buffer) else { continue };
        let packet = &mut buffer[..size];
        if StunProbe::is_stun_packet(packet) {
            if let Some(public) = probe.as_mut().and_then(|p| p.inspect(packet)) {
                diagnostics::info!("nat.stun", "streamer public={public}");
                exchange = Some(Rendezvous::start(wire::room(secret), "s", public));
            }
            continue;
        }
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
            let path = if source == direct {
                "пряме з'єднання"
            } else {
                "пробиття NAT"
            };
            return Ok((socket, path));
        }
    }
    diagnostics::warn!("nat.fallback", "глядач не відповів, відправляю напряму на {direct}");
    socket.connect(direct)?;
    socket.set_read_timeout(None)?;
    socket.set_nonblocking(true)?;
    Ok((socket, "запасний шлях без підтвердження"))
}

/// Перевіряє вхідний HELLO без зміни стану відеопотоку глядача.
pub fn verify_hello(
    packet: &mut [u8],
    secret: &wire::Secret,
    openers: &mut Vec<(wire::StreamId, wire::Opener)>,
) -> bool {
    if packet.get(18).copied() != Some(wire::HELLO) {
        return false;
    }
    let Some(id) = wire::packet_id(packet) else {
        return false;
    };
    let pos = match openers.iter().position(|(known, _)| *known == id) {
        Some(pos) => pos,
        None => {
            if openers.len() >= 16 {
                openers.remove(0);
            }
            openers.push((id, wire::Opener::new(secret, &id)));
            openers.len() - 1
        }
    };
    matches!(openers[pos].1.open(packet), Some((wire::HELLO, _, _)))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_custom_and_obfuscated_endpoints() {
        let cfg = parse_endpoint("https://example.ts.net:10000/pacecast/", "sec".into()).unwrap();
        assert_eq!((cfg.host.as_str(), cfg.port, cfg.prefix.as_str(), cfg.token.as_str()), ("example.ts.net", 10000, "/pacecast", "sec"));
        let cfg2 = parse_endpoint("relay.example.com", String::new()).unwrap();
        assert_eq!((cfg2.host.as_str(), cfg2.port, cfg2.prefix.as_str()), ("relay.example.com", 443, ""));
        assert!(parse_endpoint("", String::new()).is_none());
    }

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
        let (socket, path) = connect_peer(direct, &secret, &|| true, &|_| {}).unwrap();
        assert_eq!(path, "пряме з'єднання");
        assert_eq!(socket.peer_addr().unwrap(), direct);
        stop.store(true, Relaxed);
        echo.join().unwrap();
    }
}