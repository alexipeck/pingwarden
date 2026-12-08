// SPDX-License-Identifier: MIT OR Apache-2.0

//! SQLite storage.
//!
//! ```text
//! rounds         one row per check round (raw, kept RAW_RETENTION_DAYS)
//! samples        one row per target per round (raw)
//! status_minute  per-minute totals of up/degraded/down milliseconds
//! target_minute  per-minute packet + latency aggregates per target
//! outages        contiguous runs of "down" rounds
//! ```
//!
//! Every round "covers" `dur_ms` (= the check interval) of wall-clock time.
//! Time not covered by any round - because the container, the host, or the
//! container's network stack was down - is *unknown* and is excluded from
//! uptime: `uptime = up / (up + down)`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::config::Target;

pub const DOWN: u8 = 0;
pub const DEGRADED: u8 = 1;
pub const UP: u8 = 2;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS targets (
  id INTEGER PRIMARY KEY, address TEXT NOT NULL UNIQUE, label TEXT NOT NULL,
  family INTEGER NOT NULL, active INTEGER NOT NULL DEFAULT 1, position INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS rounds (
  ts INTEGER PRIMARY KEY, dur_ms INTEGER NOT NULL, status INTEGER NOT NULL,
  ok INTEGER NOT NULL, total INTEGER NOT NULL,
  ok4 INTEGER NOT NULL, n4 INTEGER NOT NULL, ok6 INTEGER NOT NULL, n6 INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS samples (
  target_id INTEGER NOT NULL, ts INTEGER NOT NULL, rtt_us INTEGER,
  PRIMARY KEY (target_id, ts)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS status_minute (
  minute INTEGER PRIMARY KEY,
  up_ms INTEGER NOT NULL DEFAULT 0, deg_ms INTEGER NOT NULL DEFAULT 0, down_ms INTEGER NOT NULL DEFAULT 0,
  up4_ms INTEGER NOT NULL DEFAULT 0, down4_ms INTEGER NOT NULL DEFAULT 0,
  up6_ms INTEGER NOT NULL DEFAULT 0, down6_ms INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS target_minute (
  target_id INTEGER NOT NULL, minute INTEGER NOT NULL,
  sent INTEGER NOT NULL, recv INTEGER NOT NULL, rtt_sum_us INTEGER NOT NULL,
  rtt_min_us INTEGER, rtt_max_us INTEGER,
  PRIMARY KEY (target_id, minute)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS outages (
  id INTEGER PRIMARY KEY, start_ts INTEGER NOT NULL, last_ts INTEGER NOT NULL,
  end_ts INTEGER, start_known INTEGER NOT NULL, end_known INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS outages_start ON outages(start_ts);
";

pub type Result<T> = rusqlite::Result<T>;

pub struct Sample {
    pub target_id: i64,
    /// None = lost.
    pub rtt_us: Option<i64>,
}

#[derive(Default)]
pub struct Round {
    pub ts: i64,
    pub dur_ms: i64,
    pub status: u8,
    pub ok: i64,
    pub total: i64,
    pub ok4: i64,
    pub n4: i64,
    pub ok6: i64,
    pub n6: i64,
    pub samples: Vec<Sample>,
}

struct Writer {
    conn: Connection,
    /// Id of the outage in progress (None = none).
    open_outage: Option<i64>,
}

pub struct Store {
    path: std::path::PathBuf,
    writer: Mutex<Writer>,
    readers: Mutex<Vec<Connection>>,
}

fn open_conn(path: &Path) -> Result<Connection> {
    let c = Connection::open(path)?;
    c.busy_timeout(std::time::Duration::from_secs(10))?;
    c.pragma_update(None, "journal_mode", "WAL")?;
    c.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(c)
}

impl Store {
    pub fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("pingwarden.db");
        let conn = open_conn(&path)?;
        conn.execute_batch(SCHEMA)?;
        // An outage left open by a previous run ended at an unknown time:
        // the last moment it was observed is the best we can say.
        conn.execute(
            "UPDATE outages SET end_ts = last_ts, end_known = 0 WHERE end_ts IS NULL",
            [],
        )?;
        Ok(Self {
            path,
            writer: Mutex::new(Writer {
                conn,
                open_outage: None,
            }),
            readers: Mutex::new(Vec::new()),
        })
    }

    /// Runs `f` on a pooled read connection (WAL allows reads during writes).
    fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = match self.readers.lock().unwrap().pop() {
            Some(c) => c,
            None => open_conn(&self.path)?,
        };
        let out = f(&conn);
        let mut pool = self.readers.lock().unwrap();
        if pool.len() < 4 {
            pool.push(conn);
        }
        out
    }

    /// Makes the targets table match the configuration. Targets are keyed by
    /// address so history survives restarts and reordering; removed targets
    /// stay (inactive) so their history is kept.
    pub fn sync_targets(&self, targets: &mut [Target]) -> Result<()> {
        let mut w = self.writer.lock().unwrap();
        let tx = w.conn.transaction()?;
        tx.execute("UPDATE targets SET active = 0", [])?;
        for (i, t) in targets.iter_mut().enumerate() {
            t.id = tx.query_row(
                "INSERT INTO targets(address, label, family, active, position) VALUES (?1,?2,?3,1,?4)
                 ON CONFLICT(address) DO UPDATE SET label=excluded.label, family=excluded.family, active=1, position=excluded.position
                 RETURNING id",
                params![t.address, t.label, t.family, i as i64],
                |r| r.get(0),
            )?;
        }
        tx.commit()
    }

    /// Closes a running outage because observation was interrupted (process
    /// paused, clock jump, ...). Its true end is unknown.
    pub fn break_session(&self) -> Result<()> {
        let mut w = self.writer.lock().unwrap();
        if let Some(id) = w.open_outage.take() {
            w.conn.execute(
                "UPDATE outages SET end_ts = last_ts, end_known = 0 WHERE id = ?1",
                [id],
            )?;
        }
        Ok(())
    }

    /// Stores a round and all derived aggregates in one transaction.
    pub fn write_round(&self, r: &Round, first_of_session: bool) -> Result<()> {
        let mut guard = self.writer.lock().unwrap();
        let w = &mut *guard;
        let tx = w.conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO rounds VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![r.ts, r.dur_ms, r.status, r.ok, r.total, r.ok4, r.n4, r.ok6, r.n6],
        )?;
        let minute = r.ts / 60_000 * 60_000;
        let pick = |c: bool| if c { r.dur_ms } else { 0 };
        tx.execute(
            "INSERT INTO status_minute VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(minute) DO UPDATE SET
               up_ms = up_ms + excluded.up_ms, deg_ms = deg_ms + excluded.deg_ms, down_ms = down_ms + excluded.down_ms,
               up4_ms = up4_ms + excluded.up4_ms, down4_ms = down4_ms + excluded.down4_ms,
               up6_ms = up6_ms + excluded.up6_ms, down6_ms = down6_ms + excluded.down6_ms",
            params![
                minute,
                pick(r.status >= DEGRADED),
                pick(r.status == DEGRADED),
                pick(r.status == DOWN),
                pick(r.n4 > 0 && r.ok4 > 0),
                pick(r.n4 > 0 && r.ok4 == 0),
                pick(r.n6 > 0 && r.ok6 > 0),
                pick(r.n6 > 0 && r.ok6 == 0),
            ],
        )?;
        {
            let mut ins = tx.prepare_cached("INSERT OR REPLACE INTO samples VALUES (?1,?2,?3)")?;
            let mut agg = tx.prepare_cached(
                "INSERT INTO target_minute VALUES (?1,?2,1,?3,?4,?5,?5)
                 ON CONFLICT(target_id, minute) DO UPDATE SET
                   sent = sent + 1, recv = recv + excluded.recv, rtt_sum_us = rtt_sum_us + excluded.rtt_sum_us,
                   rtt_min_us = min(coalesce(rtt_min_us, excluded.rtt_min_us), coalesce(excluded.rtt_min_us, rtt_min_us)),
                   rtt_max_us = max(coalesce(rtt_max_us, excluded.rtt_max_us), coalesce(excluded.rtt_max_us, rtt_max_us))",
            )?;
            for s in &r.samples {
                ins.execute(params![s.target_id, r.ts, s.rtt_us])?;
                agg.execute(params![
                    s.target_id,
                    minute,
                    s.rtt_us.is_some() as i64,
                    s.rtt_us.unwrap_or(0),
                    s.rtt_us
                ])?;
            }
        }

        let end = r.ts + r.dur_ms;
        let mut open = w.open_outage;
        match (r.status == DOWN, open) {
            (true, None) => {
                tx.execute(
                    "INSERT INTO outages(start_ts, last_ts, start_known) VALUES (?1,?2,?3)",
                    params![r.ts, end, !first_of_session],
                )?;
                open = Some(tx.last_insert_rowid());
            }
            (true, Some(id)) => {
                tx.execute(
                    "UPDATE outages SET last_ts = ?1 WHERE id = ?2",
                    params![end, id],
                )?;
            }
            (false, Some(id)) => {
                tx.execute(
                    "UPDATE outages SET end_ts = ?1, last_ts = ?1, end_known = 1 WHERE id = ?2",
                    params![r.ts, id],
                )?;
                open = None;
            }
            (false, None) => {}
        }
        tx.commit()?;
        w.open_outage = open; // only after a successful commit
        Ok(())
    }

    /// Deletes raw data older than `raw_before` and aggregates older than
    /// `hist_before` (None = keep aggregates forever).
    pub fn prune(&self, raw_before: i64, hist_before: Option<i64>) -> Result<()> {
        let w = self.writer.lock().unwrap();
        let c = &w.conn;
        c.execute("DELETE FROM rounds WHERE ts < ?1", [raw_before])?;
        let ids: Vec<i64> = c
            .prepare("SELECT id FROM targets")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_>>()?;
        // Per-target deletes use the (target_id, ts) primary key.
        for id in ids {
            c.execute(
                "DELETE FROM samples WHERE target_id = ?1 AND ts < ?2",
                [id, raw_before],
            )?;
            if let Some(h) = hist_before {
                c.execute(
                    "DELETE FROM target_minute WHERE target_id = ?1 AND minute < ?2",
                    [id, h],
                )?;
            }
        }
        if let Some(h) = hist_before {
            c.execute("DELETE FROM status_minute WHERE minute < ?1", [h])?;
            c.execute(
                "DELETE FROM outages WHERE end_ts IS NOT NULL AND end_ts < ?1",
                [h],
            )?;
        }
        c.execute_batch("PRAGMA optimize")
    }

    // ------------------------------------------------------------ queries

    /// Covered time in [from, to). Raw rounds give exact edges for recent,
    /// short windows; per-minute aggregates are used otherwise.
    pub fn totals(&self, from: i64, to: i64, raw: bool) -> Result<Totals> {
        let (q, from) = if raw {
            (
                "SELECT
                  coalesce(sum(CASE WHEN status >= 1 THEN dur_ms END),0), coalesce(sum(CASE WHEN status = 1 THEN dur_ms END),0),
                  coalesce(sum(CASE WHEN status = 0 THEN dur_ms END),0),
                  coalesce(sum(CASE WHEN n4 > 0 AND ok4 > 0 THEN dur_ms END),0), coalesce(sum(CASE WHEN n4 > 0 AND ok4 = 0 THEN dur_ms END),0),
                  coalesce(sum(CASE WHEN n6 > 0 AND ok6 > 0 THEN dur_ms END),0), coalesce(sum(CASE WHEN n6 > 0 AND ok6 = 0 THEN dur_ms END),0)
                 FROM rounds WHERE ts >= ?1 AND ts < ?2",
                from,
            )
        } else {
            (
                "SELECT coalesce(sum(up_ms),0), coalesce(sum(deg_ms),0), coalesce(sum(down_ms),0),
                  coalesce(sum(up4_ms),0), coalesce(sum(down4_ms),0), coalesce(sum(up6_ms),0), coalesce(sum(down6_ms),0)
                 FROM status_minute WHERE minute >= ?1 AND minute < ?2",
                from / 60_000 * 60_000,
            )
        };
        self.read(|c| {
            c.query_row(q, [from, to], |r| {
                Ok(Totals {
                    up_ms: r.get(0)?,
                    deg_ms: r.get(1)?,
                    down_ms: r.get(2)?,
                    up4_ms: r.get(3)?,
                    down4_ms: r.get(4)?,
                    up6_ms: r.get(5)?,
                    down6_ms: r.get(6)?,
                })
            })
        })
    }

    pub fn target_totals(&self, id: i64, from: i64, to: i64, raw: bool) -> Result<TargetStats> {
        let (q, from) = if raw {
            (
                "SELECT count(*), count(rtt_us), avg(rtt_us), min(rtt_us), max(rtt_us)
                 FROM samples WHERE target_id = ?1 AND ts >= ?2 AND ts < ?3",
                from,
            )
        } else {
            (
                "SELECT coalesce(sum(sent),0), coalesce(sum(recv),0), CAST(sum(rtt_sum_us) AS REAL) / nullif(sum(recv),0),
                  min(rtt_min_us), max(rtt_max_us) FROM target_minute WHERE target_id = ?1 AND minute >= ?2 AND minute < ?3",
                from / 60_000 * 60_000,
            )
        };
        self.read(|c| {
            c.query_row(q, [id, from, to], |r| {
                Ok(TargetStats {
                    sent: r.get(0)?,
                    recv: r.get(1)?,
                    avg_us: r.get(2)?,
                    min_us: r.get(3)?,
                    max_us: r.get(4)?,
                })
            })
        })
    }

    pub fn outages(&self, from: i64, to: i64, limit: i64) -> Result<Vec<Outage>> {
        self.read(|c| {
            c.prepare_cached(
                "SELECT id, start_ts, coalesce(end_ts, last_ts), end_ts IS NULL, start_known, end_known
                 FROM outages WHERE start_ts < ?1 AND coalesce(end_ts, last_ts) > ?2 ORDER BY start_ts DESC LIMIT ?3",
            )?
            .query_map([to, from, limit], |r| {
                Ok(Outage {
                    id: r.get(0)?,
                    start: r.get(1)?,
                    end: r.get(2)?,
                    ongoing: r.get(3)?,
                    start_known: r.get(4)?,
                    end_known: r.get(5)?,
                })
            })?
            .collect()
        })
    }

    pub fn first_data(&self) -> Result<Option<i64>> {
        self.read(|c| {
            c.query_row("SELECT min(minute) FROM status_minute", [], |r| r.get(0))
                .optional()
                .map(Option::flatten)
        })
    }

    /// up / degraded / down milliseconds per bucket of `step` ms.
    pub fn status_buckets(
        &self,
        from: i64,
        to: i64,
        step: i64,
        raw: bool,
    ) -> Result<HashMap<i64, [i64; 3]>> {
        let q = if raw {
            "SELECT (ts / ?1) * ?1 AS b,
              coalesce(sum(CASE WHEN status = 2 THEN dur_ms END),0), coalesce(sum(CASE WHEN status = 1 THEN dur_ms END),0),
              coalesce(sum(CASE WHEN status = 0 THEN dur_ms END),0)
             FROM rounds WHERE ts >= ?2 AND ts < ?3 GROUP BY b"
        } else {
            "SELECT (minute / ?1) * ?1 AS b, sum(up_ms - deg_ms), sum(deg_ms), sum(down_ms)
             FROM status_minute WHERE minute >= ?2 AND minute < ?3 GROUP BY b"
        };
        self.read(|c| {
            c.prepare_cached(q)?
                .query_map([step, from, to], |r| {
                    Ok((r.get(0)?, [r.get(1)?, r.get(2)?, r.get(3)?]))
                })?
                .collect()
        })
    }

    pub fn target_buckets(
        &self,
        id: i64,
        from: i64,
        to: i64,
        step: i64,
        raw: bool,
    ) -> Result<HashMap<i64, TargetBucket>> {
        let q = if raw {
            "SELECT (ts / ?1) * ?1 AS b, count(*), count(rtt_us), avg(rtt_us)
             FROM samples WHERE target_id = ?4 AND ts >= ?2 AND ts < ?3 GROUP BY b"
        } else {
            "SELECT (minute / ?1) * ?1 AS b, sum(sent), sum(recv), CAST(sum(rtt_sum_us) AS REAL) / nullif(sum(recv),0)
             FROM target_minute WHERE target_id = ?4 AND minute >= ?2 AND minute < ?3 GROUP BY b"
        };
        self.read(|c| {
            c.prepare_cached(q)?
                .query_map([step, from, to, id], |r| {
                    Ok((
                        r.get(0)?,
                        TargetBucket {
                            sent: r.get(1)?,
                            recv: r.get(2)?,
                            avg_us: r.get(3)?,
                        },
                    ))
                })?
                .collect()
        })
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub up_ms: i64,
    pub deg_ms: i64,
    pub down_ms: i64,
    pub up4_ms: i64,
    pub down4_ms: i64,
    pub up6_ms: i64,
    pub down6_ms: i64,
}

pub struct TargetStats {
    pub sent: i64,
    pub recv: i64,
    pub avg_us: Option<f64>,
    pub min_us: Option<i64>,
    pub max_us: Option<i64>,
}

pub struct TargetBucket {
    pub sent: i64,
    pub recv: i64,
    pub avg_us: Option<f64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Outage {
    pub id: i64,
    pub start: i64,
    /// Last observed moment while ongoing.
    pub end: i64,
    pub ongoing: bool,
    pub start_known: bool,
    pub end_known: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_targets;

    pub fn mk_round(ts: i64, dur: i64, ok: &[bool], targets: &[Target]) -> Round {
        let mut r = Round {
            ts,
            dur_ms: dur,
            ..Default::default()
        };
        for (t, &good) in targets.iter().zip(ok) {
            r.total += 1;
            r.ok += good as i64;
            if t.family == 4 {
                r.n4 += 1;
                r.ok4 += good as i64;
            } else {
                r.n6 += 1;
                r.ok6 += good as i64;
            }
            r.samples.push(Sample {
                target_id: t.id,
                rtt_us: good.then_some(12_000),
            });
        }
        r.status = if r.ok == r.total {
            UP
        } else if r.ok >= 1 {
            DEGRADED
        } else {
            DOWN
        };
        r
    }

    fn setup(dir: &Path, list: &str) -> (Store, Vec<Target>) {
        let s = Store::open(dir).unwrap();
        let mut t = parse_targets(list).unwrap();
        s.sync_targets(&mut t).unwrap();
        (s, t)
    }

    /// The core promise: time with no observations (host/container down) is
    /// neither up nor down, so it does not drag uptime down.
    #[test]
    fn uptime_excludes_unknown_time() {
        let dir = tempfile::tempdir().unwrap();
        let (s, tg) = setup(dir.path(), "1.1.1.1, 8.8.8.8, 2606:4700:4700::1111");
        let dur = 1000;
        let mut ts = 1_700_000_000_000i64;
        let start = ts;
        let write = |n: usize, ok: &[bool], first: bool, ts: &mut i64| {
            for i in 0..n {
                s.write_round(&mk_round(*ts, dur, ok, &tg), first && i == 0)
                    .unwrap();
                *ts += dur;
            }
        };
        write(60, &[true, true, true], true, &mut ts);
        write(10, &[true, false, false], false, &mut ts);
        ts += 3_600_000; // host off for an hour: no rounds at all
        s.break_session().unwrap();
        write(30, &[false, false, false], true, &mut ts); // already down when monitoring resumed
        write(20, &[true, true, true], false, &mut ts);

        for raw in [true, false] {
            let t = s.totals(start, ts + 60_000, raw).unwrap();
            assert_eq!(
                (t.up_ms, t.deg_ms, t.down_ms),
                (90 * dur, 10 * dur, 30 * dur),
                "raw={raw}"
            );
            assert_eq!((t.up6_ms, t.down6_ms), (80 * dur, 40 * dur));
            let uptime = t.up_ms as f64 / (t.up_ms + t.down_ms) as f64 * 100.0;
            assert!(
                (uptime - 75.0).abs() < 1e-9,
                "the unknown hour must not count: {uptime}"
            );
        }
        let o = s.outages(start, ts, 10).unwrap();
        assert_eq!(o.len(), 1);
        assert!(!o[0].start_known && o[0].end_known && !o[0].ongoing);
        assert_eq!(o[0].end - o[0].start, 30 * dur);
    }

    #[test]
    fn outage_open_at_shutdown_ends_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let ts = 1_700_000_000_000i64;
        {
            let (s, tg) = setup(dir.path(), "1.1.1.1");
            s.write_round(&mk_round(ts, 1000, &[true], &tg), true)
                .unwrap();
            s.write_round(&mk_round(ts + 1000, 1000, &[false], &tg), false)
                .unwrap();
            s.write_round(&mk_round(ts + 2000, 1000, &[false], &tg), false)
                .unwrap();
        }
        let s = Store::open(dir.path()).unwrap();
        let o = s.outages(ts, ts + 10_000, 10).unwrap();
        assert_eq!(o.len(), 1);
        assert!(!o[0].ongoing && !o[0].end_known && o[0].start_known);
        assert_eq!(o[0].end, ts + 3000);
    }

    #[test]
    fn minute_aggregates_match_raw() {
        let dir = tempfile::tempdir().unwrap();
        let (s, tg) = setup(dir.path(), "1.1.1.1, 8.8.8.8");
        let t0 = 1_700_000_040_000i64;
        for i in 0..120 {
            s.write_round(
                &mk_round(t0 + i * 1000, 1000, &[i % 7 != 0, true], &tg),
                i == 0,
            )
            .unwrap();
        }
        let raw = s.target_totals(tg[0].id, t0, t0 + 120_000, true).unwrap();
        let agg = s.target_totals(tg[0].id, t0, t0 + 120_000, false).unwrap();
        assert_eq!((raw.sent, raw.recv), (agg.sent, agg.recv));
        assert_eq!((raw.min_us, raw.max_us), (agg.min_us, agg.max_us));
    }

    /// Fills a database with three days of synthetic history for UI work:
    /// `PW_SEED_DIR=/some/dir cargo test seed_demo -- --ignored`
    #[test]
    #[ignore]
    fn seed_demo() {
        let dir = std::env::var("PW_SEED_DIR").expect("PW_SEED_DIR");
        let (s, tg) = setup(
            Path::new(&dir),
            "1.1.1.1,8.8.8.8,9.9.9.9,2606:4700:4700::1111,2001:4860:4860::8888,2620:fe::fe",
        );
        let dur = 10_000i64;
        let now = crate::now_ms() / dur * dur;
        let base = [11.0, 14.0, 18.0, 12.0, 15.0, 20.0];
        let mut rng = fastrand::Rng::with_seed(1);
        let h = 3_600_000i64;
        let mut first = true;
        let mut ts = now - 72 * h;
        while ts < now - dur {
            let age = now - ts;
            ts += dur;
            if age > 30 * h && age < 32 * h {
                if !first {
                    s.break_session().unwrap();
                }
                first = true;
                continue;
            }
            let outage = (age > 50 * h && age < 50 * h + 420_000)
                || (age > 5 * h && age < 5 * h + 40_000)
                || (age > 31 * h + 3_000_000 && age < 32 * h + 180_000);
            let mut r = Round {
                ts: ts - dur,
                dur_ms: dur,
                ..Default::default()
            };
            for (i, t) in tg.iter().enumerate() {
                let mut ok = !outage && rng.f64() > 0.004;
                if t.family == 6 && age > 20 * h && age < 21 * h {
                    ok = false;
                }
                let rtt = ok.then(|| {
                    let mut v = base[i] - 2.0 * (1.0 - rng.f64()).ln();
                    if age % (24 * h) < 3 * h {
                        v += 25.0;
                    }
                    (v * 1000.0) as i64
                });
                r.total += 1;
                r.ok += ok as i64;
                if t.family == 4 {
                    r.n4 += 1;
                    r.ok4 += ok as i64;
                } else {
                    r.n6 += 1;
                    r.ok6 += ok as i64;
                }
                r.samples.push(Sample {
                    target_id: t.id,
                    rtt_us: rtt,
                });
            }
            r.status = if r.ok == r.total {
                UP
            } else if r.ok >= 1 {
                DEGRADED
            } else {
                DOWN
            };
            s.write_round(&r, first).unwrap();
            first = false;
        }
    }
}
