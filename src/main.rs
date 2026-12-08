//! Pingwarden: internet uptime monitor.
//
// SPDX-License-Identifier: MIT OR Apache-2.0

mod config;
mod monitor;
mod probe;
mod server;
mod store;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use config::{Config, Method};
use monitor::Monitor;
use probe::{IcmpProber, Prober};
use store::Store;

pub const VERSION: &str = match option_env!("PINGWARDEN_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn main() {
    let level = match std::env::var("LOG_LEVEL")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "debug" => tracing::Level::DEBUG,
        "warn" => tracing::Level::WARN,
        "error" => tracing::Level::ERROR,
        _ => tracing::Level::INFO,
    };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_target(false)
        .with_ansi(false)
        .init();

    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        std::process::exit(healthcheck());
    }
    if let Err(e) = run() {
        tracing::error!("fatal: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut cfg = config::load(|k| std::env::var(k).ok())?;
    tracing::info!(
        version = VERSION,
        port = cfg.port,
        interval = ?cfg.interval,
        timeout = ?cfg.timeout,
        method = %cfg.method,
        targets = cfg.targets.len(),
        up_threshold = cfg.up_threshold,
        "starting pingwarden"
    );
    std::fs::create_dir_all(&cfg.data_dir).map_err(|e| format!("create data dir: {e}"))?;

    // Privileged setup first (raw sockets may need root), then drop to
    // PUID:PGID so files in appdata belong to the Unraid user (99:100).
    // This all happens before any other thread exists.
    let prober = match cfg.method {
        Method::Dns => Prober::Dns,
        Method::Icmp => {
            let mut fams: Vec<u8> = cfg.targets.iter().map(|t| t.family).collect();
            fams.dedup();
            fams.sort();
            fams.dedup();
            Prober::Icmp(Arc::new(IcmpProber::open(&fams)?))
        }
    };
    let listener = std::net::TcpListener::bind(("0.0.0.0", cfg.port))
        .map_err(|e| format!("listen on port {}: {e}", cfg.port))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    drop_privileges(&cfg)?;
    if let Prober::Icmp(p) = &prober {
        p.start();
    }

    let store = Store::open(Path::new(&cfg.data_dir)).map_err(|e| format!("open database: {e}"))?;
    store
        .sync_targets(&mut cfg.targets)
        .map_err(|e| format!("sync targets: {e}"))?;
    for t in &cfg.targets {
        tracing::info!(label = %t.label, address = %t.address, family = t.family, "target");
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(serve(cfg, Arc::new(store), Arc::new(prober), listener))
}

async fn serve(
    cfg: Config,
    store: Arc<Store>,
    prober: Arc<Prober>,
    listener: std::net::TcpListener,
) -> Result<(), String> {
    let mon = Arc::new(Monitor::new(Arc::new(cfg), store, prober));
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let checker = tokio::spawn(mon.clone().run(stop_rx.clone()));

    let listener = tokio::net::TcpListener::from_std(listener).map_err(|e| e.to_string())?;
    tracing::info!(addr = %listener.local_addr().map_err(|e| e.to_string())?, "web ui listening");
    let http = server::serve(listener, mon, stop_rx);
    tokio::select! {
        _ = http => {}
        _ = shutdown_signal() => {
            tracing::info!("shutting down");
            let _ = stop_tx.send(true);
            let _ = tokio::time::timeout(Duration::from_secs(5), checker).await;
        }
    }
    Ok(())
}

async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

fn drop_privileges(cfg: &Config) -> Result<(), String> {
    // SAFETY: plain libc calls; this runs before any other thread is started.
    if unsafe { libc::geteuid() } != 0 || cfg.puid == 0 {
        return Ok(());
    }
    // Make existing data (e.g. from a run as root) readable by the new user.
    fn chown_tree(p: &Path, uid: u32, gid: u32) {
        let _ = std::os::unix::fs::lchown(p, Some(uid), Some(gid));
        if p.is_dir() && !p.is_symlink() {
            for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
                chown_tree(&e.path(), uid, gid);
            }
        }
    }
    chown_tree(Path::new(&cfg.data_dir), cfg.puid, cfg.pgid);
    let err = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());
    unsafe {
        if libc::setgroups(1, &cfg.pgid) != 0 {
            return Err(err("setgroups"));
        }
        if libc::setgid(cfg.pgid) != 0 {
            return Err(err("setgid"));
        }
        if libc::setuid(cfg.puid) != 0 {
            return Err(err("setuid"));
        }
        if libc::setuid(0) == 0 {
            return Err("failed to drop root privileges".into());
        }
    }
    tracing::info!(uid = cfg.puid, gid = cfg.pgid, "dropped privileges");
    Ok(())
}

/// Used by the Docker HEALTHCHECK (the image has no shell or curl).
fn healthcheck() -> i32 {
    let port = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(config::DEFAULT_PORT);
    let attempt = || -> std::io::Result<bool> {
        let mut s =
            TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(4))?;
        s.set_read_timeout(Some(Duration::from_secs(4)))?;
        s.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
        let mut buf = [0u8; 32];
        let n = s.read(&mut buf)?;
        Ok(buf[..n].starts_with(b"HTTP/1.1 200") || buf[..n].starts_with(b"HTTP/1.0 200"))
    };
    match attempt() {
        Ok(true) => 0,
        Ok(false) => {
            eprintln!("unhealthy");
            1
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}
