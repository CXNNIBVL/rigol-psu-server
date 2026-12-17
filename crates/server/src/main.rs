//! Entry point.
//!
//! Startup is deliberately fail-closed on configuration and fail-soft on
//! hardware: a missing or invalid config file stops the server, because running
//! with limits weaker than the operator intended is worse than not running at
//! all; but a supply that cannot be opened only marks that supply offline,
//! because refusing to boot over one switched-off unit takes the whole bench
//! down.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use dp832::{Transport, UsbTmcTransport};
use psu_core::{stale_claims, Config, CsvLogger, LogControl, Store, Supervisor};
use tracing_subscriber::EnvFilter;

use server::routes::{self, AppState};

#[cfg(feature = "simulation")]
use server::simulation;

/// How long to wait on a supply before declaring it unresponsive.
const INSTRUMENT_TIMEOUT: Duration = Duration::from_secs(3);

/// Where presets and profiles live when nobody says otherwise.
const DEFAULT_DATABASE: &str = "/var/lib/rigol-psu/data.db";

#[derive(Parser, Debug)]
#[command(
    name = "rigol-psu-server",
    about = "Bench control for Rigol DP832 supplies"
)]
struct Args {
    /// Path to the operator configuration file.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Override the configured listen address.
    #[arg(long, value_name = "ADDR")]
    bind: Option<SocketAddr>,

    /// Where presets and profiles are stored [default: /var/lib/rigol-psu/data.db].
    ///
    /// Under `--simulate` there is no default and the store is kept in memory;
    /// give a path here to keep what a simulated run creates.
    #[arg(long, value_name = "PATH")]
    database: Option<PathBuf>,

    /// Run against N simulated supplies instead of hardware. Development only.
    #[cfg(feature = "simulation")]
    #[arg(long, value_name = "N")]
    simulate: Option<usize>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let simulated = simulate_count(&args);

    let mut config = match (&args.config, simulated) {
        (Some(path), _) => Config::load(path)?,
        (None, Some(n)) => {
            tracing::warn!("running against {n} simulated supplies; no hardware will be touched");
            Config::parse(&synthetic_config(n, args.bind), "<simulated>")?
        }
        (None, None) => {
            // Fail closed: without a config there are no clamps, and without
            // clamps nothing should be controllable.
            return Err("--config is required".into());
        }
    };

    if let Some(bind) = args.bind {
        config.bind = bind;
    }

    let store = Arc::new(
        match database_path(simulated.is_some(), args.database.as_deref()) {
            None => {
                tracing::warn!("presets and profiles are in memory and will not be kept");
                Store::in_memory()?
            }
            Some(path) => {
                if simulated.is_some() {
                    // Worth saying out loud: a throwaway bench is now writing to a
                    // real file, and whatever it creates will outlive the run.
                    tracing::warn!(path = %path.display(), "keeping presets and profiles on disk");
                }
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                Store::open(&path)?
            }
        },
    );

    let (supervisor, sim_registry) = start_supervisor(&config, simulated);
    let supervisor = Arc::new(supervisor);

    let log = Arc::new(log_control(&config, &store));

    let state = AppState {
        supervisor: Arc::clone(&supervisor),
        store: Arc::clone(&store),
        log: Arc::clone(&log),
        #[cfg(feature = "simulation")]
        simulation: sim_registry,
    };
    #[cfg(not(feature = "simulation"))]
    let _ = sim_registry;

    // Ownership is verified against the instruments rather than remembered. A
    // claim that no longer matches what its channel holds is dropped here, which
    // is what makes "powered by this profile" a statement about the bench rather
    // than about something the server once did.
    let verifier = tokio::spawn({
        let supervisor = Arc::clone(&supervisor);
        let store = Arc::clone(&store);
        async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let snapshot = supervisor.snapshot();
                let (claims, profiles) = match (store.claims(), store.profiles()) {
                    (Ok(c), Ok(p)) => (c, p),
                    (c, p) => {
                        if let Err(e) = c {
                            tracing::warn!(error = %e, "could not read channel claims");
                        }
                        if let Err(e) = p {
                            tracing::warn!(error = %e, "could not read profiles");
                        }
                        continue;
                    }
                };

                let stale = stale_claims(&claims, &profiles, &snapshot);
                for claim in &stale {
                    tracing::info!(
                        slot = %claim.slot,
                        channel = %claim.channel,
                        profile = %claim.profile_name,
                        "releasing a claim: the channel no longer holds what the profile specifies"
                    );
                    if let Err(e) = store.release(&claim.slot, claim.channel) {
                        tracing::warn!(error = %e, "could not release a claim");
                    }
                }

                let live: Vec<_> = claims
                    .into_iter()
                    .filter(|c| {
                        !stale
                            .iter()
                            .any(|s| s.slot == c.slot && s.channel == c.channel)
                    })
                    .collect();
                supervisor.set_claims(&live);
            }
        }
    });

    // Publish on a timer rather than on every change, so a burst of commands
    // cannot flood clients and everyone sees the same coherent picture.
    let publisher = tokio::spawn({
        let supervisor = Arc::clone(&supervisor);
        let interval = config.poll.measurement_interval();
        async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                supervisor.publish();
            }
        }
    });

    // which channels log is kept in the store, carry it into the state once;
    // after that the log route updates both
    match store.logged_channels() {
        Ok(logged) => supervisor.set_logging(&logged),
        Err(e) => tracing::warn!(error = %e, "could not read which channels log to CSV"),
    }
    spawn_csv_logger(Arc::clone(&log), Arc::clone(&supervisor));
    spawn_csv_packer(Arc::clone(&log), Arc::clone(&supervisor));

    let app = routes::router(state)
        .fallback(routes::fallback)
        .layer(tower_http::trace::TraceLayer::new_for_http());

    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    tracing::info!(address = %config.bind, "listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    publisher.abort();
    verifier.abort();

    // Hands every front panel back. Outputs are left exactly as they are:
    // stopping the service must not de-energise somebody's experiment.
    tracing::info!("releasing front panels");
    supervisor.shutdown().await;

    Ok(())
}

/// The log settings: directory from the config, interval as last set in the
/// UI, 1 s if it never was.
fn log_control(config: &Config, store: &Store) -> LogControl {
    let stored = match store.setting(psu_core::csvlog::INTERVAL_KEY) {
        Ok(v) => v.and_then(|v| v.parse::<f64>().ok()),
        Err(e) => {
            tracing::warn!(error = %e, "could not read the CSV log interval, using 1 s");
            None
        }
    };
    let secs = stored.filter(|s| s.is_finite() && *s > 0.0).unwrap_or(1.0);
    LogControl::new(
        config.log.dir.clone(),
        config.poll.measurement_interval(),
        Duration::from_secs_f64(secs),
    )
}

/// Write the CSV rows on their own thread: file I/O has no business on the
/// async workers, and a slow disk must not hold up polling or the UI.
///
/// Not joined at shutdown, every row is flushed as it is written.
fn spawn_csv_logger(log: Arc<LogControl>, supervisor: Arc<Supervisor>) {
    tracing::info!(
        dir = %log.dir().display(),
        interval_secs = log.interval().as_secs_f64(),
        "CSV logging ready, channels are switched in the UI"
    );
    let mut logger = CsvLogger::new(log.dir());
    std::thread::Builder::new()
        .name("csv-log".into())
        .spawn(move || {
            use std::time::Instant;
            const NAP: Duration = Duration::from_millis(250);

            let mut last = Instant::now();
            let mut due = last;
            let mut failing = false;
            loop {
                let now = Instant::now();
                if now < due {
                    std::thread::sleep((due - now).min(NAP));
                    // a shorter interval set in the UI applies at once, not
                    // only after the old, longer one has run out
                    due = due.min(last + log.interval());
                    continue;
                }

                match logger.record(&supervisor.snapshot(), std::time::SystemTime::now()) {
                    Ok(()) if failing => {
                        tracing::info!("CSV logging works again");
                        failing = false;
                    }
                    Ok(()) => {}
                    // say it once, not every interval
                    Err(e) if !failing => {
                        tracing::warn!(error = %e, dir = %logger.dir().display(), "could not write CSV log");
                        failing = true;
                    }
                    Err(_) => {}
                }

                // fixed cadence from the due time, so a slow write does not
                // make the rows drift; after a stall start over instead of
                // catching up with a burst
                last = due;
                due = last + log.interval();
                if due < now {
                    last = now;
                    due = now + log.interval();
                }
            }
        })
        .expect("could not start the CSV log thread");
}

/// Pack finished CSV files every few minutes, see
/// [`psu_core::compress_finished`]. A thread of its own: packing a day of
/// rows takes a moment, and the logger must not skip a row for it.
fn spawn_csv_packer(log: Arc<LogControl>, supervisor: Arc<Supervisor>) {
    std::thread::Builder::new()
        .name("csv-pack".into())
        .spawn(move || loop {
            let now = std::time::SystemTime::now();
            let day = psu_core::csvlog::utc_day(now);
            // what the logger writes to right now must not be touched
            let active: Vec<String> = supervisor
                .snapshot()
                .devices
                .iter()
                .flat_map(|d| {
                    d.channels
                        .iter()
                        .filter(|c| c.logging)
                        .map(|c| psu_core::file_name(&d.slot, c.id, &day, c.log_suffix.as_deref()))
                })
                .collect();
            match psu_core::compress_finished(log.dir(), &active, &day, Duration::from_secs(60)) {
                Ok(packed) => {
                    for name in packed {
                        tracing::info!(file = %name, "packed a finished CSV log");
                    }
                }
                Err(e) => tracing::warn!(error = %e, "could not pack CSV logs"),
            }
            std::thread::sleep(Duration::from_secs(300));
        })
        .expect("could not start the CSV packing thread");
}

#[cfg(feature = "simulation")]
fn simulate_count(args: &Args) -> Option<usize> {
    args.simulate
}

/// Where the store lives, or `None` to keep it in memory.
///
/// A simulated bench defaults to memory: a throwaway run should not leave
/// presets behind, or pick up someone else's. But that is a default, not a
/// rule — an explicit `--database` is a request for exactly the opposite, and
/// silently ignoring it is worse than either behaviour.
fn database_path(simulated: bool, explicit: Option<&Path>) -> Option<PathBuf> {
    match (simulated, explicit) {
        (_, Some(path)) => Some(path.to_path_buf()),
        (true, None) => None,
        (false, None) => Some(PathBuf::from(DEFAULT_DATABASE)),
    }
}

#[cfg(not(feature = "simulation"))]
fn simulate_count(_args: &Args) -> Option<usize> {
    None
}

type SimRegistryHandle = Option<Arc<SimRegistryAlias>>;

#[cfg(feature = "simulation")]
type SimRegistryAlias = simulation::SimRegistry;
#[cfg(not(feature = "simulation"))]
type SimRegistryAlias = ();

fn start_supervisor(config: &Config, simulated: Option<usize>) -> (Supervisor, SimRegistryHandle) {
    match simulated {
        #[cfg(feature = "simulation")]
        Some(_) => {
            use std::collections::BTreeMap;

            let mut sims = BTreeMap::new();
            for supply in &config.supplies {
                sims.insert(
                    supply.slot.clone(),
                    dp832::SimulatedDp832::new(supply.serial.clone()),
                );
            }
            let registry = Arc::new(simulation::SimRegistry::new(sims.clone()));
            let supervisor = Supervisor::start(config, |supply| {
                sims.get(&supply.slot)
                    .cloned()
                    .map(|s| Box::new(s) as Box<dyn Transport>)
                    .ok_or_else(|| format!("no simulated supply for {}", supply.slot))
            });
            (supervisor, Some(registry))
        }
        #[cfg(not(feature = "simulation"))]
        Some(_) => unreachable!("--simulate is unavailable without the simulation feature"),
        None => {
            let supervisor = Supervisor::start(config, |supply| {
                UsbTmcTransport::open(&supply.device, INSTRUMENT_TIMEOUT)
                    .map(|t| Box::new(t) as Box<dyn Transport>)
            });
            (supervisor, None)
        }
    }
}

/// A config for simulated supplies, with the DP832's own ratings as limits.
///
/// Only reachable in a simulation build; real deployments always load a
/// root-owned file.
fn synthetic_config(count: usize, bind: Option<SocketAddr>) -> String {
    let bind = bind.unwrap_or_else(|| "127.0.0.1:8080".parse().unwrap());
    let mut text = format!("bind = \"{bind}\"\n");
    for n in 1..=count {
        text.push_str(&format!(
            r#"
[[psu]]
slot = "psu{n}"
device = "/dev/rigol-psu{n}"
label = "Simulated supply {n}"
serial = "SIM-{n:04}"

  [[psu.channel]]
  id = "CH1"
  max_volt = 30.0
  max_curr = 3.0

  [[psu.channel]]
  id = "CH2"
  max_volt = 30.0
  max_curr = 3.0

  [[psu.channel]]
  id = "CH3"
  max_volt = 5.0
  max_curr = 3.0
"#
        ));
    }
    text
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => tracing::error!(error = %e, "could not install SIGTERM handler"),
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("interrupt received"),
        _ = terminate => tracing::info!("SIGTERM received"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_real_bench_defaults_to_the_operator_database() {
        assert_eq!(
            database_path(false, None),
            Some(PathBuf::from(DEFAULT_DATABASE))
        );
    }

    #[test]
    fn a_simulated_bench_defaults_to_memory() {
        assert_eq!(database_path(true, None), None);
    }

    #[test]
    fn an_explicit_path_is_honoured_even_when_simulating() {
        // The whole point of this function: --database used to be accepted and
        // then silently dropped under --simulate, so a dev bench threw its
        // presets away on every restart and said nothing about the path.
        let asked = Path::new("/tmp/bench.db");
        assert_eq!(database_path(true, Some(asked)), Some(asked.to_path_buf()));
        assert_eq!(database_path(false, Some(asked)), Some(asked.to_path_buf()));
    }
}
