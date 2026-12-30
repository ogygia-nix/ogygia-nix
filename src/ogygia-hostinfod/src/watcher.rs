//! Tracks the versions the host is on, using inotify to notice changes.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::thread;
use std::time::Duration;

use inotify::EventMask;
use inotify::Inotify;
use inotify::WatchMask;
use tokio::sync::watch;
use tracing::debug;
use tracing::info;
use tracing::warn;

use crate::Versions;

const REVISION_RELATIVE_PATH: &str = "sw/share/ogygia/build-revision";

/// System states to track and their corresponding etcd key suffixes.
const SYSTEM_STATES: [(&str, &str); 3] = [
    ("/run/current-system", "current"),
    ("/run/booted-system", "booted"),
    ("/nix/var/nix/profiles/system", "nextboot"),
];

/// inotify watch flags matching the reference Python implementation:
/// CREATE | DELETE | MOVED_TO | MOVED_FROM | ATTRIB | DONT_FOLLOW
const WATCH_MASK: WatchMask = WatchMask::CREATE
    .union(WatchMask::DELETE)
    .union(WatchMask::MOVED_TO)
    .union(WatchMask::MOVED_FROM)
    .union(WatchMask::ATTRIB)
    .union(WatchMask::DONT_FOLLOW);

fn read_revision(base_path: &str) -> Option<String> {
    let revision_path = Path::new(base_path).join(REVISION_RELATIVE_PATH);

    match std::fs::read_to_string(&revision_path) {
        Ok(contents) => {
            let trimmed = contents.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            warn!("Failed to read {}: {}", revision_path.display(), e);
            None
        }
    }
}

fn read_versions() -> Versions {
    SYSTEM_STATES
        .iter()
        .filter_map(|(base_path, state_name)| Some((*state_name, read_revision(base_path)?)))
        .collect()
}

/// Check if an inotify event indicates a relevant change to one of our watched paths
fn is_relevant_event(event: &inotify::Event<&std::ffi::OsStr>) -> bool {
    let mask = event.mask;

    // Check if any of the relevant flags are set
    let is_relevant = mask.intersects(
        EventMask::CREATE
            .union(EventMask::DELETE)
            .union(EventMask::MOVED_TO)
            .union(EventMask::MOVED_FROM)
            .union(EventMask::ATTRIB),
    );

    if !is_relevant {
        return false;
    }

    // Check if the event is on a file we care about
    if let Some(name) = event.name {
        let name_bytes = name.as_bytes();
        // Check if it's the "system" link in /nix/var/nix/profiles/
        // or related to current-system/booted-system
        if name_bytes == b"system"
            || name_bytes == b"current-system"
            || name_bytes == b"booted-system"
        {
            return true;
        }
    }

    // Events without a name are on the watched directory itself (e.g., ATTRIB on the symlink)
    if event.name.is_none() {
        // Check if the event mask includes ISDIR or is ATTRIB (symlink change)
        return mask.contains(EventMask::ATTRIB)
            || mask.contains(EventMask::CREATE)
            || mask.contains(EventMask::DELETE);
    }

    false
}

/// Spawn a blocking thread that keeps `target` at the host's versions,
/// using inotify to notice changes. Drops `target` if it cannot watch.
pub fn spawn(target: watch::Sender<Versions>) {
    thread::spawn(move || {
        // Initialize inotify
        let mut inotify = match Inotify::init() {
            Ok(i) => i,
            Err(e) => {
                warn!("Failed to initialize inotify: {}", e);
                return;
            }
        };

        // Add watches for each system state
        let mut watch_count = 0;
        for (base_path, state_name) in SYSTEM_STATES.iter() {
            let path = Path::new(base_path);
            let parent = if path.file_name().is_some() {
                path.parent().unwrap_or(Path::new("/"))
            } else {
                path
            };

            if parent.exists() {
                match inotify.watches().add(parent, WATCH_MASK) {
                    Ok(wd) => {
                        info!(
                            "Watching {} for {} (watch descriptor: {:?})",
                            parent.display(),
                            state_name,
                            wd
                        );
                        watch_count += 1;
                    }
                    Err(e) => {
                        warn!("Failed to watch {}: {}", parent.display(), e);
                    }
                }
            } else {
                warn!("Parent path does not exist: {}", parent.display());
            }
        }

        if watch_count == 0 {
            warn!("No directories could be watched, exiting watcher thread");
            return;
        }

        // Read only once the watches are in place, so no change is missed.
        update_target(&target);

        info!("Starting inotify watch loop in blocking thread");

        // Buffer for reading events (must be large enough for multiple events)
        let mut buffer = [0u8; 4096];

        loop {
            match inotify.read_events_blocking(&mut buffer) {
                Ok(events) => {
                    let mut relevant_change = false;
                    for event in events {
                        debug!(
                            "inotify event: {:?}, mask: {:?}, name: {:?}",
                            event.wd, event.mask, event.name
                        );

                        if is_relevant_event(&event) {
                            relevant_change = true;
                            if let Some(name) = event.name {
                                info!("Detected change in: {:?}", name);
                            } else {
                                info!(
                                    "Detected change in watched directory (mask: {:?})",
                                    event.mask
                                );
                            }
                        }
                    }

                    if relevant_change {
                        update_target(&target);
                    }
                }
                Err(e) => {
                    warn!("Error reading inotify events: {}", e);
                    // Small delay before retrying to avoid busy-looping on persistent errors
                    thread::sleep(Duration::from_secs(1));
                }
            }
        }
    });
}

fn update_target(target: &watch::Sender<Versions>) {
    let versions = read_versions();
    target.send_if_modified(|current| {
        let modified = *current != versions;
        *current = versions;
        modified
    });
}
