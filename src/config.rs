// SPDX-License-Identifier: MIT OR Apache-2.0

//! Configuration. Everything comes from environment variables so the
//! container is configured entirely by the Unraid template (or `docker run -e`).

use std::net::IpAddr;
use std::time::Duration;

use serde::Serialize;

pub const DEFAULT_PORT: u16 = 7717;

/// A single host probed every round.
#[derive(Debug, Clone, Serialize)]
pub struct Target {
    pub id: i64,
    pub address: String,
    pub label: String,
    pub family: u8, // 4 or 6
    #[serde(skip)]
    pub ip: IpAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Icmp,
    Dns,
}

impl std::fmt::Display for Method {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Method::Icmp => "icmp",
            Method::Dns => "dns",
        })
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
    pub data_dir: String,
    pub interval: Duration,
    pub timeout: Duration,
    pub method: Method,
    pub targets: Vec<Target>,
    pub up_threshold: usize,
    pub raw_retention: Duration,
    /// Zero = keep forever.
    pub history_retention: Duration,
    pub puid: u32,
    pub pgid: u32,
}

const DAY: u64 = 86_400;

fn known_label(addr: &str) -> Option<&'static str> {
    Some(match addr {
        "1.1.1.1" | "1.0.0.1" | "2606:4700:4700::1111" | "2606:4700:4700::1001" => "Cloudflare",
        "8.8.8.8" | "8.8.4.4" | "2001:4860:4860::8888" | "2001:4860:4860::8844" => "Google",
        "9.9.9.9" | "149.112.112.112" | "2620:fe::fe" | "2620:fe::9" => "Quad9",
        "208.67.222.222" | "208.67.220.220" | "2620:119:35::35" | "2620:119:53::53" => "OpenDNS",
        _ => return None,
    })
}

/// Reads configuration through `get` (normally `std::env::var`), which
/// keeps parsing testable without touching the process environment.
pub fn load(get: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
    // Most settings treat an empty value as "use the default"...
    let var = |k: &str| {
        get(k)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    // ...but an empty target list is honoured: it disables that family.
    let list = |k: &str, def: &str| match get(k) {
        None => def.to_string(),
        Some(v)
            if v.trim().eq_ignore_ascii_case("none") || v.trim().eq_ignore_ascii_case("off") =>
        {
            String::new()
        }
        Some(v) => v,
    };
    let int = |k: &str, def: i64| -> Result<i64, String> {
        var(k).map_or(Ok(def), |v| {
            v.parse()
                .map_err(|_| format!("{k}: {v:?} is not a whole number"))
        })
    };
    let dur = |k: &str, def: Duration| -> Result<Duration, String> {
        var(k).map_or(Ok(def), |v| {
            parse_duration(&v).ok_or_else(|| {
                format!("{k}: {v:?} is not a duration (use seconds, e.g. 5, or 500ms / 1m)")
            })
        })
    };

    let port = int("PORT", DEFAULT_PORT as i64)?;
    let port = u16::try_from(port)
        .ok()
        .filter(|p| *p > 0)
        .ok_or(format!("PORT {port} out of range"))?;

    let interval = dur("CHECK_INTERVAL", Duration::from_secs(5))?;
    if interval < Duration::from_secs(1) || interval > Duration::from_secs(3600) {
        return Err(format!(
            "CHECK_INTERVAL must be between 1s and 1h (got {interval:?})"
        ));
    }
    // A probe must finish before the next round starts.
    let timeout = dur("CHECK_TIMEOUT", Duration::from_secs(2))?.min(interval * 9 / 10);
    if timeout < Duration::from_millis(100) {
        return Err(format!("CHECK_TIMEOUT too small ({timeout:?})"));
    }

    let method = match var("CHECK_METHOD")
        .unwrap_or_else(|| "icmp".into())
        .to_ascii_lowercase()
        .as_str()
    {
        "icmp" => Method::Icmp,
        "dns" => Method::Dns,
        m => return Err(format!("CHECK_METHOD must be icmp or dns (got {m:?})")),
    };

    let v4 = parse_targets(&list("TARGETS_IPV4", "1.1.1.1,8.8.8.8,9.9.9.9"))
        .map_err(|e| format!("TARGETS_IPV4: {e}"))?;
    let v6 = parse_targets(&list(
        "TARGETS_IPV6",
        "2606:4700:4700::1111,2001:4860:4860::8888,2620:fe::fe",
    ))
    .map_err(|e| format!("TARGETS_IPV6: {e}"))?;
    let mut targets: Vec<Target> = Vec::new();
    for t in v4.into_iter().chain(v6) {
        if !targets.iter().any(|x| x.address == t.address) {
            targets.push(t);
        }
    }
    if targets.is_empty() {
        return Err("no targets configured (set TARGETS_IPV4 and/or TARGETS_IPV6)".into());
    }

    let up_threshold = int("UP_THRESHOLD", 1)?.clamp(1, targets.len() as i64) as usize;
    let raw_days = int("RAW_RETENTION_DAYS", 7)?.max(1) as u64;
    let mut hist_days = int("HISTORY_RETENTION_DAYS", 0)?.max(0) as u64;
    if hist_days > 0 && hist_days < raw_days {
        hist_days = raw_days;
    }
    let id = |k: &str, def: i64| -> Result<u32, String> {
        u32::try_from(int(k, def)?).map_err(|_| format!("{k} out of range"))
    };

    Ok(Config {
        port,
        data_dir: var("DATA_DIR").unwrap_or_else(|| "/data".into()),
        interval,
        timeout,
        method,
        targets,
        up_threshold,
        raw_retention: Duration::from_secs(raw_days * DAY),
        history_retention: Duration::from_secs(hist_days * DAY),
        puid: id("PUID", 99)?,
        pgid: id("PGID", 100)?,
    })
}

/// Plain seconds ("5", "0.5") or a number with a unit ("500ms", "10s", "1m", "1h").
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    let (num, mult) = if let Some(n) = s.strip_suffix("ms") {
        (n, 0.001)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1.0)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60.0)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600.0)
    } else {
        (s, 1.0)
    };
    let v: f64 = num.trim().parse().ok()?;
    (v.is_finite() && v >= 0.0).then(|| Duration::from_secs_f64(v * mult))
}

/// Comma- or semicolon-separated "address" or "Label=address" entries.
/// Hostnames are rejected: resolving them would need working DNS.
pub fn parse_targets(s: &str) -> Result<Vec<Target>, String> {
    let mut out = Vec::new();
    for f in s
        .split([',', ';', '\n'])
        .map(str::trim)
        .filter(|f| !f.is_empty())
    {
        let (label, addr) = match f.rsplit_once('=') {
            Some((l, a)) => (l.trim(), a.trim()),
            None => ("", f),
        };
        let addr = addr.trim_matches(['[', ']']);
        let ip: IpAddr = addr
            .parse()
            .map_err(|_| format!("{addr:?} is not an IP address (hostnames are not allowed: resolving them needs working DNS)"))?;
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
            v4 => v4,
        };
        let address = ip.to_string();
        let label = if !label.is_empty() {
            label.to_string()
        } else {
            known_label(&address)
                .map(str::to_string)
                .unwrap_or_else(|| address.clone())
        };
        out.push(Target {
            id: 0,
            family: if ip.is_ipv4() { 4 } else { 6 },
            address,
            label,
            ip,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(vars: &[(&str, &str)]) -> Result<Config, String> {
        let m: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        load(|k| m.get(k).cloned())
    }

    #[test]
    fn targets_with_labels() {
        let t = parse_targets("1.1.1.1, Home router=192.168.1.1; [2620:fe::fe]").unwrap();
        assert_eq!(t.len(), 3);
        assert_eq!(t[0].label, "Cloudflare");
        assert_eq!(t[1].label, "Home router");
        assert_eq!((t[2].family, t[2].label.as_str()), (6, "Quad9"));
        assert!(parse_targets("dns.google").is_err());
    }

    #[test]
    fn defaults() {
        let c = cfg(&[]).unwrap();
        assert_eq!(c.port, 7717);
        assert_eq!(c.targets.len(), 6);
        assert_eq!(c.interval, Duration::from_secs(5));
        assert_eq!((c.puid, c.pgid), (99, 100));
    }

    #[test]
    fn empty_ipv6_disables_family() {
        let c = cfg(&[("TARGETS_IPV6", ""), ("TARGETS_IPV4", "1.1.1.1")]).unwrap();
        assert_eq!(c.targets.len(), 1);
    }

    #[test]
    fn timeout_capped_by_interval() {
        let c = cfg(&[("CHECK_INTERVAL", "1"), ("CHECK_TIMEOUT", "5")]).unwrap();
        assert_eq!(c.timeout, Duration::from_millis(900));
        assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("1m"), Some(Duration::from_secs(60)));
        assert!(cfg(&[("CHECK_INTERVAL", "0.5")]).is_err());
    }
}
