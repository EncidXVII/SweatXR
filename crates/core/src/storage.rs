// Copyright (C) 2026 EncidXVII
// SPDX-License-Identifier: GPL-3.0-only

//! One SQLite file. Every tick is its own transaction, so killing the process loses at most the
//! current second. WAL lets the desktop window read while the overlay writes.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use crate::profile::{Calibration, Hand, Profile, Sex, Units};
use crate::time::{Day, day_of, local_offset};
use crate::tracker::{Event, Sample};

pub use rusqlite::Result;

/// Each entry moves the schema one version up. Never edit a shipped entry; append a new one.
const MIGRATIONS: &[&str] = &[
    "CREATE TABLE profile (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        weight_kg REAL NOT NULL, height_cm REAL NOT NULL, age INTEGER NOT NULL, sex INTEGER NOT NULL,
        goal_kcal INTEGER NOT NULL, resting_hr INTEGER NOT NULL, hand INTEGER NOT NULL,
        units INTEGER NOT NULL, auto_start INTEGER NOT NULL, hr_device TEXT,
        cal_slope REAL, cal_intercept REAL, onboarded INTEGER NOT NULL);
     CREATE TABLE apps (key TEXT PRIMARY KEY, name TEXT NOT NULL);
     CREATE TABLE sessions (
        id INTEGER PRIMARY KEY, app_key TEXT NOT NULL, start INTEGER NOT NULL, end INTEGER NOT NULL,
        kcal REAL NOT NULL DEFAULT 0, active_min INTEGER NOT NULL DEFAULT 0,
        hr_sum INTEGER NOT NULL DEFAULT 0, hr_count INTEGER NOT NULL DEFAULT 0, hr_max INTEGER);
     CREATE TABLE samples (
        ts INTEGER PRIMARY KEY, session_id INTEGER, app_key TEXT NOT NULL,
        intensity REAL NOT NULL, met REAL NOT NULL, hr INTEGER, kcal REAL NOT NULL);
     CREATE TABLE daily (
        day INTEGER NOT NULL, app_key TEXT NOT NULL, kcal REAL NOT NULL DEFAULT 0,
        active_min INTEGER NOT NULL DEFAULT 0, seconds INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (day, app_key));",
    "CREATE INDEX samples_session ON samples (session_id);
     CREATE INDEX sessions_start ON sessions (start);",
    "ALTER TABLE profile ADD COLUMN panel_seen INTEGER NOT NULL DEFAULT 0;",
    "ALTER TABLE profile ADD COLUMN theme INTEGER NOT NULL DEFAULT 0;",
    // The watch as the player placed it: "L" or "R" and the 12 numbers of its pose, space separated.
    "ALTER TABLE profile ADD COLUMN watch_pose TEXT;",
    // Seconds with a heart rate are counted once a second for the calibration line: without this, each count read
    // the whole table (about 60 ms after a year of play), and the watch hitched.
    "CREATE INDEX samples_hr ON samples (ts) WHERE hr IS NOT NULL;",
];

fn watch_pose_text(pose: Option<(Hand, [f32; 12])>) -> Option<String> {
    let (hand, m) = pose?;
    let numbers: Vec<String> = m.iter().map(f32::to_string).collect();
    Some(format!(
        "{} {}",
        if hand == Hand::Right { "R" } else { "L" },
        numbers.join(" ")
    ))
}

/// None for anything but a hand and 12 finite numbers: a damaged value puts the watch back on its default spot.
fn watch_pose_from(text: &str) -> Option<(Hand, [f32; 12])> {
    let mut parts = text.split_whitespace();
    let hand = match parts.next()? {
        "L" => Hand::Left,
        "R" => Hand::Right,
        _ => return None,
    };
    let numbers: Vec<f32> = parts
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()
        .ok()?;
    let m: [f32; 12] = numbers.try_into().ok()?;
    m.iter().all(|v| v.is_finite()).then_some((hand, m))
}

#[derive(Clone, Debug, PartialEq)]
pub struct GameTotal {
    pub app_key: String,
    pub name: String,
    pub kcal: f32,
    pub active_min: u32,
    pub seconds: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DayTotal {
    pub day: Day,
    pub kcal: f32,
    pub active_min: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub id: i64,
    pub app_key: String,
    pub app_name: String,
    pub start: i64,
    pub end: i64,
    pub kcal: f32,
    pub active_min: u32,
    pub hr_avg: Option<f32>,
    pub hr_max: Option<u16>,
}

pub struct Store {
    conn: Connection,
    open_session: Option<i64>,
    tz: fn(i64) -> i32,
}

impl Store {
    /// Opens the history, and looks after one copy of it, `sweatxr.backup.db` beside it:
    /// - Once a day the file is checked and, when sound, copied there. The copy is taken at an open, before that
    ///   day's play, so it can be a day or two behind.
    /// - A history that is gone or empty while the copy exists comes back from the copy.
    /// - A damaged history is set aside as `sweatxr.damaged-<time>.db` and the copy takes its place, or a new
    ///   history starts when there is none. While the other SweatXR process holds the file it cannot be set aside:
    ///   it is then opened as it is, as it always was, and the next start alone deals with it.
    pub fn open(path: &Path) -> Result<Self> {
        let backup = path.with_extension("backup.db");
        let damaged = |e: &rusqlite::Error| {
            matches!(
                e.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
            )
        };
        // Before anything opens it: an empty history here would be checked, found sound and copied over the backup.
        if std::fs::metadata(path).map_or(true, |m| m.len() == 0) && backup.exists() {
            tracing::warn!("the history is gone or empty: the backup takes its place");
            restore(&backup, path);
        }
        let sound = match Self::open_file(path) {
            Ok(store) => match store.kept_safe(path, &backup) {
                Ok(()) => return Ok(store),
                Err(why) => why,
            },
            Err(e) if damaged(&e) => e.to_string(),
            Err(e) => return Err(e),
        };
        tracing::warn!("the history is damaged ({sound}): set aside, the backup takes its place");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let part = |tail: &str| std::path::PathBuf::from(format!("{}{tail}", path.display()));
        let aside = |tail: &str| path.with_extension(format!("damaged-{stamp}.db{tail}"));
        // Its -wal and -shm go along (left behind, they would be read into the file that replaces it) and go first:
        // while the other SweatXR process holds the history open, Windows refuses, and nothing has moved. All of it
        // or none: a step that fails puts the earlier ones back.
        let mut moved: Vec<&str> = Vec::new();
        for tail in ["-wal", "-shm", ""] {
            if part(tail).exists() {
                if std::fs::rename(part(tail), aside(tail)).is_err() {
                    for tail in moved.into_iter().rev() {
                        let _ = std::fs::rename(aside(tail), part(tail));
                    }
                    tracing::warn!("the damaged history is in use and stays for now");
                    return Self::open_file(path);
                }
                moved.push(tail);
            }
        }
        if backup.exists() {
            restore(&backup, path);
        }
        match Self::open_file(path) {
            // The backup is unreadable too: it is set aside as well, and a new history starts.
            Err(e) if damaged(&e) => {
                for tail in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(part(tail));
                }
                let _ = std::fs::rename(&backup, path.with_extension(format!("damaged-{stamp}.backup")));
                Self::open_file(path)
            }
            opened => opened,
        }
    }

    /// The daily check and copy. Err says what is wrong with the file; anything else (a busy file, a full disk) is
    /// a warning, and the next open tries again.
    fn kept_safe(&self, path: &Path, backup: &Path) -> std::result::Result<(), String> {
        let day = std::time::Duration::from_secs(86400);
        let fresh = std::fs::metadata(backup)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age < day));
        if fresh {
            return Ok(());
        }
        match self
            .conn
            .query_row("PRAGMA quick_check(1)", [], |r| r.get::<_, String>(0))
        {
            Ok(state) if state == "ok" => {}
            Ok(state) => return Err(state),
            Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseCorrupt) => {
                return Err(e.to_string());
            }
            Err(e) => {
                tracing::warn!("the history was not checked: {e}");
                return Ok(());
            }
        }
        // Written beside it, then renamed: a copy that stopped half-way never replaces a whole one. One left by a
        // process that was ended mid-copy goes first.
        let tmp = path.with_extension(format!("backup-{}.tmp", std::process::id()));
        let start = format!(
            "{}.backup-",
            path.file_stem().unwrap_or_default().to_string_lossy()
        );
        for old in path
            .parent()
            .and_then(|d| std::fs::read_dir(d).ok())
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = old.file_name().to_string_lossy().into_owned();
            if name.starts_with(&start) && name.ends_with(".tmp") {
                let _ = std::fs::remove_file(old.path());
            }
        }
        let copied = self
            .conn
            .execute("VACUUM INTO ?1", [tmp.to_string_lossy()])
            .is_ok()
            && std::fs::rename(&tmp, backup).is_ok();
        if !copied {
            let _ = std::fs::remove_file(&tmp);
            tracing::warn!("the history was not backed up");
        }
        Ok(())
    }

    fn open_file(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        // First: the pragmas below can meet the watch or the window opening the same file.
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Self::with(conn, local_offset)
    }

    /// For tests: in-memory and with a fixed time zone.
    pub fn in_memory(tz: fn(i64) -> i32) -> Result<Self> {
        Self::with(Connection::open_in_memory()?, tz)
    }

    fn with(mut conn: Connection, tz: fn(i64) -> i32) -> Result<Self> {
        migrate(&mut conn)?;
        Ok(Self {
            conn,
            open_session: None,
            tz,
        })
    }

    pub fn day(&self, ts: i64) -> Day {
        day_of(ts, (self.tz)(ts))
    }

    /// First second of a local day. Uses the offset in force at local midnight, so the day a clock change falls
    /// on starts at the right hour too.
    pub fn day_start(&self, day: Day) -> i64 {
        let midnight_utc = i64::from(day) * 86_400;
        let guess = midnight_utc - i64::from((self.tz)(midnight_utc));
        midnight_utc - i64::from((self.tz)(guess))
    }

    pub fn profile(&self) -> Result<Profile> {
        let row = self
            .conn
            .query_row("SELECT weight_kg, height_cm, age, sex, goal_kcal, resting_hr, hand, units, auto_start, hr_device, cal_slope, cal_intercept, onboarded, panel_seen, theme, watch_pose FROM profile WHERE id = 1", [], |r| {
                let cal = match (r.get::<_, Option<f32>>(10)?, r.get::<_, Option<f32>>(11)?) {
                    (Some(slope), Some(intercept)) => Some(Calibration { slope, intercept }),
                    _ => None,
                };
                Ok(Profile {
                    weight_kg: r.get(0)?,
                    height_cm: r.get(1)?,
                    age: r.get(2)?,
                    sex: if r.get::<_, i32>(3)? == 1 { Sex::Female } else { Sex::Male },
                    goal_kcal: r.get(4)?,
                    resting_hr: r.get(5)?,
                    watch_hand: if r.get::<_, i32>(6)? == 1 { Hand::Right } else { Hand::Left },
                    units: if r.get::<_, i32>(7)? == 1 { Units::Imperial } else { Units::Metric },
                    auto_start: r.get(8)?,
                    hr_device: r.get(9)?,
                    calibration: cal,
                    onboarded: r.get(12)?,
                    panel_seen: r.get(13)?,
                    theme: r.get(14)?,
                    watch_pose: r.get::<_, Option<String>>(15)?.as_deref().and_then(watch_pose_from),
                })
            })
            .optional()?;
        Ok(row.unwrap_or_default())
    }

    pub fn save_profile(&self, p: &Profile) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO profile VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                p.weight_kg,
                p.height_cm,
                p.age,
                i32::from(p.sex == Sex::Female),
                p.goal_kcal,
                p.resting_hr,
                i32::from(p.watch_hand == Hand::Right),
                i32::from(p.units == Units::Imperial),
                p.auto_start,
                p.hr_device,
                p.calibration.map(|c| c.slope),
                p.calibration.map(|c| c.intercept),
                p.onboarded,
                p.panel_seen,
                p.theme,
                watch_pose_text(p.watch_pose),
            ],
        )?;
        Ok(())
    }

    pub fn set_app_name(&self, key: &str, name: &str) -> Result<()> {
        self.conn
            .execute("INSERT OR REPLACE INTO apps VALUES (?1, ?2)", params![key, name])?;
        Ok(())
    }

    pub fn apply(&mut self, events: &[Event]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        // Kept only once the transaction is in: after a failed save (a busy database) the open session must not
        // point at a row that was rolled back.
        let mut open = self.open_session;
        for ev in events {
            match ev {
                Event::Start { ts, app_key } => {
                    tx.execute(
                        "INSERT INTO sessions (app_key, start, end) VALUES (?1, ?2, ?2)",
                        params![app_key, ts],
                    )?;
                    open = Some(tx.last_insert_rowid());
                }
                Event::Sample(s) => {
                    // History deleted in the middle of a session (here, or from the other window while the watch
                    // tracks): what follows gets a session of its own, or it would count for the day and show on no
                    // session.
                    let live = match open {
                        Some(id) => tx
                            .query_row("SELECT 1 FROM sessions WHERE id = ?1", [id], |_| Ok(()))
                            .optional()?
                            .is_some(),
                        None => false,
                    };
                    if !live {
                        tx.execute(
                            "INSERT INTO sessions (app_key, start, end) VALUES (?1, ?2, ?2)",
                            params![s.app_key, s.ts],
                        )?;
                        open = Some(tx.last_insert_rowid());
                    }
                    tx.execute(
                        "INSERT OR REPLACE INTO samples VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![s.ts, open, s.app_key, s.intensity, s.met, s.hr, s.kcal],
                    )?;
                    if let Some(id) = open {
                        tx.execute(
                            "UPDATE sessions SET end = ?2, kcal = kcal + ?3,
                                hr_sum = hr_sum + COALESCE(?4, 0), hr_count = hr_count + (?4 IS NOT NULL),
                                hr_max = MAX(COALESCE(hr_max, 0), COALESCE(?4, 0)) WHERE id = ?1",
                            params![id, s.ts, s.kcal, s.hr],
                        )?;
                    }
                    tx.execute(
                        "INSERT INTO daily (day, app_key, kcal, seconds) VALUES (?1, ?2, ?3, 1)
                         ON CONFLICT (day, app_key) DO UPDATE SET kcal = kcal + excluded.kcal, seconds = seconds + 1",
                        params![day_of(s.ts, (self.tz)(s.ts)), s.app_key, s.kcal],
                    )?;
                }
                Event::ActiveMinute { ts, app_key } => {
                    tx.execute(
                        "INSERT INTO daily (day, app_key, active_min) VALUES (?1, ?2, 1)
                         ON CONFLICT (day, app_key) DO UPDATE SET active_min = active_min + 1",
                        params![day_of(*ts, (self.tz)(*ts)), app_key],
                    )?;
                    if let Some(id) = open {
                        tx.execute(
                            "UPDATE sessions SET active_min = active_min + 1 WHERE id = ?1",
                            [id],
                        )?;
                    }
                }
                Event::End { .. } => open = None,
            }
        }
        tx.commit()?;
        self.open_session = open;
        Ok(())
    }

    /// Per-game totals for days `from..=to`, biggest first.
    pub fn games(&self, from: Day, to: Day) -> Result<Vec<GameTotal>> {
        let mut st = self.conn.prepare_cached(
            "SELECT d.app_key, COALESCE(a.name, d.app_key), SUM(d.kcal), SUM(d.active_min), SUM(d.seconds)
             FROM daily d LEFT JOIN apps a ON a.key = d.app_key
             WHERE d.day BETWEEN ?1 AND ?2 GROUP BY d.app_key ORDER BY SUM(d.kcal) DESC",
        )?;
        st.query_map([from, to], |r| {
            Ok(GameTotal {
                app_key: r.get(0)?,
                name: r.get(1)?,
                kcal: r.get(2)?,
                active_min: r.get(3)?,
                seconds: r.get(4)?,
            })
        })?
        .collect()
    }

    /// One entry per day in `from..=to`, zero-filled.
    pub fn days(&self, from: Day, to: Day) -> Result<Vec<DayTotal>> {
        let mut st = self.conn.prepare_cached(
            "SELECT day, SUM(kcal), SUM(active_min) FROM daily WHERE day BETWEEN ?1 AND ?2 GROUP BY day",
        )?;
        let rows: Vec<DayTotal> = st
            .query_map([from, to], |r| {
                Ok(DayTotal {
                    day: r.get(0)?,
                    kcal: r.get(1)?,
                    active_min: r.get(2)?,
                })
            })?
            .collect::<Result<_>>()?;
        Ok((from..=to)
            .map(|day| {
                rows.iter().find(|t| t.day == day).copied().unwrap_or(DayTotal {
                    day,
                    kcal: 0.0,
                    active_min: 0,
                })
            })
            .collect())
    }

    /// kcal per local hour of `day`.
    pub fn hours(&self, day: Day) -> Result<[f32; 24]> {
        let start = self.day_start(day);
        let mut st = self
            .conn
            .prepare_cached("SELECT ts, kcal FROM samples WHERE ts >= ?1 AND ts < ?2")?;
        let mut out = [0.0; 24];
        for row in st.query_map([start, start + 86_400 + 3_600], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, f32>(1)?))
        })? {
            let (ts, kcal) = row?;
            if self.day(ts) == day {
                let local = ts + i64::from((self.tz)(ts));
                out[(local.rem_euclid(86_400) / 3_600) as usize] += kcal;
            }
        }
        Ok(out)
    }

    /// Consecutive days meeting the goal, ending today (or yesterday if today is not done yet).
    pub fn streak(&self, today: Day, goal_kcal: u32) -> Result<u32> {
        let days = self.days(today - 400, today)?;
        let met = |d: &DayTotal| d.kcal >= goal_kcal as f32;
        let mut it = days.iter().rev().peekable();
        if it.peek().is_some_and(|d| !met(d)) {
            it.next();
        }
        Ok(it.take_while(|d| met(d)).count() as u32)
    }

    pub fn sessions(&self, from_ts: i64, to_ts: i64) -> Result<Vec<Session>> {
        let mut st = self.conn.prepare_cached(
            "SELECT s.id, s.app_key, COALESCE(a.name, s.app_key), s.start, s.end, s.kcal, s.active_min,
                    s.hr_sum, s.hr_count, s.hr_max
             FROM sessions s LEFT JOIN apps a ON a.key = s.app_key
             WHERE s.start >= ?1 AND s.start < ?2 ORDER BY s.start",
        )?;
        st.query_map([from_ts, to_ts], |r| {
            let (sum, count): (i64, i64) = (r.get(7)?, r.get(8)?);
            Ok(Session {
                id: r.get(0)?,
                app_key: r.get(1)?,
                app_name: r.get(2)?,
                start: r.get(3)?,
                end: r.get(4)?,
                kcal: r.get(5)?,
                active_min: r.get(6)?,
                hr_avg: (count > 0).then_some(sum as f32 / count as f32),
                hr_max: r.get::<_, Option<u16>>(9)?.filter(|&m| m > 0),
            })
        })?
        .collect()
    }

    pub fn samples(&self, session_id: i64) -> Result<Vec<Sample>> {
        self.sample_query(
            "SELECT ts, app_key, intensity, met, hr, kcal FROM samples WHERE session_id = ?1 ORDER BY ts",
            session_id,
        )
    }

    pub fn samples_since(&self, from_ts: i64) -> Result<Vec<Sample>> {
        self.sample_query(
            "SELECT ts, app_key, intensity, met, hr, kcal FROM samples WHERE ts >= ?1 ORDER BY ts",
            from_ts,
        )
    }

    fn sample_query(&self, sql: &str, arg: i64) -> Result<Vec<Sample>> {
        let mut st = self.conn.prepare_cached(sql)?;
        st.query_map([arg], |r| {
            Ok(Sample {
                ts: r.get(0)?,
                app_key: r.get(1)?,
                intensity: r.get(2)?,
                met: r.get(3)?,
                hr: r.get(4)?,
                kcal: r.get(5)?,
            })
        })?
        .collect()
    }

    /// Seconds of play recorded with a heart rate, for the calibration progress line.
    pub fn hr_seconds(&self) -> Result<u32> {
        self.conn
            .query_row("SELECT COUNT(*) FROM samples WHERE hr IS NOT NULL", [], |r| {
                r.get(0)
            })
    }

    /// Wipes sessions, samples and totals; keeps the profile and game names.
    pub fn delete_history(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute_batch("DELETE FROM samples; DELETE FROM sessions; DELETE FROM daily;")?;
        tx.commit()?;
        self.open_session = None;
        // Deleted means gone: the daily copy held the history too (the next open makes a new one), and so did a
        // damaged file set aside.
        if let Some(path) = self.conn.path().filter(|p| !p.is_empty()).map(Path::new) {
            let _ = std::fs::remove_file(path.with_extension("backup.db"));
            for old in set_aside(path) {
                for tail in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(format!("{}{tail}", old.display()));
                }
            }
        }
        Ok(())
    }

    /// Seconds since local midnight of `ts`'s day, for clock times in the UI.
    pub fn local_seconds(&self, ts: i64) -> i64 {
        (ts + i64::from((self.tz)(ts))).rem_euclid(86_400)
    }

    /// (intensity, kcal/min) pairs from seconds with a heart rate, newest first.
    pub fn calibration_points(&self, limit: u32) -> Result<Vec<(f32, f32)>> {
        let mut st = self.conn.prepare_cached(
            "SELECT intensity, kcal * 60 FROM samples WHERE hr IS NOT NULL ORDER BY ts DESC LIMIT ?1",
        )?;
        st.query_map([limit], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    }
}

/// Puts the backup where the history was, whole or not at all: copied beside it, then renamed, so a copy that
/// stopped half-way never stands in for the history.
fn restore(backup: &Path, path: &Path) {
    let tmp = path.with_extension(format!("restore-{}.tmp", std::process::id()));
    if std::fs::copy(backup, &tmp)
        .and_then(|_| std::fs::rename(&tmp, path))
        .is_err()
    {
        let _ = std::fs::remove_file(&tmp);
        tracing::warn!("the backup could not be put in the history's place");
        // The history now starts empty. Marked as fresh, the backup is not replaced by that empty one today, and
        // the next start can still bring it back.
        let now = std::time::SystemTime::now();
        let _ = std::fs::File::options()
            .write(true)
            .open(backup)
            .and_then(|f| f.set_modified(now));
    }
}

/// Damaged histories set aside beside `path` (see `Store::open`), oldest first: `sweatxr.damaged-<unix time>.db`.
pub fn set_aside(path: &Path) -> Vec<std::path::PathBuf> {
    let start = format!(
        "{}.damaged-",
        path.file_stem().unwrap_or_default().to_string_lossy()
    );
    let mut found: Vec<_> = path
        .parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(&start))
                && p.extension().is_some_and(|x| x == "db")
        })
        .collect();
    found.sort();
    found
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let version = |c: &Connection| c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0));
    // The watch and the window can open an older file at the same moment: each step takes the write lock and reads
    // the version again under it, so a step runs once.
    while (version(conn)?.max(0) as usize) < MIGRATIONS.len() {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let at = version(&tx)?.max(0);
        if let Some(sql) = MIGRATIONS.get(at as usize) {
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", at + 1)?;
        }
        tx.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracker::Tracker;

    #[test]
    fn a_damaged_history_is_set_aside_and_the_backup_takes_its_place() {
        let dir = std::env::temp_dir().join(format!("sweatxr-damage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("t.db");
        let t0 = 1_800_000_000;
        let kcal = |s: &Store| s.days(s.day(t0), s.day(t0)).expect("days")[0].kcal;
        let before = {
            let mut store = Store::open(&path).expect("open");
            run(&mut store, &mut Tracker::default(), t0, 60, 0.8, "a");
            kcal(&store)
        };
        // The first open backed up an empty history; a day later the next one copies what is there now.
        std::fs::remove_file(dir.join("t.backup.db")).expect("backup made at first open");
        drop(Store::open(&path).expect("open"));
        // Cut short, as the one damaged file seen so far was.
        let bytes = std::fs::read(&path).expect("read");
        assert!(before > 0.0 && bytes.len() > 8192);
        std::fs::write(&path, &bytes[..bytes.len() / 2]).expect("cut");
        for tail in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{tail}", path.display()));
        }
        std::fs::remove_file(dir.join("t.backup.db")).expect("backup");
        std::fs::write(dir.join("t.backup.db"), &bytes).expect("old backup");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86400);
        std::fs::File::options()
            .write(true)
            .open(dir.join("t.backup.db"))
            .and_then(|f| f.set_modified(old))
            .expect("age");
        let mut store = Store::open(&path).expect("open after damage");
        assert_eq!(kcal(&store), before);
        assert_eq!(set_aside(&path).len(), 1, "the damaged file is kept");
        // Deleting the history takes the backup and the damaged file with it.
        store.delete_history().expect("delete");
        assert!(set_aside(&path).is_empty() && !dir.join("t.backup.db").exists());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_backup_outlives_a_history_that_is_gone_and_a_backup_that_is_damaged_too() {
        let dir = std::env::temp_dir().join(format!("sweatxr-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let (path, backup) = (dir.join("t.db"), dir.join("t.backup.db"));
        let t0 = 1_800_000_000;
        let kcal = |s: &Store| s.days(s.day(t0), s.day(t0)).expect("days")[0].kcal;
        let age = |file: &Path| {
            let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86400);
            std::fs::File::options()
                .write(true)
                .open(file)
                .and_then(|f| f.set_modified(old))
                .expect("age");
        };
        let before = {
            let mut store = Store::open(&path).expect("open");
            run(&mut store, &mut Tracker::default(), t0, 60, 0.8, "a");
            kcal(&store)
        };
        std::fs::remove_file(&backup).expect("first backup");
        drop(Store::open(&path).expect("open"));
        let whole = std::fs::read(&backup).expect("backup");
        // The history is gone (or emptied) and the backup is old: it comes back, and the backup is not emptied.
        for gone in [false, true] {
            for tail in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{tail}", path.display()));
            }
            if !gone {
                std::fs::write(&path, b"").expect("empty");
            }
            age(&backup);
            let store = Store::open(&path).expect("open");
            assert!(before > 0.0 && kcal(&store) == before, "gone: {gone}");
            drop(store);
            let copy = Store::open_file(&backup).expect("backup opens");
            assert_eq!(kcal(&copy), before, "the backup still holds the history");
        }
        // Both damaged: the app still starts, on a new history, and both files are kept.
        std::fs::write(&path, &whole[..whole.len() / 2]).expect("cut");
        std::fs::write(&backup, &whole[..whole.len() / 2]).expect("cut");
        for tail in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{tail}", path.display()));
        }
        age(&backup);
        let store = Store::open(&path).expect("open with both damaged");
        assert_eq!(kcal(&store), 0.0);
        assert_eq!(set_aside(&path).len(), 1);
        drop(store);
        drop(Store::open(&path).expect("and again"));
        assert_eq!(set_aside(&path).len(), 1, "no new set-aside file on each start");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_history_from_any_earlier_step_comes_up_to_date() {
        for done in 0..MIGRATIONS.len() {
            let mut conn = Connection::open_in_memory().expect("open");
            for sql in &MIGRATIONS[..done] {
                conn.execute_batch(sql).expect("step");
            }
            conn.pragma_update(None, "user_version", done as i64)
                .expect("version");
            migrate(&mut conn).unwrap_or_else(|e| panic!("from step {done}: {e}"));
        }
    }

    #[test]
    fn counting_heart_rate_seconds_reads_its_index_not_the_table() {
        let store = Store::with(Connection::open_in_memory().expect("open"), utc).expect("store");
        let plan: String = store
            .conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM samples WHERE hr IS NOT NULL",
                [],
                |r| r.get(3),
            )
            .expect("plan");
        assert!(plan.contains("samples_hr"), "{plan}");
    }

    #[test]
    fn a_clock_set_back_a_few_seconds_counts_no_second_twice() {
        let mut store = Store::with(Connection::open_in_memory().expect("open"), utc).expect("store");
        let mut tracker = Tracker::default();
        let t0 = 1_800_000_000;
        run(&mut store, &mut tracker, t0, 60, 0.8, "a");
        let day = store.day(t0);
        let kcal = |s: &Store| s.days(day, day).expect("days")[0].kcal;
        let before = kcal(&store);
        run(&mut store, &mut tracker, t0 + 55, 5, 0.8, "a");
        assert_eq!(kcal(&store), before);
    }

    fn utc(_: i64) -> i32 {
        0
    }

    fn run(store: &mut Store, tracker: &mut Tracker, from: i64, secs: i64, intensity: f32, app: &str) {
        let p = Profile::default();
        for ts in from..from + secs {
            let ev = tracker.tick(ts, intensity, None, app, &p);
            store.apply(&ev).expect("apply");
        }
    }

    #[test]
    fn totals_survive_a_kill_mid_session() {
        let dir = std::env::temp_dir().join(format!("sweatxr-kill-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("t.db");
        let _ = std::fs::remove_file(&path);
        let t0 = 1_800_000_000;
        let before = {
            let mut store = Store::open(&path).expect("open");
            let mut tracker = Tracker::new();
            run(&mut store, &mut tracker, t0, 600, 0.8, "game.a");
            let day = store.day(t0);
            store.games(day, day).expect("games")
            // Dropped without Tracker::finish: what a crash looks like.
        };
        let store = Store::open(&path).expect("reopen");
        let day = store.day(t0);
        assert_eq!(store.games(day, day).expect("games"), before);
        assert!(before[0].kcal > 30.0 && before[0].active_min >= 9, "{before:?}");
        assert_eq!(store.sessions(0, i64::MAX).expect("sessions").len(), 1);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_v1_database_keeping_data() {
        let conn = Connection::open_in_memory().expect("db");
        conn.execute_batch(MIGRATIONS[0]).expect("v1");
        conn.pragma_update(None, "user_version", 1).expect("version");
        conn.execute("INSERT INTO daily VALUES (100, 'g', 42.0, 3, 600)", [])
            .expect("row");
        let store = Store::with(conn, utc).expect("migrate");
        let v: i64 = store
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .expect("v");
        assert_eq!(v, MIGRATIONS.len() as i64);
        assert_eq!(store.days(100, 100).expect("days")[0].kcal, 42.0);
    }

    #[test]
    fn profile_round_trips() {
        let store = Store::in_memory(utc).expect("db");
        assert_eq!(store.profile().expect("default"), Profile::default());
        let p = Profile {
            sex: Sex::Female,
            hr_device: Some("AA:BB".into()),
            calibration: Some(Calibration {
                slope: 8.0,
                intercept: 1.0,
            }),
            onboarded: true,
            theme: 3,
            watch_pose: Some((
                Hand::Right,
                [
                    1.0, 0.0, 0.0, -0.04, 0.0, 0.5, -0.25, 0.0125, 0.0, 0.25, 0.5, 0.16,
                ],
            )),
            ..Profile::default()
        };
        store.save_profile(&p).expect("save");
        assert_eq!(store.profile().expect("load"), p);
        // A damaged value is the default spot, never a watch somewhere in the room.
        for bad in [
            "",
            "L 1 2 3",
            "X 0 0 0 0 0 0 0 0 0 0 0 0",
            "L 0 0 0 0 0 0 0 0 0 0 0 NaN",
        ] {
            assert_eq!(watch_pose_from(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn streak_counts_back_from_today() {
        let mut store = Store::in_memory(utc).expect("db");
        let mut tracker = Tracker::new();
        // 20 min of hard work on days 10, 11 and 12; day 13 (today) not done yet.
        for day in 10..=12 {
            run(&mut store, &mut tracker, day * 86_400 + 36_000, 1_200, 1.5, "g");
        }
        assert_eq!(store.streak(13, 150).expect("streak"), 3);
        assert_eq!(store.streak(14, 150).expect("streak"), 0);
    }

    #[test]
    fn day_boundary_uses_local_time() {
        fn plus_two(_: i64) -> i32 {
            7_200
        }
        let mut store = Store::in_memory(plus_two).expect("db");
        let mut tracker = Tracker::new();
        // 22:50 to 23:10 UTC = 00:50 to 01:10 local: all on the next local day.
        run(&mut store, &mut tracker, 100 * 86_400 + 82_200, 1_200, 1.0, "g");
        assert_eq!(store.days(100, 100).expect("d")[0].kcal, 0.0);
        assert!(store.days(101, 101).expect("d")[0].kcal > 0.0);
        let hours = store.hours(101).expect("hours");
        assert!(hours[0] > 0.0 && hours[1] > 0.0 && hours[2] == 0.0);
    }
}
