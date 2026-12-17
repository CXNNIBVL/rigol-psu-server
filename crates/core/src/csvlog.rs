//! CSV recording of V/I/P for channels marked `log = true`.
//!
//! One file per channel and UTC day, `<slot>_<CH>_<YYYY-MM-DD>.csv`, appended
//! to and flushed on every row so a crash loses at most the current row. A
//! restart on the same day continues the same file.
//!
//! Absent knowledge stays absent here too: while a supply is not answering the
//! row is still written, with empty value fields, so a gap in the readings is
//! visible in the file instead of looking like a quiet 0 V.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dp832::ChannelId;

use crate::config::Config;
use crate::model::{DeviceStatus, SystemState};

const HEADER: &str = "time_utc,unix_s,volt,curr,power,output_on,status";

struct OpenFile {
    day: String,
    out: BufWriter<File>,
}

pub struct CsvLogger {
    dir: PathBuf,
    interval: Duration,
    targets: Vec<(String, ChannelId)>,
    files: BTreeMap<(String, ChannelId), OpenFile>,
}

impl CsvLogger {
    /// `None` when no channel is marked for logging.
    pub fn from_config(config: &Config) -> Option<Self> {
        let targets: Vec<_> = config
            .supplies
            .iter()
            .flat_map(|s| {
                s.channels
                    .iter()
                    .filter(|c| c.log)
                    .filter_map(|c| c.channel_id())
                    .map(|id| (s.slot.clone(), id))
            })
            .collect();
        if targets.is_empty() {
            return None;
        }
        Some(Self {
            dir: config.log.dir.clone(),
            interval: config.log.interval(),
            targets,
            files: BTreeMap::new(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Channels being logged, as `slot/CH`.
    pub fn targets(&self) -> impl Iterator<Item = String> + '_ {
        self.targets.iter().map(|(slot, id)| format!("{slot}/{id}"))
    }

    /// Append one row per logged channel, taken from `state` and stamped `now`.
    pub fn record(&mut self, state: &SystemState, now: SystemTime) -> io::Result<()> {
        let since_epoch = now.duration_since(UNIX_EPOCH).unwrap_or_default();
        let (day, time_utc) = utc_stamp(since_epoch);
        let unix_s = format!(
            "{}.{:03}",
            since_epoch.as_secs(),
            since_epoch.subsec_millis()
        );

        std::fs::create_dir_all(&self.dir)?;

        for (slot, id) in &self.targets {
            let device = state.device(slot);
            let channel = device.and_then(|d| d.channel(*id));
            let status = match device.map(|d| &d.status) {
                Some(DeviceStatus::Online) => "online",
                Some(DeviceStatus::Offline { .. }) | None => "offline",
                Some(DeviceStatus::Quarantined { .. }) => "quarantined",
            };
            let (volt, curr, power) = match channel.and_then(|c| c.measurement) {
                Some(m) => (
                    format!("{:.4}", m.volt),
                    format!("{:.4}", m.curr),
                    format!("{:.4}", m.power),
                ),
                None => Default::default(),
            };
            let output_on = match channel.and_then(|c| c.output_on) {
                Some(true) => "1",
                Some(false) => "0",
                None => "",
            };

            let file = open_file(&mut self.files, &self.dir, slot, *id, &day)?;
            writeln!(
                file.out,
                "{time_utc},{unix_s},{volt},{curr},{power},{output_on},{status}"
            )?;
            file.out.flush()?;
        }
        Ok(())
    }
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
