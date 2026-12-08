// SPDX-License-Identifier: MIT OR Apache-2.0

//! The check loop: one round per interval, aligned to the wall clock.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::Serialize;
use tokio::task::JoinSet;

use crate::config::Config;
use crate::now_ms;
use crate::probe::{has_route, ProbeError, Prober};
use crate::store::{Round, Sample, Store, DEGRADED, DOWN, UP};

#[derive(Clone, Serialize)]
pub struct TargetResult {
    pub id: i64,
    pub ok: bool,
    /// No route for the family: not counted.
    pub skipped: bool,
    pub rtt: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveStatus {
    /// Timestamp of the last round (0 = none yet).
    pub round: i64,
    pub status: &'static str,
    /// When the current status began.
    pub since: i64,
    pub since_known: bool,
    pub ok: i64,
    pub total: i64,
    pub targets: Vec<TargetResult>,
    pub started_at: i64,
    pub family: serde_json::Value,
}

pub struct Monitor {
    pub cfg: Arc<Config>,
    pub store: Arc<Store>,
    pub prober: Arc<Prober>,
    /// Unix ms of the last loop iteration, for /healthz.
    pub heartbeat: AtomicI64,
    live: RwLock<LiveStatus>,
}

fn status_name(s: u8) -> &'static str {
    match s {
        UP => "up",
        DEGRADED => "degraded",
        _ => "down",
    }
}

impl Monitor {
    pub fn new(cfg: Arc<Config>, store: Arc<Store>, prober: Arc<Prober>) -> Self {
        let now = now_ms();
        Self {
            cfg,
            store,
            prober,
            heartbeat: AtomicI64::new(now),
            live: RwLock::new(LiveStatus {
                round: 0,
                status: "unknown",
                since: 0,
                since_known: false,
                ok: 0,
                total: 0,
                targets: Vec::new(),
                started_at: now,
                family: serde_json::json!({}),
            }),
        }
    }

    pub fn live(&self) -> LiveStatus {
        self.live.read().unwrap().clone()
    }

    pub async fn run(self: Arc<Self>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        let interval = self.cfg.interval.as_millis() as i64;
        let mut last_prune = 0i64;
        let mut last_end = 0i64; // end of the last recorded round's coverage
                                 // Rounds are aligned to wall-clock multiples of the interval so chart
                                 // buckets line up cleanly.
        let mut next = (now_ms() / interval + 1) * interval;
        loop {
            if now_ms() - last_prune > 3_600_000 {
                last_prune = now_ms();
                let (store, cfg) = (self.store.clone(), self.cfg.clone());
                let res = tokio::task::spawn_blocking(move || {
                    let now = now_ms();
                    let hist = (!cfg.history_retention.is_zero())
                        .then(|| now - cfg.history_retention.as_millis() as i64);
                    store.prune(now - cfg.raw_retention.as_millis() as i64, hist)
                })
                .await;
                if let Ok(Err(e)) = res {
                    tracing::error!("prune failed: {e}");
                }
            }
            let wait = Duration::from_millis((next - now_ms()).max(0) as u64);
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = shutdown.changed() => return,
            }
            let start = next;
            next += interval;
            // If we fell behind (host suspended, CPU starved) skip the missed
            // rounds instead of bursting; the gap is recorded as unknown time.
            if next <= now_ms() {
                next = (now_ms() / interval + 1) * interval;
            }
            self.heartbeat.store(now_ms(), Ordering::Relaxed);
            self.round(start, &mut last_end).await;
        }
    }

    async fn round(&self, start: i64, last_end: &mut i64) {
        let cfg = &self.cfg;
        let mut set = JoinSet::new();
        for (i, t) in cfg.targets.iter().cloned().enumerate() {
            let (prober, timeout) = (self.prober.clone(), cfg.timeout);
            set.spawn(async move {
                let res = if !has_route(t.ip) {
                    Err(ProbeError::NoRoute)
                } else {
                    prober.probe(&t, timeout).await
                };
                let r = match res {
                    Ok(rtt) => TargetResult {
                        id: t.id,
                        ok: true,
                        skipped: false,
                        rtt: Some(rtt.as_micros() as f64 / 1000.0),
                        error: None,
                    },
                    Err(e) => TargetResult {
                        id: t.id,
                        ok: false,
                        skipped: matches!(e, ProbeError::NoRoute),
                        rtt: None,
                        error: Some(e.to_string()),
                    },
                };
                (i, r)
            });
        }
        let mut results: Vec<Option<TargetResult>> = vec![None; cfg.targets.len()];
        while let Some(Ok((i, r))) = set.join_next().await {
            results[i] = Some(r);
        }
        let results: Vec<TargetResult> = results.into_iter().flatten().collect();

        let mut r = Round {
            ts: start,
            dur_ms: cfg.interval.as_millis() as i64,
            ..Default::default()
        };
        for (res, t) in results.iter().zip(&cfg.targets) {
            if res.skipped {
                continue;
            }
            let ok = res.ok as i64;
            r.ok += ok;
            r.total += 1;
            if t.family == 4 {
                r.n4 += 1;
                r.ok4 += ok;
            } else {
                r.n6 += 1;
                r.ok6 += ok;
            }
            r.samples.push(Sample {
                target_id: t.id,
                rtt_us: res.rtt.map(|ms| (ms * 1000.0) as i64),
            });
        }
        let fam = |n: i64, ok: i64| match (n, ok) {
            (0, _) => "unavailable",
            (_, 0) => "down",
            (n, ok) if ok < n => "degraded",
            _ => "up",
        };
        let family = serde_json::json!({ "ipv4": fam(r.n4, r.ok4), "ipv6": fam(r.n6, r.ok6) });

        if r.total == 0 {
            // Nothing could even be attempted (no route at all): the
            // container's own network is down, which says nothing about the
            // internet. Record nothing, so the period counts as unknown.
            let mut l = self.live.write().unwrap();
            l.targets = results;
            l.family = family;
            set_status(&mut l, "unknown", r.ts, false);
            (l.round, l.ok, l.total) = (r.ts, 0, 0);
            return;
        }

        let threshold = (cfg.up_threshold as i64).min(r.total);
        r.status = if r.ok == r.total {
            UP
        } else if r.ok >= threshold {
            DEGRADED
        } else {
            DOWN
        };

        // A gap longer than ~2 intervals means observation was interrupted.
        let first = *last_end == 0 || r.ts - *last_end > 2 * r.dur_ms;
        if first && *last_end != 0 {
            tracing::warn!(
                gap_s = (r.ts - *last_end) / 1000,
                "observation gap, treating it as unknown"
            );
            if let Err(e) = self.store.break_session() {
                tracing::error!("close outage: {e}");
            }
        }
        let store = self.store.clone();
        let (ts, dur, status, ok, total) = (r.ts, r.dur_ms, r.status, r.ok, r.total);
        match tokio::task::spawn_blocking(move || store.write_round(&r, first)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::error!("write round failed: {e}");
                return;
            }
            Err(e) => {
                tracing::error!("write task failed: {e}");
                return;
            }
        }
        *last_end = ts + dur;

        let mut l = self.live.write().unwrap();
        let prev = l.status;
        let name = status_name(status);
        l.targets = results;
        l.family = family;
        set_status(&mut l, name, ts, !first);
        (l.round, l.ok, l.total) = (ts, ok, total);
        if prev != name && prev != "unknown" {
            tracing::info!(from = prev, to = name, ok, total, "status changed");
        } else if first {
            tracing::info!(status = name, ok, total, "monitoring");
        }
    }
}

/// "up" and "degraded" are both online; keep the since-timestamp of the
/// online period so "online since" isn't reset by a single lost ping.
fn set_status(l: &mut LiveStatus, name: &'static str, ts: i64, known: bool) {
    let online = |s: &str| s == "up" || s == "degraded";
    if l.status == name || (online(l.status) && online(name)) {
        l.status = name;
        return;
    }
    (l.status, l.since, l.since_known) = (name, ts, known);
}
