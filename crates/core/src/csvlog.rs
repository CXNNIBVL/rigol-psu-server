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
use std::io::{self, BufWriter, Read, Write};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dp832::ChannelId;

use crate::model::{DeviceStatus, OfflineCode, SystemState};

const HEADER: &str = "time_utc,volt,curr,power,output_on,status";

struct OpenFile {
    name: String,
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
    index: FileIndex,
}

impl LogControl {
    /// `interval` is clamped into `[min_interval, MAX_INTERVAL]`.
    pub fn new(dir: impl Into<PathBuf>, min_interval: Duration, interval: Duration) -> Self {
        Self {
            dir: dir.into(),
            min_interval,
            interval: RwLock::new(interval.clamp(min_interval, MAX_INTERVAL)),
            index: FileIndex::default(),
        }
    }

    /// The log files in the log directory, see [`FileIndex::list`].
    pub fn files(&self) -> io::Result<Vec<LogFile>> {
        self.index.list(&self.dir)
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

            let name = file_name(
                &device.slot,
                channel.id,
                &day,
                channel.log_suffix.as_deref(),
            );
            let file = open_file(&mut self.files, &self.dir, &device.slot, channel.id, &name)?;
            writeln!(
                file.out,
                "{time_utc},{volt},{curr},{power},{output_on},{status}"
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

/// The open file for this channel, rolling over to a new one at UTC midnight
/// or when the channel is switched to a file of its own.
fn open_file<'a>(
    files: &'a mut BTreeMap<(String, ChannelId), OpenFile>,
    dir: &Path,
    slot: &str,
    id: ChannelId,
    name: &str,
) -> io::Result<&'a mut OpenFile> {
    let key = (slot.to_string(), id);
    if files.get(&key).is_some_and(|f| f.name != name) {
        files.remove(&key);
    }
    if !files.contains_key(&key) {
        let f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(name))?;
        // header only for a fresh file, a restart on the same day just appends
        let fresh = f.metadata()?.len() == 0;
        let mut out = BufWriter::new(f);
        if fresh {
            writeln!(out, "{HEADER}")?;
        }
        files.insert(
            key.clone(),
            OpenFile {
                name: name.to_string(),
                out,
            },
        );
    }
    Ok(files.get_mut(&key).unwrap())
}

/// The longest name the UI may give a file.
pub const MAX_LABEL: usize = 40;

/// `<slot>_<CH>_<day>.csv`, or `<slot>_<CH>_<day>_<suffix>.csv` for a channel
/// logging to a file of its own.
pub fn file_name(slot: &str, id: ChannelId, day: &str, suffix: Option<&str>) -> String {
    match suffix {
        Some(s) => format!("{slot}_{id}_{day}_{s}.csv"),
        None => format!("{slot}_{id}_{day}.csv"),
    }
}

/// A name for a file of its own: letters, digits and `-`, at most
/// [`MAX_LABEL`]. Nothing that needs quoting in a file name or a header.
pub fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= MAX_LABEL
        && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The suffix for a file started at `now`: the UTC time, `HHMMSS`, and the
/// label if there is one, `HHMMSS_<label>`.
pub fn new_suffix(now: SystemTime, label: Option<&str>) -> Result<String, String> {
    let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() % 86_400;
    let time = format!("{:02}{:02}{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    match label.map(str::trim).filter(|l| !l.is_empty()) {
        None => Ok(time),
        Some(l) if valid_label(l) => Ok(format!("{time}_{l}")),
        Some(l) => Err(format!(
            "`{l}` is no file name: use letters, digits and -, at most {MAX_LABEL}"
        )),
    }
}

/// A log file name taken apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedName {
    pub slot: String,
    pub channel: ChannelId,
    pub day: String,
    pub suffix: Option<String>,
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

    let first_day = since_s.max(0.0) as u64 / 86_400;
    let last_day = until_s.max(0.0) as u64 / 86_400;
    let days: Vec<String> = (first_day..=last_day)
        .map(|d| utc_stamp(Duration::from_secs(d * 86_400)).0)
        .collect();

    // every file of the channel on those days: the plain day file and the
    // ones started with "New file", packed or not
    let mut rows: Vec<(f64, [Option<f64>; 3])> = Vec::new();
    for f in scan(dir)? {
        let p = &f.parsed;
        if p.slot != slot || p.channel != id || !days.contains(&p.day) {
            continue;
        }
        rows.extend(
            f.text(dir)?
                .lines()
                .skip(1)
                .filter_map(parse_row)
                .filter(|(t, _)| *t >= since_s && *t <= until_s),
        );
    }
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));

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

/// One log file, as the file list shows it: which data, how much of it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LogFile {
    pub name: String,
    pub slot: String,
    pub channel: ChannelId,
    /// `YYYY-MM-DD`, UTC.
    pub day: String,
    /// `HHMMSS` or `HHMMSS_<label>` for a file started with "New file", `None`
    /// for the plain day file.
    pub suffix: Option<String>,
    /// On disk, so packed for a compressed file.
    pub size_bytes: u64,
    /// Lies on disk as `.csv.gz`. Downloads come unpacked all the same.
    pub compressed: bool,
    /// Data rows, the header not counted.
    pub rows: usize,
    /// Unix seconds of the first and last row, `None` for an empty file.
    pub first: Option<f64>,
    pub last: Option<f64>,
}

/// Whether `name` is a log file name this server writes, and nothing that
/// could reach outside the log directory: `<slot>_<CH>_<YYYY-MM-DD>.csv`, or
/// with `_<HHMMSS>` or `_<HHMMSS>_<label>` after the day.
pub fn parse_file_name(name: &str) -> Option<ParsedName> {
    let stem = name.strip_suffix(".csv")?;
    // the slot may hold `_` itself, so find the channel by what follows it
    let mut from = 0;
    while let Some(i) = stem[from..].find("_CH").map(|i| i + from) {
        if let Some(parsed) = parse_at(stem, i) {
            return Some(parsed);
        }
        from = i + 1;
    }
    None
}

fn parse_at(stem: &str, at: usize) -> Option<ParsedName> {
    let slot = &stem[..at];
    let rest = &stem[at + 1..];
    let channel: ChannelId = rest.get(..3)?.parse().ok()?;
    // only the canonical spelling, `CH1`, so one file has one name
    if rest.get(..3)? != channel.as_scpi() {
        return None;
    }
    let rest = rest.get(3..)?.strip_prefix('_')?;
    let day = rest.get(..10)?;
    let rest = rest.get(10..)?;

    let slot_ok = !slot.is_empty()
        && slot
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let b = day.as_bytes();
    let day_ok = b.iter().enumerate().all(|(i, c)| match i {
        4 | 7 => *c == b'-',
        _ => c.is_ascii_digit(),
    });
    let suffix = match rest {
        "" => None,
        r => {
            let s = r.strip_prefix('_')?;
            let (time, label) = match s.split_once('_') {
                Some((t, l)) => (t, Some(l)),
                None => (s, None),
            };
            let time_ok = time.len() == 6 && time.bytes().all(|c| c.is_ascii_digit());
            if !time_ok || label.is_some_and(|l| !valid_label(l)) {
                return None;
            }
            Some(s.to_string())
        }
    };
    (slot_ok && day_ok).then(|| ParsedName {
        slot: slot.to_string(),
        channel,
        day: day.to_string(),
        suffix,
    })
}

/// Read a log file, `name` checked with [`parse_file_name`] first. A
/// compressed file is handed out unpacked, under the same `.csv` name.
pub fn read_file(dir: &Path, name: &str) -> io::Result<Vec<u8>> {
    if parse_file_name(name).is_none() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no such log file"));
    }
    match std::fs::read(dir.join(name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut out = Vec::new();
            GzDecoder::new(File::open(dir.join(format!("{name}.gz")))?).read_to_end(&mut out)?;
            Ok(out)
        }
        other => other,
    }
}

/// A log file on disk: the `.csv` name the API uses, and whether it lies there
/// as `.csv` or as `.csv.gz`.
struct OnDisk {
    name: String,
    parsed: ParsedName,
    compressed: bool,
    meta: std::fs::Metadata,
}

impl OnDisk {
    fn path(&self, dir: &Path) -> PathBuf {
        if self.compressed {
            dir.join(format!("{}.gz", self.name))
        } else {
            dir.join(&self.name)
        }
    }

    fn text(&self, dir: &Path) -> io::Result<String> {
        let mut text = String::new();
        if self.compressed {
            GzDecoder::new(File::open(self.path(dir))?).read_to_string(&mut text)?;
        } else {
            File::open(self.path(dir))?.read_to_string(&mut text)?;
        }
        Ok(text)
    }
}

/// Every log file in `dir`. Should a crash have left a file both packed and
/// unpacked, the unpacked one counts: it is the one that was being written.
fn scan(dir: &Path) -> io::Result<Vec<OnDisk>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut found: BTreeMap<String, OnDisk> = BTreeMap::new();
    for entry in entries {
        let entry = entry?;
        let file = entry.file_name().to_string_lossy().into_owned();
        let (name, compressed) = match file.strip_suffix(".gz") {
            Some(n) => (n.to_string(), true),
            None => (file, false),
        };
        let Some(parsed) = parse_file_name(&name) else {
            continue;
        };
        let meta = entry.metadata()?;
        if !meta.is_file() || (compressed && found.contains_key(&name)) {
            continue;
        }
        found.insert(
            name.clone(),
            OnDisk {
                name,
                parsed,
                compressed,
                meta,
            },
        );
    }
    Ok(found.into_values().collect())
}

/// Pack every file nobody writes to any more: days before `today`, and files
/// a "New file" has taken over from. Today's day file stays as it is, because
/// switching "Log" off and on writes there again. `active` are the files the
/// logger writes to now; a file written less than `min_age` ago is left alone
/// too, so nothing is packed under a row that is still on its way.
///
/// Packing goes through a temporary file and a rename, so a crash leaves the
/// unpacked file, never half of a packed one. Returns the packed names.
pub fn compress_finished(
    dir: &Path,
    active: &[String],
    today: &str,
    min_age: Duration,
) -> io::Result<Vec<String>> {
    let now = SystemTime::now();
    let mut packed = Vec::new();
    for f in scan(dir)? {
        let settled = f
            .meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= min_age);
        let todays_day_file = f.parsed.day == today && f.parsed.suffix.is_none();
        if f.compressed || active.contains(&f.name) || todays_day_file || !settled {
            continue;
        }
        let raw = dir.join(&f.name);
        let gz = dir.join(format!("{}.gz", f.name));
        let tmp = dir.join(format!("{}.gz.tmp", f.name));
        {
            let mut enc = GzEncoder::new(File::create(&tmp)?, Compression::default());
            io::copy(&mut File::open(&raw)?, &mut enc)?;
            enc.finish()?.sync_all()?;
        }
        std::fs::rename(&tmp, &gz)?;
        std::fs::remove_file(&raw)?;
        packed.push(f.name);
    }
    Ok(packed)
}

/// Rows and time span of one file.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Summary {
    rows: usize,
    first: Option<f64>,
    last: Option<f64>,
}

fn summarize(text: &str) -> Summary {
    let mut lines = text.lines().skip(1).filter(|l| !l.is_empty());
    let time = |l: &str| l.split(',').next().and_then(parse_utc);
    let first = lines.next();
    let mut rows = usize::from(first.is_some());
    let mut last = first;
    for l in lines {
        rows += 1;
        last = Some(l);
    }
    Summary {
        rows,
        first: first.and_then(time),
        last: last.and_then(time),
    }
}

/// The file list, with rows and time span remembered per file: counting them
/// means reading the file, and only today's files still change.
#[derive(Default)]
pub struct FileIndex {
    seen: Mutex<BTreeMap<String, (u64, SystemTime, bool, Summary)>>,
}

impl FileIndex {
    /// Every log file in `dir`, newest day first. A missing directory is an
    /// empty list, nothing has been logged yet.
    pub fn list(&self, dir: &Path) -> io::Result<Vec<LogFile>> {
        let mut seen = self.seen.lock().unwrap();
        let mut files = Vec::new();
        for f in scan(dir)? {
            let modified = f.meta.modified().unwrap_or(UNIX_EPOCH);
            let len = f.meta.len();
            let summary = match seen.get(&f.name) {
                Some((l, at, c, s)) if *l == len && *at == modified && *c == f.compressed => *s,
                _ => {
                    let s = summarize(&f.text(dir)?);
                    seen.insert(f.name.clone(), (len, modified, f.compressed, s));
                    s
                }
            };
            files.push(LogFile {
                name: f.name,
                slot: f.parsed.slot,
                channel: f.parsed.channel,
                day: f.parsed.day,
                suffix: f.parsed.suffix,
                size_bytes: len,
                compressed: f.compressed,
                rows: summary.rows,
                first: summary.first,
                last: summary.last,
            });
        }
        // forget files that are gone
        seen.retain(|name, _| files.iter().any(|f| f.name == *name));
        files.sort_by(|a, b| {
            b.day
                .cmp(&a.day)
                .then_with(|| a.slot.cmp(&b.slot))
                .then_with(|| a.channel.cmp(&b.channel))
                .then_with(|| a.suffix.cmp(&b.suffix))
        });
        Ok(files)
    }
}

/// The time as unix seconds and the three values of one CSV row, `None` for
/// a broken row.
fn parse_row(line: &str) -> Option<(f64, [Option<f64>; 3])> {
    let mut f = line.split(',');
    let t = parse_utc(f.next()?)?;
    let mut value = || f.next().map(|v| v.parse().ok());
    Some((t, [value()?, value()?, value()?]))
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ`, as the rows carry it, to unix seconds.
fn parse_utc(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    if b.len() != 24 || b[10] != b'T' || b[23] != b'Z' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let days = days_from_civil(num(0..4)?, num(5..7)? as u32, num(8..10)? as u32);
    let secs = days * 86_400 + num(11..13)? * 3600 + num(14..16)? * 60 + num(17..19)?;
    Some(secs as f64 + num(20..23)? as f64 / 1000.0)
}

/// `YYYY-MM-DD` of `t` in UTC, the day part of the file names.
pub fn utc_day(t: SystemTime) -> String {
    utc_stamp(t.duration_since(UNIX_EPOCH).unwrap_or_default()).0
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

/// A civil date to days since 1970-01-01, the inverse of [`civil_from_days`].
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = i64::from((m + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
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
    fn utc_stamps_parse_back() {
        for ms in [0u64, 1_709_210_096_789, 1_797_551_999_500] {
            let (_, text) = utc_stamp(Duration::from_millis(ms));
            assert_eq!(parse_utc(&text), Some(ms as f64 / 1000.0), "{text}");
        }
        assert_eq!(parse_utc("2026-12-17 12:00:00.000Z"), None);
        assert_eq!(parse_utc("1797508873.700"), None);
    }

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
