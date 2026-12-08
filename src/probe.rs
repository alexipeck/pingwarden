// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reachability probes: ICMP echo (default) or a DNS query over UDP.

use std::collections::HashMap;
use std::io;
use std::mem::MaybeUninit;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket as StdUdp};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::sync::oneshot;

use crate::config::Target;

#[derive(Debug)]
pub enum ProbeError {
    /// No route for the target's address family (typically: IPv6 not
    /// enabled on the Docker network). The target is skipped for the round
    /// instead of being counted as down.
    NoRoute,
    Timeout,
    Io(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeError::NoRoute => f.write_str("no route for address family"),
            ProbeError::Timeout => f.write_str("timeout"),
            ProbeError::Io(e) => f.write_str(e),
        }
    }
}

/// Asks the kernel for a route without sending anything: connect() on a UDP
/// socket only performs a route lookup.
pub fn has_route(ip: IpAddr) -> bool {
    let bind: SocketAddr = match ip {
        IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    StdUdp::bind(bind).and_then(|s| s.connect((ip, 53))).is_ok()
}

pub enum Prober {
    Icmp(Arc<IcmpProber>),
    Dns,
}

impl Prober {
    pub fn describe(&self) -> &'static str {
        match self {
            Prober::Icmp(_) => "ICMP echo",
            Prober::Dns => "DNS query (UDP/53)",
        }
    }

    pub async fn probe(&self, t: &Target, timeout: Duration) -> Result<Duration, ProbeError> {
        match self {
            Prober::Icmp(p) => p.probe(t, timeout).await,
            Prober::Dns => dns_probe(t.ip, timeout).await,
        }
    }
}

// ------------------------------------------------------------------ ICMP

struct IcmpConn {
    family: u8,
    sock: Socket,
    privileged: bool,
    id: u16,
    state: Mutex<IcmpState>,
}

#[derive(Default)]
struct IcmpState {
    seq: u16,
    waiting: HashMap<u16, (IpAddr, oneshot::Sender<Instant>)>,
}

pub struct IcmpProber {
    conns: HashMap<u8, Arc<IcmpConn>>,
}

impl IcmpProber {
    /// Opens one long-lived socket per address family. Prefers unprivileged
    /// "ping sockets" (Docker enables them inside containers) and falls back
    /// to raw sockets (CAP_NET_RAW, e.g. with host networking). Called before
    /// privileges are dropped; the sockets live for the whole process.
    ///
    /// A family that cannot be opened at all (e.g. IPv6 disabled in the
    /// kernel) is left out and its targets are skipped.
    pub fn open(families: &[u8]) -> Result<Self, String> {
        let mut conns = HashMap::new();
        let mut errs = Vec::new();
        for &fam in families {
            match open_icmp(fam) {
                Ok(c) => {
                    tracing::info!(
                        family = fam,
                        kind = if c.privileged { "raw" } else { "unprivileged" },
                        "icmp socket ready"
                    );
                    conns.insert(fam, Arc::new(c));
                }
                Err(e) => {
                    tracing::warn!(
                        "IPv{fam} unavailable in this container, its targets will be skipped: {e}"
                    );
                    errs.push(e);
                }
            }
        }
        if conns.is_empty() {
            return Err(format!(
                "{} (start the container as root with Docker's default NET_RAW capability, or set CHECK_METHOD=dns)",
                errs.join("; ")
            ));
        }
        Ok(Self { conns })
    }

    /// Starts the reader threads. Done after dropping privileges.
    pub fn start(&self) {
        for c in self.conns.values() {
            let c = Arc::clone(c);
            std::thread::Builder::new()
                .name(format!("icmp{}", c.family))
                .spawn(move || c.read_loop())
                .expect("spawn icmp reader");
        }
    }

    async fn probe(&self, t: &Target, timeout: Duration) -> Result<Duration, ProbeError> {
        let c = self.conns.get(&t.family).ok_or(ProbeError::NoRoute)?;
        let (tx, rx) = oneshot::channel();
        let seq = {
            let mut st = c.state.lock().unwrap();
            st.seq = st.seq.wrapping_add(1);
            let seq = st.seq;
            st.waiting.insert(seq, (t.ip, tx));
            seq
        };
        // Removes the pending entry however this function exits.
        struct Guard<'a>(&'a IcmpConn, u16);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.state.lock().unwrap().waiting.remove(&self.1);
            }
        }
        let _guard = Guard(c, seq);

        let pkt = echo_request(c.family, c.id, seq);
        let start = Instant::now();
        c.sock
            .send_to(&pkt, &SockAddr::from(SocketAddr::new(t.ip, 0)))
            .map_err(|e| ProbeError::Io(e.to_string()))?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(at)) => Ok(at.saturating_duration_since(start)),
            _ => Err(ProbeError::Timeout),
        }
    }
}

fn open_icmp(fam: u8) -> Result<IcmpConn, String> {
    let (domain, proto) = if fam == 4 {
        (Domain::IPV4, Protocol::ICMPV4)
    } else {
        (Domain::IPV6, Protocol::ICMPV6)
    };
    let mut errs = Vec::new();
    for (ty, privileged) in [(Type::DGRAM, false), (Type::RAW, true)] {
        match Socket::new(domain, ty, Some(proto)) {
            Ok(sock) => {
                return Ok(IcmpConn {
                    family: fam,
                    sock,
                    privileged,
                    id: fastrand::u16(..),
                    state: Mutex::default(),
                });
            }
            Err(e) => errs.push(format!(
                "{} socket: {e}",
                if privileged { "raw" } else { "ping" }
            )),
        }
    }
    Err(format!(
        "cannot open an ICMP socket for IPv{fam}: {}",
        errs.join(", ")
    ))
}

fn echo_request(fam: u8, id: u16, seq: u16) -> Vec<u8> {
    let mut p = vec![if fam == 4 { 8 } else { 128 }, 0, 0, 0];
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(b"pingwarden-probe!");
    if fam == 4 {
        // ICMPv6 checksums are computed by the kernel (they need the IPv6
        // pseudo-header); ICMPv4 checksums are ours to fill in.
        let ck = checksum(&p);
        p[2..4].copy_from_slice(&ck.to_be_bytes());
    }
    p
}

fn checksum(b: &[u8]) -> u16 {
    let mut sum: u32 = b
        .chunks(2)
        .map(|c| u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

impl IcmpConn {
    fn read_loop(&self) {
        let mut buf = [MaybeUninit::<u8>::uninit(); 1500];
        loop {
            let (n, from) = match self.sock.recv_from(&mut buf) {
                Ok(v) => v,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    tracing::warn!(family = self.family, "icmp read failed: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            let now = Instant::now();
            // SAFETY: recv_from initialised the first n bytes.
            let data: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), n) };
            // Raw IPv4 sockets deliver the IP header too.
            let msg = if self.privileged && self.family == 4 {
                let ihl = usize::from(data.first().map_or(0, |b| b & 0x0f)) * 4;
                data.get(ihl..).unwrap_or_default()
            } else {
                data
            };
            if msg.len() < 8 || msg[0] != if self.family == 4 { 0 } else { 129 } {
                continue; // not an echo reply
            }
            let id = u16::from_be_bytes([msg[4], msg[5]]);
            let seq = u16::from_be_bytes([msg[6], msg[7]]);
            // With ping sockets the kernel rewrites the ID and only delivers
            // our own replies; with raw sockets we see everything.
            if self.privileged && id != self.id {
                continue;
            }
            let Some(peer) = from.as_socket().map(|a| a.ip()) else {
                continue;
            };
            let mut st = self.state.lock().unwrap();
            if st.waiting.get(&seq).is_some_and(|(ip, _)| *ip == peer) {
                if let Some((_, tx)) = st.waiting.remove(&seq) {
                    let _ = tx.send(now);
                }
            }
        }
    }
}

// ------------------------------------------------------------------- DNS

/// Sends a minimal recursive query ("." NS). Any response with the right ID,
/// whatever its RCODE, proves the resolver is reachable. Useful where ICMP
/// is filtered or rate limited.
async fn dns_probe(ip: IpAddr, timeout: Duration) -> Result<Duration, ProbeError> {
    let bind: SocketAddr = if ip.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let io = |e: io::Error| ProbeError::Io(e.to_string());
    let sock = tokio::net::UdpSocket::bind(bind).await.map_err(io)?;
    sock.connect((ip, 53)).await.map_err(io)?;
    let id = fastrand::u16(..).to_be_bytes();
    let q = [
        id[0], id[1], 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0, 0x00, 0x00, 0x02, 0x00, 0x01,
    ];
    let start = Instant::now();
    sock.send(&q).await.map_err(io)?;
    let wait = async {
        let mut buf = [0u8; 1500];
        loop {
            let n = sock.recv(&mut buf).await?;
            if n >= 12 && buf[..2] == id && buf[2] & 0x80 != 0 {
                return Ok::<_, io::Error>(start.elapsed());
            }
        }
    };
    match tokio::time::timeout(timeout, wait).await {
        Ok(r) => r.map_err(io),
        Err(_) => Err(ProbeError::Timeout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icmp_checksum_verifies() {
        let p = echo_request(4, 0x1234, 7);
        assert_eq!(
            checksum(&p),
            0,
            "a packet including its checksum must sum to zero"
        );
    }
}
