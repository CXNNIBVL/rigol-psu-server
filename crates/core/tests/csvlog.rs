//! The CSV log: one file per channel and day, gaps written as gaps, only the
//! channels switched on.

use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use dp832::{ChannelId, Measurement};
use psu_core::{
    compress_finished, new_suffix, parse_file_name, read_file, read_history, Config, CsvLogger,
    DeviceStatus, FileIndex, LoggedChannel, OfflineCode, Supervisor, SystemState,
};

const CONFIG: &str = r#"
bind = "127.0.0.1:8080"

[[psu]]
slot = "psu1"
device = "/dev/rigol-psu1"
label = "Bench Left"
serial = "DP8A0001"

  [[psu.channel]]
  id = "CH1"
  max_volt = 5.5
  max_curr = 2.0

  [[psu.channel]]
  id = "CH2"
  max_volt = 15.0
  max_curr = 3.0

  [[psu.channel]]
  id = "CH3"
  max_volt = 5.0
  max_curr = 3.0
"#;

/// The initial state, as the supervisor publishes it before any supply has
/// answered, with CH1 switched to logging.
fn state() -> SystemState {
    let config = Config::parse(CONFIG, "test.toml").unwrap();
    let supervisor = Supervisor::start(&config, |_| Err::<dp832::SimulatedDp832, _>("no hardware"));
    supervisor.set_logging(&[LoggedChannel {
        slot: "psu1".into(),
        channel: ChannelId::Ch1,
        suffix: None,
    }]);
    supervisor.snapshot()
}

fn logger(dir: &Path) -> CsvLogger {
    CsvLogger::new(dir)
}

fn online(state: &mut SystemState, volt: f64, curr: f64) {
    let device = state.device_mut("psu1").unwrap();
    device.status = DeviceStatus::Online;
    let ch = device.channel_mut(ChannelId::Ch1).unwrap();
    ch.measurement = Some(Measurement {
        volt,
        curr,
        power: volt * curr,
    });
    ch.output_on = Some(true);
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap()
}

// 2026-12-17T23:59:59Z
const LAST_SECOND: u64 = 1_797_551_999;

#[test]
fn nothing_switched_on_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let log_dir = dir.path().join("log");
    let mut s = state();
    s.device_mut("psu1")
        .unwrap()
        .channel_mut(ChannelId::Ch1)
        .unwrap()
        .logging = false;

    logger(&log_dir)
        .record(&s, UNIX_EPOCH + Duration::from_secs(LAST_SECOND))
        .unwrap();
    assert!(!log_dir.exists(), "not even the directory is created");
}

#[test]
fn writes_switched_on_channels_only_and_rolls_over_at_utc_midnight() {
    let dir = tempfile::tempdir().unwrap();
    let mut logger = logger(dir.path());

    let mut s = state();
    online(&mut s, 16.0, 0.25);
    let t = UNIX_EPOCH + Duration::from_millis(LAST_SECOND * 1000 + 500);
    logger.record(&s, t).unwrap();
    logger.record(&s, t + Duration::from_secs(1)).unwrap();

    assert_eq!(
        read(dir.path(), "psu1_CH1_2026-12-17.csv"),
        "time_utc,volt,curr,power,output_on,status\n\
         2026-12-17T23:59:59.500Z,16.0000,0.2500,4.0000,1,online\n"
    );
    let day2 = read(dir.path(), "psu1_CH1_2026-12-18.csv");
    assert_eq!(day2.lines().count(), 2, "fresh file, fresh header");

    let files = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(files, 2, "CH2 and CH3 are not switched on");
}

#[test]
fn an_unanswering_supply_is_logged_as_a_gap_not_as_zero() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = state();
    s.device_mut("psu1").unwrap().status = DeviceStatus::Offline {
        code: OfflineCode::Timeout,
        message: "timed out".into(),
    };
    logger(dir.path())
        .record(&s, UNIX_EPOCH + Duration::from_secs(LAST_SECOND))
        .unwrap();

    assert_eq!(
        read(dir.path(), "psu1_CH1_2026-12-17.csv")
            .lines()
            .nth(1)
            .unwrap(),
        "2026-12-17T23:59:59.000Z,,,,,offline"
    );
}

#[test]
fn switching_off_and_on_or_restarting_appends_without_a_second_header() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = state();
    online(&mut s, 5.0, 1.0);
    let t = UNIX_EPOCH + Duration::from_secs(LAST_SECOND - 10);

    let mut first = logger(dir.path());
    first.record(&s, t).unwrap();

    let mut off = s.clone();
    off.device_mut("psu1")
        .unwrap()
        .channel_mut(ChannelId::Ch1)
        .unwrap()
        .logging = false;
    first.record(&off, t + Duration::from_secs(1)).unwrap();
    first.record(&s, t + Duration::from_secs(2)).unwrap();

    // a restart is a fresh logger on the same directory
    logger(dir.path())
        .record(&s, t + Duration::from_secs(3))
        .unwrap();

    let text = read(dir.path(), "psu1_CH1_2026-12-17.csv");
    assert_eq!(text.matches("time_utc").count(), 1);
    assert_eq!(
        text.lines().count(),
        4,
        "header and three rows, none while off"
    );
}

#[test]
fn nothing_is_written_before_the_first_reading() {
    let dir = tempfile::tempdir().unwrap();
    let mut logger = logger(dir.path());
    let t = UNIX_EPOCH + Duration::from_secs(LAST_SECOND - 10);

    // not yet contacted, as the supervisor starts out
    let mut s = state();
    s.device_mut("psu1").unwrap().status = DeviceStatus::Offline {
        code: OfflineCode::NotYetContacted,
        message: "not yet contacted".into(),
    };
    logger.record(&s, t).unwrap();
    // answering, but not measured yet
    s.device_mut("psu1").unwrap().status = DeviceStatus::Online;
    logger.record(&s, t + Duration::from_secs(1)).unwrap();
    assert!(
        std::fs::read_dir(dir.path()).unwrap().next().is_none(),
        "no file for rows that say nothing"
    );

    online(&mut s, 5.0, 1.0);
    logger.record(&s, t + Duration::from_secs(2)).unwrap();
    let text = read(dir.path(), "psu1_CH1_2026-12-17.csv");
    assert_eq!(text.lines().count(), 2);
    assert!(text.lines().nth(1).unwrap().contains(",5.0000,"));
}

#[test]
fn history_spans_day_files_keeps_gaps_and_thins_by_averaging() {
    let dir = tempfile::tempdir().unwrap();
    let mut logger = logger(dir.path());
    let start = UNIX_EPOCH + Duration::from_secs(LAST_SECOND - 2);

    // four rows over midnight, the third one a real outage
    let mut s = state();
    for (i, volt) in [1.0, 3.0, f64::NAN, 5.0].into_iter().enumerate() {
        if volt.is_nan() {
            s.device_mut("psu1").unwrap().status = DeviceStatus::Offline {
                code: OfflineCode::Timeout,
                message: "x".into(),
            };
            let ch = s
                .device_mut("psu1")
                .unwrap()
                .channel_mut(ChannelId::Ch1)
                .unwrap();
            ch.measurement = None;
        } else {
            online(&mut s, volt, 1.0);
        }
        logger
            .record(&s, start + Duration::from_secs(i as u64))
            .unwrap();
    }
    assert!(dir.path().join("psu1_CH1_2026-12-18.csv").exists());

    let until = start + Duration::from_secs(10);
    let all = read_history(dir.path(), "psu1", ChannelId::Ch1, start, until, 100).unwrap();
    assert_eq!(all.t.len(), 4);
    assert_eq!(all.volt, [Some(1.0), Some(3.0), None, Some(5.0)]);
    assert_eq!(all.rows_per_point, 1);

    let thin = read_history(dir.path(), "psu1", ChannelId::Ch1, start, until, 2).unwrap();
    assert_eq!(thin.rows_per_point, 2);
    // the gap does not drag the mean down, it is left out
    assert_eq!(thin.volt, [Some(2.0), Some(5.0)]);

    let later = start + Duration::from_secs(1);
    let tail = read_history(dir.path(), "psu1", ChannelId::Ch1, later, until, 100).unwrap();
    assert_eq!(tail.t.len(), 3, "rows before `since` are left out");

    let none = read_history(dir.path(), "psu2", ChannelId::Ch1, start, until, 100).unwrap();
    assert!(
        none.t.is_empty(),
        "a channel that never logged is just empty"
    );
}

#[test]
fn only_log_file_names_are_accepted() {
    let p = parse_file_name("psu1_CH1_2026-12-17.csv").unwrap();
    assert_eq!(
        (p.slot.as_str(), p.channel, p.day.as_str(), p.suffix),
        ("psu1", ChannelId::Ch1, "2026-12-17", None)
    );
    let p = parse_file_name("bench_left_CH3_2026-01-02_143005_ttc-test.csv").unwrap();
    assert_eq!(p.slot, "bench_left");
    assert_eq!(p.suffix.as_deref(), Some("143005_ttc-test"));
    assert_eq!(
        parse_file_name("psu1_CH2_2026-12-17_090000.csv")
            .unwrap()
            .suffix
            .as_deref(),
        Some("090000")
    );
    for bad in [
        "../data.db",
        "psu1_CH1_2026-12-17.csv/../../x",
        "../psu1_CH1_2026-12-17.csv",
        "psu1_CH4_2026-12-17.csv",
        "psu1_ch1_2026-12-17.csv",
        "psu1_CH1_2026-12-1.csv",
        "psu1_CH1_2026-12-17.txt",
        "psu1_CH1_2026-12-17_1430.csv",
        "psu1_CH1_2026-12-17_143005_a b.csv",
        "psu1_CH1_2026-12-17_143005_../x.csv",
        "psu1_CH1_2026-12-17_143005_.csv",
        "_CH1_2026-12-17.csv",
        "data.db",
    ] {
        assert_eq!(parse_file_name(bad), None, "{bad}");
    }
}

#[test]
fn a_new_file_is_named_after_its_utc_start_and_label() {
    let t = UNIX_EPOCH + Duration::from_secs(LAST_SECOND - 3 * 3600 - 59);
    assert_eq!(new_suffix(t, None).unwrap(), "205900");
    assert_eq!(new_suffix(t, Some("  ")).unwrap(), "205900");
    assert_eq!(new_suffix(t, Some("ttc-test")).unwrap(), "205900_ttc-test");
    for bad in ["a b", "x/y", "ä", &"x".repeat(41)] {
        assert!(new_suffix(t, Some(bad)).is_err(), "{bad}");
    }
}

#[test]
fn a_new_file_takes_the_rows_from_then_on_and_the_plot_reads_both() {
    let dir = tempfile::tempdir().unwrap();
    let mut logger = logger(dir.path());
    let t = UNIX_EPOCH + Duration::from_secs(LAST_SECOND - 100);
    let mut s = state();
    online(&mut s, 5.0, 1.0);
    logger.record(&s, t).unwrap();
    logger.record(&s, t + Duration::from_secs(1)).unwrap();

    s.device_mut("psu1")
        .unwrap()
        .channel_mut(ChannelId::Ch1)
        .unwrap()
        .log_suffix = Some("235741_run".into());
    online(&mut s, 7.0, 1.0);
    logger.record(&s, t + Duration::from_secs(2)).unwrap();

    assert_eq!(
        read(dir.path(), "psu1_CH1_2026-12-17.csv").lines().count(),
        3
    );
    let own = read(dir.path(), "psu1_CH1_2026-12-17_235741_run.csv");
    assert_eq!(own.lines().count(), 2, "own header, one row");

    let h = read_history(
        dir.path(),
        "psu1",
        ChannelId::Ch1,
        t,
        t + Duration::from_secs(10),
        100,
    )
    .unwrap();
    assert_eq!(
        h.volt,
        [Some(5.0), Some(5.0), Some(7.0)],
        "both files, in time order"
    );
}

#[test]
fn lists_log_files_newest_day_first_with_rows_and_span() {
    let dir = tempfile::tempdir().unwrap();
    let index = FileIndex::default();
    assert!(index.list(&dir.path().join("missing")).unwrap().is_empty());

    let mut logger = logger(dir.path());
    let mut s = state();
    online(&mut s, 5.0, 1.0);
    let t = UNIX_EPOCH + Duration::from_secs(LAST_SECOND - 10);
    for i in 0..3 {
        logger.record(&s, t + Duration::from_secs(i)).unwrap();
    }
    std::fs::write(dir.path().join("psu1_CH1_2026-12-16.csv"), "time_utc\n").unwrap();
    std::fs::write(dir.path().join("notes.txt"), "x").unwrap();

    let files = index.list(dir.path()).unwrap();
    let names: Vec<_> = files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names,
        ["psu1_CH1_2026-12-17.csv", "psu1_CH1_2026-12-16.csv"]
    );
    let today = &files[0];
    assert_eq!(today.rows, 3);
    assert_eq!(today.last.unwrap() - today.first.unwrap(), 2.0);
    assert_eq!(files[1].rows, 0, "a header alone is no data");
    assert_eq!(files[1].first, None);

    // a file that grew is counted again, not served from what was remembered
    logger.record(&s, t + Duration::from_secs(3)).unwrap();
    assert_eq!(index.list(dir.path()).unwrap()[0].rows, 4);

    assert!(read_file(dir.path(), "notes.txt").is_err());
    assert!(read_file(dir.path(), "../psu1_CH1_2026-12-17.csv").is_err());
    assert!(read_file(dir.path(), "psu1_CH1_2026-12-17.csv").is_ok());
}

#[test]
fn finished_files_are_packed_and_still_read_listed_and_downloaded() {
    let dir = tempfile::tempdir().unwrap();
    let mut logger = logger(dir.path());
    let mut s = state();
    online(&mut s, 5.0, 1.0);
    // yesterday's day file, today's day file, and a file "New file" replaced
    let yesterday = UNIX_EPOCH + Duration::from_secs(LAST_SECOND - 86_400 - 100);
    let today = UNIX_EPOCH + Duration::from_secs(LAST_SECOND - 100);
    for i in 0..3 {
        logger
            .record(&s, yesterday + Duration::from_secs(i))
            .unwrap();
        logger.record(&s, today + Duration::from_secs(i)).unwrap();
    }
    let ch = |s: &mut SystemState| {
        s.device_mut("psu1")
            .unwrap()
            .channel_mut(ChannelId::Ch1)
            .unwrap()
            .log_suffix = Some("235800_old".into());
    };
    ch(&mut s);
    logger.record(&s, today + Duration::from_secs(10)).unwrap();
    let raw_yesterday = read(dir.path(), "psu1_CH1_2026-12-16.csv");

    // the logger now on a newer file; no minimum age, the test has no minute
    let active = vec!["psu1_CH1_2026-12-17_235900_new.csv".to_string()];
    let pack = || compress_finished(dir.path(), &active, "2026-12-17", Duration::ZERO);
    let mut packed = pack().unwrap();
    packed.sort();
    assert_eq!(
        packed,
        [
            "psu1_CH1_2026-12-16.csv",
            "psu1_CH1_2026-12-17_235800_old.csv"
        ],
        "today's day file stays, switching Log back on writes there"
    );
    assert!(dir.path().join("psu1_CH1_2026-12-16.csv.gz").exists());
    assert!(!dir.path().join("psu1_CH1_2026-12-16.csv").exists());
    assert!(dir.path().join("psu1_CH1_2026-12-17.csv").exists());

    // the download is the unpacked file, byte for byte
    assert_eq!(
        read_file(dir.path(), "psu1_CH1_2026-12-16.csv").unwrap(),
        raw_yesterday.as_bytes()
    );
    let files = FileIndex::default().list(dir.path()).unwrap();
    let y = files.iter().find(|f| f.day == "2026-12-16").unwrap();
    assert!(y.compressed);
    assert_eq!(y.rows, 3);
    let h = read_history(
        dir.path(),
        "psu1",
        ChannelId::Ch1,
        yesterday,
        today + Duration::from_secs(20),
        1000,
    )
    .unwrap();
    assert_eq!(h.t.len(), 7, "packed and unpacked files alike");

    // a second run finds nothing more to do
    assert!(pack().unwrap().is_empty());

    // the minimum age holds back a file written just now
    std::fs::write(dir.path().join("psu2_CH1_2026-12-01.csv"), "time_utc\n").unwrap();
    let held = compress_finished(dir.path(), &[], "2026-12-17", Duration::from_secs(60));
    assert!(held.unwrap().is_empty());
}
