//! CSV recording of V/I/P for channels with logging switched on.
//!
//! Which channels is switched from the UI and kept in the store; it reaches
//! the logger through the published state (`ChannelView::logging`), so the
//! logger needs no knowledge of the store.
//!
//! One file per channel and UTC day, `<slot>_<CH>_<YYYY-MM-DD>.csv`, appended
//! to and flushed on every row so a crash loses at most the current row. A
//! restart, or switching a channel off and on again, on the same day continues
//! the same file.
//!
//! Absent knowledge stays absent here too: while a supply is not answering the
//! row is still written, with empty value fields, so a gap in the readings is
//! visible in the file instead of looking like a quiet 0 V.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dp832::ChannelId;

use crate::model::{DeviceStatus, OfflineCode, SystemState};

const HEADER: &str = "time_utc,unix_s,volt,curr,power,output_on,status";

struct OpenFile {
    day: String,
    out: BufWriter<File>,
}

/// The longest interval the UI may set. Past an hour a CSV is the wrong tool.
pub const MAX_INTERVAL: Duration = Duration::from_secs(3600);

/// The store key of the interval.
pub const INTERVAL_KEY: &str = "log.interval_secs";

/// The log settings that change at runtime, shared between the API, which sets
/// them, and the logger thread, which reads them every row.
pub struct LogControl {
    dir: PathBuf,
    /// Faster than the measurement poll only repeats the same reading, so
    /// that is the floor.
    min_interval: Duration,
    interval: RwLock<Duration>,
}

impl LogControl {
    /// `interval` is clamped into `[min_interval, MAX_INTERVAL]`.
    pub fn new(dir: impl Into<PathBuf>, min_interval: Duration, interval: Duration) -> Self {
        Self {
            dir: dir.into(),
            min_interval,
            interval: RwLock::new(interval.clamp(min_interval, MAX_INTERVAL)),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn min_interval(&self) -> Duration {
        self.min_interval
    }

    pub fn interval(&self) -> Duration {
        *self.interval.read().unwrap()
    }

    /// Refuses, rather than clamps, an interval out of range: a value the UI
    /// sent and the server quietly changed would be a surprise.
    pub fn set_interval(&self, secs: f64) -> Result<Duration, String> {
        let min = self.min_interval.as_secs_f64();
        let max = MAX_INTERVAL.as_secs_f64();
        // a tiny tolerance, 1 / 2 Hz must be accepted as the 0.5 the UI shows
        if !(secs.is_finite() && secs >= min - 1e-9 && secs <= max) {
            return Err(format!(
                "the log interval must be between {min} s and {max} s, got {secs}"
            ));
        }
        let interval = Duration::from_secs_f64(secs).max(self.min_interval);
        *self.interval.write().unwrap() = interval;
        Ok(interval)
    }
}

pub struct CsvLogger {
    dir: PathBuf,
    files: BTreeMap<(String, ChannelId), OpenFile>,
}

impl CsvLogger {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            files: BTreeMap::new(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Append one row per channel with logging on, taken from `state` and
    /// stamped `now`. Files of channels switched off are closed.
    pub fn record(&mut self, state: &SystemState, now: SystemTime) -> io::Result<()> {
        let logged: Vec<_> = state
            .devices
            .iter()
            .flat_map(|d| d.channels.iter().filter(|c| c.logging).map(move |c| (d, c)))
            .collect();

        self.files
            .retain(|(slot, id), _| logged.iter().any(|(d, c)| d.slot == *slot && c.id == *id));
        if logged.is_empty() {
            return Ok(());
        }

        let since_epoch = now.duration_since(UNIX_EPOCH).unwrap_or_default();
        let (day, time_utc) = utc_stamp(since_epoch);
        let unix_s = format!(
            "{}.{:03}",
            since_epoch.as_secs(),
            since_epoch.subsec_millis()
        );

        std::fs::create_dir_all(&self.dir)?;

        for (device, channel) in logged {
            if !has_something_to_say(&device.status, channel.measurement.is_some()) {
                continue;
            }
            let status = match device.status {
                DeviceStatus::Online => "online",
                DeviceStatus::Offline { .. } => "offline",
                DeviceStatus::Quarantined { .. } => "quarantined",
            };
            let (volt, curr, power) = match channel.measurement {
                Some(m) => (
                    format!("{:.4}", m.volt),
                    format!("{:.4}", m.curr),
                    format!("{:.4}", m.power),
                ),
                None => Default::default(),
            };
            let output_on = match channel.output_on {
                Some(true) => "1",
                Some(false) => "0",
                None => "",
            };

            let file = open_file(&mut self.files, &self.dir, &device.slot, channel.id, &day)?;
            writeln!(
                file.out,
                "{time_utc},{unix_s},{volt},{curr},{power},{output_on},{status}"
            )?;
            file.out.flush()?;
        }
        Ok(())
    }
}

/// Whether a row is worth writing. A real outage is, as a gap; the moments at
/// startup before the first reading are not, they are no outage, just a
/// server that has not looked yet.
fn has_something_to_say(status: &DeviceStatus, measured: bool) -> bool {
    measured
        || matches!(
            status,
            DeviceStatus::Offline { code, .. } if *code != OfflineCode::NotYetContacted
        )
}

/// The open file for this channel and day, rolling over at UTC midnight.
fn open_file<'a>(
    files: &'a mut BTreeMap<(String, ChannelId), OpenFile>,
    dir: &Path,
    slot: &str,
    id: ChannelId,
    day: &str,
) -> io::Result<&'a mut OpenFile> {
    let key = (slot.to_string(), id);
    if files.get(&key).is_some_and(|f| f.day != day) {
        files.remove(&key);
    }
    if !files.contains_key(&key) {
        let path = dir.join(format!("{slot}_{id}_{day}.csv"));
        let f = OpenOptions::new().create(true).append(true).open(&path)?;
        // header only for a fresh file, a restart on the same day just appends
        let fresh = f.metadata()?.len() == 0;
        let mut out = BufWriter::new(f);
        if fresh {
            writeln!(out, "{HEADER}")?;
        }
        files.insert(
            key.clone(),
            OpenFile {
                day: day.to_string(),
                out,
            },
        );
    }
    Ok(files.get_mut(&key).unwrap())
}

/// A stretch of one channel's CSV log, column wise as the plot wants it.
/// `None` is a gap (supply not answering), never zero.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct History {
    /// Unix seconds.
    pub t: Vec<f64>,
    pub volt: Vec<Option<f64>>,
    pub curr: Vec<Option<f64>>,
    pub power: Vec<Option<f64>>,
    /// How many logged rows each point averages, 1 when nothing was thinned.
    pub rows_per_point: usize,
}

/// Read `slot`/`id` from the day files covering `since..=until`, thinned to at
/// most `max_points` by averaging runs of consecutive rows. A missing day file
/// is no error, the channel was just not logging then.
pub fn read_history(
    dir: &Path,
    slot: &str,
    id: ChannelId,
    since: SystemTime,
    until: SystemTime,
    max_points: usize,
) -> io::Result<History> {
    let since_s = since
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let until_s = until
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();

    let mut rows: Vec<(f64, [Option<f64>; 3])> = Vec::new();
    let mut day = since_s.max(0.0) as u64 / 86_400;
    let last_day = until_s.max(0.0) as u64 / 86_400;
    while day <= last_day {
        let (name, _) = utc_stamp(Duration::from_secs(day * 86_400));
        let path = dir.join(format!("{slot}_{id}_{name}.csv"));
        match std::fs::read_to_string(&path) {
            Ok(text) => rows.extend(
                text.lines()
                    .skip(1)
                    .filter_map(parse_row)
                    .filter(|(t, _)| *t >= since_s && *t <= until_s),
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        day += 1;
    }

    let per = rows.len().div_ceil(max_points.max(1)).max(1);
    let mut history = History {
        rows_per_point: per,
        ..Default::default()
    };
    for chunk in rows.chunks(per) {
        history.t.push(chunk[0].0);
        let mean = |k: usize| {
            let v: Vec<f64> = chunk.iter().filter_map(|(_, r)| r[k]).collect();
            (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
        };
        history.volt.push(mean(0));
        history.curr.push(mean(1));
        history.power.push(mean(2));
    }
    Ok(history)
}

/// `unix_s` and the three values of one CSV row, `None` for a broken row.
fn parse_row(line: &str) -> Option<(f64, [Option<f64>; 3])> {
    let mut f = line.split(',');
    let _time_utc = f.next()?;
    let t = f.next()?.parse().ok()?;
    let mut value = || f.next().map(|v| v.parse().ok());
    Some((t, [value()?, value()?, value()?]))
}

/// `("YYYY-MM-DD", "YYYY-MM-DDTHH:MM:SS.mmmZ")` for a time since the epoch.
fn utc_stamp(since_epoch: Duration) -> (String, String) {
    let secs = since_epoch.as_secs();
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    let day = format!("{y:04}-{m:02}-{d:02}");
    let time = format!(
        "{day}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60,
        since_epoch.subsec_millis()
    );
    (day, time)
}

/// Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm), so the
/// file names need no date crate.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_stamps_match_known_dates() {
        assert_eq!(utc_stamp(Duration::ZERO).1, "1970-01-01T00:00:00.000Z");
        // 2024-02-29 is a leap day, 2026-12-17 the day this was written
        assert_eq!(
            utc_stamp(Duration::from_millis(1_709_210_096_789)).1,
            "2024-02-29T12:34:56.789Z"
        );
        assert_eq!(
            utc_stamp(Duration::from_secs(1_797_551_999)).0,
            "2026-12-17"
        );
    }
}
