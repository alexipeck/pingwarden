// SPDX-License-Identifier: MIT OR Apache-2.0

//! Web UI (embedded in the binary) and the read-only JSON API it uses.
//!
//! Served with plain `hyper` and a small hand-written router.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use serde::Serialize;
use serde_json::json;

use crate::monitor::Monitor;
use crate::{now_ms, VERSION};

type Resp = Response<Full<Bytes>>;
type Q = HashMap<String, String>;
type ApiResult = Result<Resp, (StatusCode, String)>;

/// Accepts connections until `stop` fires.
pub async fn serve(
    listener: tokio::net::TcpListener,
    mon: Arc<Monitor>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        let (stream, _) = tokio::select! {
            r = listener.accept() => match r {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = stop.changed() => return,
        };
        let mon = mon.clone();
        tokio::spawn(async move {
            let svc = hyper::service::service_fn(move |req| handle(mon.clone(), req));
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(Duration::from_secs(10))
                .serve_connection(hyper_util::rt::TokioIo::new(stream), svc);
            if let Err(e) = conn.await {
                tracing::debug!("connection: {e}");
            }
        });
    }
}

async fn handle(
    mon: Arc<Monitor>,
    req: Request<hyper::body::Incoming>,
) -> Result<Resp, Infallible> {
    let gzip_ok = req
        .headers()
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|e| e.trim().starts_with("gzip")));
    let q = parse_query(req.uri().query().unwrap_or(""));
    let path = req.uri().path().to_string();

    let result = match (req.method(), path.as_str()) {
        (&Method::GET | &Method::HEAD, "/healthz") => Ok(healthz(&mon)),
        (&Method::GET, "/api/config") => Ok(config(&mon)),
        (&Method::GET, "/api/status") => Ok(json_response(mon.live())),
        (&Method::GET, "/api/summary") => summary(mon, q).await,
        (&Method::GET, "/api/series") => series(mon, q).await,
        (&Method::GET, "/api/outages") => outages(mon, q).await,
        (&Method::GET | &Method::HEAD, p) => Ok(asset(p)),
        _ => Err((
            StatusCode::METHOD_NOT_ALLOWED,
            "method not allowed\n".into(),
        )),
    };
    let mut res = result.unwrap_or_else(|(code, msg)| text(code, msg));
    if gzip_ok {
        res = gzip(res);
    }
    let h = res.headers_mut();
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    h.insert(
        "content-security-policy",
        HeaderValue::from_static(
            "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:",
        ),
    );
    Ok(res)
}

/// Minimal query-string parser: our parameters are numbers and words.
fn parse_query(q: &str) -> Q {
    q.split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn respond(
    code: StatusCode,
    ctype: &'static str,
    cache: &'static str,
    body: impl Into<Bytes>,
) -> Resp {
    let mut r = Response::new(Full::new(body.into()));
    *r.status_mut() = code;
    r.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    r
}

fn text(code: StatusCode, msg: String) -> Resp {
    respond(code, "text/plain; charset=utf-8", "no-store", msg)
}

fn json_response<T: Serialize>(v: T) -> Resp {
    match serde_json::to_vec(&v) {
        Ok(b) => respond(StatusCode::OK, "application/json", "no-store", b),
        Err(e) => text(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Compresses text bodies over 1 KiB (JSON shrinks roughly 5-10x).
fn gzip(res: Resp) -> Resp {
    let ctype = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let compressible = ctype.starts_with("text/")
        || ctype.starts_with("application/json")
        || ctype.starts_with("image/svg");
    let (mut parts, body) = res.into_parts();
    // Full<Bytes> holds its data in memory, so this never waits.
    let data = body_bytes(body);
    if !compressible || data.len() < 1024 {
        return Response::from_parts(parts, Full::new(data));
    }
    let mut enc = flate2::write::GzEncoder::new(
        Vec::with_capacity(data.len() / 4),
        flate2::Compression::fast(),
    );
    if enc.write_all(&data).is_err() {
        return Response::from_parts(parts, Full::new(data));
    }
    match enc.finish() {
        Ok(z) => {
            parts
                .headers
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            parts
                .headers
                .insert(header::VARY, HeaderValue::from_static("accept-encoding"));
            Response::from_parts(parts, Full::new(Bytes::from(z)))
        }
        Err(_) => Response::from_parts(parts, Full::new(data)),
    }
}

/// Extracts the bytes of an in-memory body.
fn body_bytes(body: Full<Bytes>) -> Bytes {
    use http_body_util::BodyExt;
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    let mut fut = std::pin::pin!(body.collect());
    match fut.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(Ok(c)) => c.to_bytes(),
        _ => Bytes::new(),
    }
}

// ----------------------------------------------------------------- assets

macro_rules! asset {
    ($path:literal) => {
        include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/web/", $path)).as_slice()
    };
}

fn asset(path: &str) -> Resp {
    let (body, ctype): (&'static [u8], &'static str) = match path {
        "/" | "/index.html" => (asset!("index.html"), "text/html; charset=utf-8"),
        "/app.js" => (asset!("app.js"), "text/javascript; charset=utf-8"),
        "/style.css" => (asset!("style.css"), "text/css; charset=utf-8"),
        "/icon.svg" => (asset!("icon.svg"), "image/svg+xml"),
        "/vendor/uPlot.iife.min.js" => (
            asset!("vendor/uPlot.iife.min.js"),
            "text/javascript; charset=utf-8",
        ),
        "/vendor/uPlot.min.css" => (asset!("vendor/uPlot.min.css"), "text/css; charset=utf-8"),
        _ => return text(StatusCode::NOT_FOUND, "not found\n".into()),
    };
    // HTML must be revalidated so upgrades take effect; the rest is cacheable.
    let cache = if ctype.starts_with("text/html") {
        "no-cache"
    } else {
        "public, max-age=3600"
    };
    respond(StatusCode::OK, ctype, cache, Bytes::from_static(body))
}

// -------------------------------------------------------------------- api

fn internal<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    tracing::warn!("api error: {e}");
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// Runs database work off the async runtime.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> rusqlite::Result<T> + Send + 'static,
) -> Result<T, (StatusCode, String)> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(internal)?
        .map_err(internal)
}

/// `?from=&to=` in Unix ms. Defaults to the last 24 hours, never past now.
fn parse_range(q: &HashMap<String, String>) -> Result<(i64, i64), (StatusCode, String)> {
    let now = now_ms();
    let get = |k: &str, def: i64| match q.get(k) {
        None => Ok(def),
        Some(v) => v
            .parse::<i64>()
            .map_err(|_| (StatusCode::BAD_REQUEST, format!("bad '{k}'"))),
    };
    let to = get("to", now)?.min(now);
    let from = get("from", now - 86_400_000)?;
    if from >= to {
        return Err((StatusCode::BAD_REQUEST, "'from' must be before 'to'".into()));
    }
    Ok((from, to))
}

/// Raw rounds still exist for the whole range.
fn raw_available(mon: &Monitor, from: i64) -> bool {
    from >= now_ms() - mon.cfg.raw_retention.as_millis() as i64 + 60_000
}

fn pct(part: i64, whole: i64) -> Option<f64> {
    (whole > 0).then(|| part as f64 * 100.0 / whole as f64)
}

fn source(raw: bool) -> &'static str {
    if raw {
        "raw"
    } else {
        "minute"
    }
}

fn healthz(mon: &Monitor) -> Resp {
    // Healthy while the check loop is alive. The internet being down is not
    // a container health problem.
    let age = now_ms() - mon.heartbeat.load(Ordering::Relaxed);
    if age > 3 * mon.cfg.interval.as_millis() as i64 + 10_000 {
        return text(
            StatusCode::SERVICE_UNAVAILABLE,
            "check loop stalled\n".into(),
        );
    }
    text(StatusCode::OK, "ok\n".into())
}

fn config(mon: &Monitor) -> Resp {
    let c = &mon.cfg;
    json_response(json!({
        "version": VERSION,
        "intervalMs": c.interval.as_millis() as i64,
        "timeoutMs": c.timeout.as_millis() as i64,
        "method": c.method.to_string(),
        "methodDescription": mon.prober.describe(),
        "upThreshold": c.up_threshold,
        "targets": c.targets,
        "rawRetentionDays": c.raw_retention.as_secs() / 86_400,
        "historyRetentionDays": c.history_retention.as_secs() / 86_400,
    }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TargetSummary {
    id: i64,
    sent: i64,
    recv: i64,
    loss_pct: Option<f64>,
    avg_ms: Option<f64>,
    min_ms: Option<f64>,
    max_ms: Option<f64>,
}

async fn summary(mon: Arc<Monitor>, q: Q) -> ApiResult {
    let (from, to) = parse_range(&q)?;
    let raw = to - from <= 36 * 3_600_000 && raw_available(&mon, from);
    let m = mon.clone();
    blocking(move || {
        let s = &m.store;
        let t = s.totals(from, to, raw)?;
        let covered = t.up_ms + t.down_ms;
        let window = to - from;
        let outs = s.outages(from, to, 100_000)?;
        let longest = outs
            .iter()
            .map(|o| o.end.min(to) - o.start.max(from))
            .max()
            .unwrap_or(0);
        let mut targets = Vec::new();
        for tg in &m.cfg.targets {
            let st = s.target_totals(tg.id, from, to, raw)?;
            let ms = |v: Option<i64>| v.map(|us| us as f64 / 1000.0);
            targets.push(TargetSummary {
                id: tg.id,
                sent: st.sent,
                recv: st.recv,
                loss_pct: pct(st.sent - st.recv, st.sent),
                avg_ms: st.avg_us.map(|us| us / 1000.0),
                min_ms: ms(st.min_us),
                max_ms: ms(st.max_us),
            });
        }
        Ok(json_response(json!({
            "from": from, "to": to, "source": source(raw),
            "uptimePct": pct(t.up_ms, covered),
            "uptimeIPv4Pct": pct(t.up4_ms, t.up4_ms + t.down4_ms),
            "uptimeIPv6Pct": pct(t.up6_ms, t.up6_ms + t.down6_ms),
            "upMs": t.up_ms, "degradedMs": t.deg_ms, "downMs": t.down_ms,
            "unknownMs": (window - covered).max(0), "coveredMs": covered, "windowMs": window,
            "outageCount": outs.len(), "longestOutageMs": longest,
            "targets": targets, "firstData": s.first_data()?,
        })))
    })
    .await
}

const NICE_MINUTES: [i64; 14] = [
    1, 2, 5, 10, 15, 30, 60, 120, 180, 360, 720, 1440, 2880, 10080,
];

#[derive(Serialize)]
struct TargetSeries {
    id: i64,
    rtt: Vec<Option<f64>>,
    loss: Vec<Option<f64>>,
}

async fn series(mon: Arc<Monitor>, q: Q) -> ApiResult {
    let (from, to) = parse_range(&q)?;
    let points = q
        .get("points")
        .and_then(|p| p.parse::<i64>().ok())
        .filter(|p| *p > 0)
        .unwrap_or(720)
        .clamp(30, 3000);
    let interval = mon.cfg.interval.as_millis() as i64;
    let want = ((to - from) as f64 / points as f64).ceil() as i64;
    let (step, raw) = if want < 60_000 && raw_available(&mon, from) {
        // Raw buckets are whole multiples of the (wall-clock aligned) interval.
        (
            interval * ((want.max(1) as f64 / interval as f64).ceil() as i64),
            true,
        )
    } else {
        let m = NICE_MINUTES
            .iter()
            .map(|m| m * 60_000)
            .find(|m| *m >= want && *m >= interval);
        (
            m.unwrap_or(NICE_MINUTES[NICE_MINUTES.len() - 1] * 60_000),
            false,
        )
    };
    let from = from / step * step;
    let n = ((to - from + step - 1) / step) as usize;

    let m = mon.clone();
    blocking(move || {
        let sb = m.store.status_buckets(from, to, step, raw)?;
        let now = now_ms();
        let ts: Vec<i64> = (0..n as i64).map(|i| from + i * step).collect();
        let (mut up, mut deg, mut down, mut unk) =
            (vec![0.0; n], vec![0.0; n], vec![0.0; n], vec![0.0; n]);
        for (i, &b) in ts.iter().enumerate() {
            let span = step.min(now - b);
            if span <= 0 {
                unk[i] = 1.0;
                continue;
            }
            let v = sb.get(&b).copied().unwrap_or_default();
            let f = |ms: i64| ms as f64 / span as f64;
            up[i] = f(v[0]).min(1.0);
            deg[i] = f(v[1]).min(1.0 - up[i]);
            down[i] = f(v[2]).min(1.0 - up[i] - deg[i]);
            unk[i] = (1.0 - up[i] - deg[i] - down[i]).max(0.0);
        }
        let mut targets = Vec::new();
        for tg in &m.cfg.targets {
            let tb = m.store.target_buckets(tg.id, from, to, step, raw)?;
            let mut s = TargetSeries {
                id: tg.id,
                rtt: vec![None; n],
                loss: vec![None; n],
            };
            for (i, b) in ts.iter().enumerate() {
                if let Some(v) = tb.get(b).filter(|v| v.sent > 0) {
                    s.loss[i] = pct(v.sent - v.recv, v.sent);
                    s.rtt[i] = v.avg_us.map(|us| us / 1000.0);
                }
            }
            targets.push(s);
        }
        Ok(json_response(json!({
            "from": from, "to": to, "step": step, "source": source(raw),
            "t": ts, "up": up, "degraded": deg, "down": down, "unknown": unk, "targets": targets,
        })))
    })
    .await
}

async fn outages(mon: Arc<Monitor>, q: Q) -> ApiResult {
    let (from, to) = parse_range(&q)?;
    let csv = q.get("format").is_some_and(|f| f == "csv");
    let m = mon.clone();
    let list = blocking(move || {
        m.store
            .outages(from, to, if csv { 1_000_000 } else { 1000 })
    })
    .await?;
    if !csv {
        return Ok(json_response(list));
    }
    let mut out =
        String::from("start_utc,end_utc,duration_seconds,ongoing,start_known,end_known\n");
    for o in &list {
        out += &format!(
            "{},{},{:.1},{},{},{}\n",
            rfc3339(o.start),
            rfc3339(o.end),
            (o.end - o.start) as f64 / 1000.0,
            o.ongoing,
            o.start_known,
            o.end_known
        );
    }
    let mut r = respond(StatusCode::OK, "text/csv; charset=utf-8", "no-store", out);
    r.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"pingwarden-outages.csv\""),
    );
    Ok(r)
}

/// Unix ms to "YYYY-MM-DDTHH:MM:SSZ" (UTC), without a date library.
pub fn rfc3339(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn rfc3339() {
        assert_eq!(super::rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(super::rfc3339(1_794_345_012_000), "2026-11-10T21:10:12Z");
        assert_eq!(super::rfc3339(951_782_400_000), "2000-02-29T00:00:00Z");
    }
}
