//! The CSV log: one file per channel and day, gaps written as gaps.

use std::time::{Duration, UNIX_EPOCH};

use dp832::{ChannelId, Measurement};
use psu_core::{Config, CsvLogger, DeviceStatus, OfflineCode, Supervisor, SystemState};

fn config(dir: &std::path::Path) -> Config {
    let text = format!(
        r#"
bind = "127.0.0.1:8080"

[log]
dir = "{}"

[[psu]]
slot = "psu1"
device = "/dev/rigol-psu1"
label = "Bench Left"
serial = "DP8A0001"

  [[psu.channel]]
  id = "CH1"
  max_volt = 5.5
  max_curr = 2.0
  log = true

  [[psu.channel]]
  id = "CH2"
  max_volt = 15.0
  max_curr = 3.0

  [[psu.channel]]
  id = "CH3"
  max_volt = 5.0
  max_curr = 3.0
"#,
        dir.display()
    );
    Config::parse(&text, "test.toml").unwrap()
}

/// The initial state of `config`, as the supervisor publishes it before any
/// supply has answered.
fn state(config: &Config) -> SystemState {
    let supervisor = Supervisor::start(config, |_| Err::<dp832::SimulatedDp832, _>("no hardware"));
    supervisor.snapshot()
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

// 2026-12-17T23:59:59Z
const LAST_SECOND: u64 = 1_797_551_999;

#[test]
fn nothing_marked_means_no_logger() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(dir.path());
    for supply in &mut config.supplies {
        for channel in &mut supply.channels {
            channel.log = false;
        }
    }
    assert!(CsvLogger::from_config(&config).is_none());
}

#[test]
fn writes_marked_channels_only_and_rolls_over_at_utc_midnight() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let mut logger = CsvLogger::from_config(&config).unwrap();
    assert_eq!(logger.targets().collect::<Vec<_>>(), ["psu1/CH1"]);

    let mut s = state(&config);
    online(&mut s, 16.0, 0.25);
    let t = UNIX_EPOCH + Duration::from_millis(LAST_SECOND * 1000 + 500);
    logger.record(&s, t).unwrap();
    logger.record(&s, t + Duration::from_secs(1)).unwrap();

    let day1 = std::fs::read_to_string(dir.path().join("psu1_CH1_2026-12-17.csv")).unwrap();
    assert_eq!(
        day1,
        "time_utc,unix_s,volt,curr,power,output_on,status\n\
         2026-12-17T23:59:59.500Z,1797551999.500,16.0000,0.2500,4.0000,1,online\n"
    );
    let day2 = std::fs::read_to_string(dir.path().join("psu1_CH1_2026-12-18.csv")).unwrap();
    assert_eq!(day2.lines().count(), 2, "fresh file, fresh header");

    let files = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(files, 2, "CH2 and CH3 are not marked");
}

#[test]
fn an_unanswering_supply_is_logged_as_a_gap_not_as_zero() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let mut logger = CsvLogger::from_config(&config).unwrap();

    let mut s = state(&config);
    s.device_mut("psu1").unwrap().status = DeviceStatus::Offline {
        code: OfflineCode::Timeout,
        message: "timed out".into(),
    };
    logger
        .record(&s, UNIX_EPOCH + Duration::from_secs(LAST_SECOND))
        .unwrap();

    let text = std::fs::read_to_string(dir.path().join("psu1_CH1_2026-12-17.csv")).unwrap();
    assert_eq!(
        text.lines().nth(1).unwrap(),
        "2026-12-17T23:59:59.000Z,1797551999.000,,,,,offline"
    );
}

#[test]
fn a_restart_appends_without_a_second_header() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let mut s = state(&config);
    online(&mut s, 5.0, 1.0);
    let t = UNIX_EPOCH + Duration::from_secs(LAST_SECOND - 10);

    CsvLogger::from_config(&config)
        .unwrap()
        .record(&s, t)
        .unwrap();
    CsvLogger::from_config(&config)
        .unwrap()
        .record(&s, t)
        .unwrap();

    let text = std::fs::read_to_string(dir.path().join("psu1_CH1_2026-12-17.csv")).unwrap();
    assert_eq!(text.lines().count(), 3);
    assert_eq!(text.matches("time_utc").count(), 1);
}
