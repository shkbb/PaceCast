//! Прямий захист від втрат: XOR-парність на групу відеопакетів та впорядкування.
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const GROUP: usize = 4;
const HEAD: usize = 11;
const HISTORY: u64 = 32;
const JUMP: u64 = 4096;
/// Скільки чекати на відновлення, перш ніж пропустити втрачений пакет.
const DEADLINE: Duration = Duration::from_millis(6);

pub struct Encoder {
    first: u64,
    count: u8,
    len_xor: u16,
    xor: Vec<u8>,
}

impl Encoder {
    pub fn new() -> Self {
        Self { first: 0, count: 0, len_xor: 0, xor: Vec::new() }
    }

    pub fn add(&mut self, counter: u64, parts: &[&[u8]]) -> Option<Vec<u8>> {
        if self.count > 0 && counter != self.first + u64::from(self.count) {
            self.count = 0;
        }
        if self.count == 0 {
            self.first = counter;
            self.len_xor = 0;
            self.xor.clear();
        }
        let mut pos = 0;
        for part in parts {
            if self.xor.len() < pos + part.len() {
                self.xor.resize(pos + part.len(), 0);
            }
            for (d, s) in self.xor[pos..].iter_mut().zip(*part) {
                *d ^= *s;
            }
            pos += part.len();
        }
        self.len_xor ^= pos as u16;
        self.count += 1;
        if usize::from(self.count) == GROUP { self.flush() } else { None }
    }

    pub fn flush(&mut self) -> Option<Vec<u8>> {
        if self.count == 0 {
            return None;
        }
        let mut out = Vec::with_capacity(HEAD + self.xor.len());
        out.extend_from_slice(&self.first.to_be_bytes());
        out.push(self.count);
        out.extend_from_slice(&self.len_xor.to_be_bytes());
        out.extend_from_slice(&self.xor);
        self.count = 0;
        Some(out)
    }
}

pub struct Reassembler {
    next: Option<u64>,
    store: BTreeMap<u64, Vec<u8>>,
    gap: Option<Instant>,
    recovered: u64,
    lost: u64,
    late: u64,
}

impl Reassembler {
    pub fn new() -> Self {
        Self { next: None, store: BTreeMap::new(), gap: None, recovered: 0, lost: 0, late: 0 }
    }

    /// (відновлено, втрачено, запізнілих) від останнього виклику.
    pub fn take_counts(&mut self) -> (u64, u64, u64) {
        let r = (self.recovered, self.lost, self.late);
        self.recovered = 0;
        self.lost = 0;
        self.late = 0;
        r
    }

    pub fn push(&mut self, counter: u64, body: &[u8], out: &mut Vec<Vec<u8>>) {
        let next = *self.next.get_or_insert(counter);
        if counter > next + JUMP || counter + JUMP < next {
            self.store.clear();
            self.next = Some(counter);
        }
        if counter < self.next.unwrap() {
            self.late += 1;
            return;
        }
        self.store.entry(counter).or_insert_with(|| body.to_vec());
        self.advance(out);
    }

    pub fn parity(&mut self, payload: &[u8], out: &mut Vec<Vec<u8>>) {
        if payload.len() < HEAD || self.next.is_none() {
            return;
        }
        let first = u64::from_be_bytes(payload[..8].try_into().unwrap());
        let count = u64::from(payload[8]);
        let mut len = u16::from_be_bytes([payload[9], payload[10]]);
        if count == 0 || count > GROUP as u64 {
            return;
        }
        let mut buffer = payload[HEAD..].to_vec();
        let mut missing = None;
        for c in first..first + count {
            match self.store.get(&c) {
                Some(body) => {
                    len ^= body.len() as u16;
                    for (d, s) in buffer.iter_mut().zip(body) {
                        *d ^= *s;
                    }
                }
                None if missing.is_none() => missing = Some(c),
                None => return,
            }
        }
        let Some(missing) = missing else { return };
        if missing < self.next.unwrap() || usize::from(len) > buffer.len() {
            return;
        }
        buffer.truncate(usize::from(len));
        self.store.insert(missing, buffer);
        self.recovered += 1;
        self.advance(out);
    }

    pub fn tick(&mut self, out: &mut Vec<Vec<u8>>) {
        let Some(since) = self.gap else { return };
        if since.elapsed() < DEADLINE {
            return;
        }
        let next = self.next.unwrap();
        if let Some((&k, _)) = self.store.range(next..).next() {
            self.lost += k - next;
            self.next = Some(k);
        }
        self.advance(out);
    }

    fn advance(&mut self, out: &mut Vec<Vec<u8>>) {
        let mut next = self.next.unwrap();
        while let Some(body) = self.store.get(&next) {
            out.push(body.clone());
            next += 1;
            self.gap = None;
        }
        self.next = Some(next);
        if self.store.range(next..).next().is_some() {
            self.gap.get_or_insert_with(Instant::now);
        } else {
            self.gap = None;
        }
        let floor = next.saturating_sub(HISTORY);
        self.store = self.store.split_off(&floor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bodies(n: usize) -> Vec<Vec<u8>> {
        (0..n).map(|i| (0..(1136 - (i % 3) * 40)).map(|j| (i * 7 + j) as u8).collect()).collect()
    }

    fn run(drop: &[usize], total: usize) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let data = bodies(total);
        let mut encoder = Encoder::new();
        let mut reasm = Reassembler::new();
        let mut out = Vec::new();
        let mut parities = Vec::new();
        for (i, body) in data.iter().enumerate() {
            let counter = i as u64 + 1;
            if let Some(p) = encoder.add(counter, &[&body[..8], &body[8..]]) {
                parities.push((i, p));
            }
            if !drop.contains(&i) {
                reasm.push(counter, body, &mut out);
            }
            for (at, p) in &parities {
                if *at == i {
                    reasm.parity(p, &mut out);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
        reasm.tick(&mut out);
        (data, out)
    }

    #[test]
    fn one_loss_per_group_is_recovered_in_order() {
        let (data, out) = run(&[1, 6, 10], 12);
        assert_eq!(out, data);
    }

    #[test]
    fn burst_loss_is_skipped_without_stalling() {
        let (data, out) = run(&[4, 5, 6], 16);
        let expected: Vec<_> = data.iter().enumerate().filter(|(i, _)| ![4, 5, 6].contains(i)).map(|(_, b)| b.clone()).collect();
        assert_eq!(out, expected);
    }

    #[test]
    fn reordered_packets_are_accepted_by_the_replay_window() {
        let secret = [3; 32];
        let id = [9; 14];
        let sink = crate::wire::receiver(0).unwrap();
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], sink.local_addr().unwrap().port()));
        let socket = crate::wire::sender(address).unwrap();
        let mut sealer = crate::wire::Sealer::new(&secret, id, crate::wire::VIDEO);
        let mut packets = Vec::new();
        for _ in 0..3 {
            sealer.send(&socket, b"", b"x").unwrap();
            let mut buf = [0; crate::wire::MAX_PACKET];
            let n = sink.recv(&mut buf).unwrap();
            packets.push(buf[..n].to_vec());
        }
        let mut opener = crate::wire::Opener::new(&secret, &id);
        assert!(opener.open(&mut packets[2].clone()).is_some());
        assert!(opener.open(&mut packets[0].clone()).is_some());
        assert!(opener.open(&mut packets[1].clone()).is_some());
        assert!(opener.open(&mut packets[1].clone()).is_none());
    }
}