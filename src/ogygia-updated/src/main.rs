use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use anyhow::bail;
use chrono::Utc;
use clap::Parser;
use ogygia_updated::CanaryState;
use ogygia_updated::Config;
use ogygia_updated::Outcome;
use ogygia_updated::Schedule;
use ogygia_updated::Trigger;
use ogygia_updated::control;
use ogygia_updated::control::Events;
use ogygia_updated::control::Failure;
use ogygia_updated::control::Reply;
use ogygia_updated::control::Request;
use tracing::error;
use tracing::info;
use tracing_subscriber::EnvFilter;

/// Ogygia automatic update daemon.
#[derive(Parser)]
#[command(
    name = "ogygia-updated",
    version,
    about = "Ogygia automatic update daemon"
)]
struct Args {
    /// Path to the TOML configuration file
    #[arg(long)]
    config: PathBuf,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("ogygia_updated=info,warn")),
        )
        .init();

    let args = Args::parse();
    let config = Config::load(&args.config)?;

    let listener = control::bind(&config.daemon.socket_path)?;
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || control::listen(listener, sender));

    let mut schedule = Schedule::new(&config.daemon, Instant::now());
    loop {
        // Unreadable state counts as no canary, as it does to a cycle.
        let canary = CanaryState::load(&config.canary_state_path())
            .ok()
            .flatten();
        let wait = schedule.wait(canary.as_ref(), Instant::now(), Utc::now());
        let received = match receiver.recv_timeout(wait) {
            Ok(pair) => Some(pair),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => bail!("control socket listener exited"),
        };

        let (trigger, events) = match received {
            None => (Trigger::Scheduled, Events::none()),
            Some((request, events)) => match request {
                // A status query is answered from persisted state, without
                // running a cycle.
                Request::CanaryStatus => {
                    events.finish(canary_status(&config).map_err(|error| Failure::from(&error)));
                    continue;
                }
                Request::Update => {
                    info!("manual update requested over the control socket");
                    (Trigger::Manual, events)
                }
                Request::Tick => {
                    info!("tick requested over the control socket");
                    (Trigger::Scheduled, events)
                }
                Request::Canary {
                    branch,
                    timeout,
                    persist,
                    allow_backwards,
                } => {
                    info!(
                        branch,
                        ?timeout,
                        persist,
                        allow_backwards,
                        "canary requested over the control socket"
                    );
                    (
                        Trigger::StartCanary {
                            branch,
                            timeout: timeout.map(Duration::from_secs),
                            persist,
                            allow_backwards,
                        },
                        events,
                    )
                }
            },
        };

        let started = Utc::now();
        let result = ogygia_updated::run_once(&config, trigger.clone(), &events);
        match &result {
            Ok(outcome) => info!(?outcome, "update cycle finished"),
            Err(error) => error!(message = format!("{error:#}"), "update cycle failed"),
        }
        // Whether a cycle that could not advance counts as a failure is the
        // client's call (`Outcome::served`); the daemon's own interval has
        // no client and simply retries on the next cycle.
        events.finish(match &result {
            Ok(outcome) => Ok(Reply::Cycle {
                outcome: outcome.clone(),
            }),
            Err(error) => Err(Failure::from(error)),
        });

        // Activating a configuration may have replaced this unit's
        // definition, which switch-to-configuration never restarts
        // (restartIfChanged is off so it cannot kill its own parent
        // mid-cycle); exit so systemd brings the daemon back under the
        // new definition.
        if result.as_ref().is_ok_and(Outcome::activated) {
            info!("activated a new configuration; exiting to adopt its unit definition");
            return Ok(());
        }

        schedule.ran(&config.daemon, &trigger, started, Instant::now());
    }
}

/// The current or most-recent canary, for `canary status`.
fn canary_status(config: &Config) -> Result<Reply> {
    Ok(Reply::CanaryStatus {
        state: CanaryState::load(&config.canary_state_path())?,
        running: read_revision(&config.host.current_revision_path),
        next_boot: read_revision(&config.next_boot_revision_path()),
    })
}

/// Best-effort read of a build-revision file for display.
fn read_revision(path: &Path) -> String {
    std::fs::read_to_string(path)
        .map(|raw| raw.trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}
