mod publisher;
mod watcher;

use std::collections::BTreeMap;
use std::env;
use std::process::Command as ProcessCommand;

use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use etcd_client::Client;
use hostname::get as get_hostname;
use tokio::sync::watch;
use tracing::info;

const HOSTNAME_OVERRIDE_ENV: &str = "OGYGIA_HOSTNAME";

/// Revision of each system state, by its etcd key suffix. States without a
/// readable revision are absent.
type Versions = BTreeMap<&'static str, String>;

#[derive(Parser, Debug)]
#[command(
    name = "ogygia-hostinfod",
    version,
    about = "Ogygia host info etcd publisher"
)]
struct Cli {
    /// etcd endpoints (comma-separated or multiple args)
    #[arg(
        long,
        env = "OGYGIA_ETCD_ENDPOINTS",
        value_delimiter = ',',
        required = true
    )]
    endpoints: Vec<String>,

    /// etcd key prefix
    #[arg(
        long,
        env = "OGYGIA_ETCD_PREFIX",
        default_value = "/ogygia/nixos/versions"
    )]
    prefix: String,
}

fn detect_hostname() -> String {
    hostname_from_env(HOSTNAME_OVERRIDE_ENV)
        .or_else(|| hostname_from_command("hostname", &["-f"]))
        .or_else(|| hostname_from_env("HOSTNAME"))
        .or_else(|| hostname_from_command("hostname", &[]))
        .or_else(hostname_from_syscall)
        .unwrap_or_else(|| "unknown-host".to_string())
}

fn hostname_from_env(var: &str) -> Option<String> {
    env::var(var)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
}

fn hostname_from_command(program: &str, args: &[&str]) -> Option<String> {
    let output = ProcessCommand::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
}

fn hostname_from_syscall() -> Option<String> {
    get_hostname()
        .ok()
        .and_then(|s| s.into_string().ok())
        .filter(|s| !s.trim().is_empty())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let cli = Cli::parse();

    info!("Connecting to etcd at {:?}", cli.endpoints);

    let client = Client::connect(&cli.endpoints, None)
        .await
        .with_context(|| format!("Failed to connect to etcd at {:?}", cli.endpoints))?;

    info!("Connected to etcd");

    let hostname = detect_hostname();
    info!("Hostname: {}", hostname);
    info!("etcd prefix: {}", cli.prefix);

    let (target, versions) = watch::channel(Versions::new());
    watcher::spawn(target);

    tokio::select! {
        () = publisher::publish(client, format!("{}/{}", cli.prefix, hostname), versions) => {
            info!("Watcher stopped, exiting...");
        }
        _ = tokio::signal::ctrl_c() => {
            info!("Received shutdown signal, exiting...");
        }
    }

    Ok(())
}
