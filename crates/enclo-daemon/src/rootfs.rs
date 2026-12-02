//! enclo's own root image, downloaded on first use when a release pins it
//! instead of carrying it.
//!
//! A release is small and its image is several GB, so the image comes the
//! first time a sandbox needs it: one download for the daemon, in a thread
//! of its own, whoever asked first. A boot that needs it waits a while and
//! then fails with how far the download is, which the CLI shows and an
//! agent can act on, and asking again later finds it done. `enclo image
//! pull default` waits for all of it.
//!
//! The image goes to the home's `data/rootfs/`, named by its checksum, so
//! two releases that pin one image share it, and a release that pins
//! another leaves the old one until its own is here. Then the old one goes:
//! a VM that still runs from it keeps its open file, and the next boot is
//! the new release's.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use enclo_image::remote::{self, Pin};

use crate::error::{Code, coded, coded_retry};
use crate::home::Dist;

/// How long a boot waits for the download before it says how far it is.
pub const BOOT_WAIT: Duration = Duration::from_secs(30);
/// How long a pull of the image waits, under the client's five minutes.
pub const PULL_WAIT: Duration = Duration::from_secs(240);
/// How the error that says the download is under way starts, so a client
/// can tell it from others and wait.
pub const DOWNLOADING: &str = "enclo is downloading its sandbox image";

/// The one download, as every request of this daemon sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Idle,
    Running {
        image: PathBuf,
        done: u64,
        total: u64,
    },
    Failed {
        image: PathBuf,
        error: String,
    },
}

static STATE: Mutex<State> = Mutex::new(State::Idle);
static CHANGED: Condvar = Condvar::new();

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// How far the download of `dist`'s image is, while one runs: the bytes
/// so far and the total.
pub fn progress(dist: &Dist) -> Option<(u64, u64)> {
    match &*state() {
        State::Running { image, done, total } if *image == dist.root_image => Some((*done, *total)),
        _ => None,
    }
}

/// Makes sure the root image of `dist` is here: at once when it is, and
/// otherwise by starting its download, or joining the one that runs, for
/// at most `wait`. `None` waits as long as it takes.
pub fn ensure(dist: &Dist, wait: Option<Duration>) -> Result<()> {
    if dist.root_image.is_file() {
        return Ok(());
    }
    let Some(pin_path) = dist.root_pin.clone() else {
        return Err(coded(
            Code::ImageNotFound,
            format!(
                "the root image {} is missing. Install enclo again, or build it with `make guest`",
                dist.root_image.display()
            ),
        ));
    };
    let image = dist.root_image.clone();
    let deadline = wait.map(|wait| Instant::now() + wait);
    let mut current = state();
    loop {
        if image.is_file() {
            return Ok(());
        }
        match &*current {
            State::Running { image: running, .. } if *running == image => {}
            // Idle, a failure to try again, or another release's image.
            _ => {
                if let Err(e) = start(pin_path.clone(), image.clone()) {
                    *current = State::Idle;
                    return Err(e);
                }
                *current = State::Running {
                    image: image.clone(),
                    done: 0,
                    total: 0,
                };
            }
        }
        let left = match deadline {
            Some(deadline) => match deadline.checked_duration_since(Instant::now()) {
                Some(left) if !left.is_zero() => left,
                _ => break,
            },
            None => Duration::from_secs(3600),
        };
        current = CHANGED
            .wait_timeout(current, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
        if let State::Failed {
            image: failed,
            error,
        } = &*current
        {
            if *failed == image {
                let error = error.clone();
                // The next call tries again.
                *current = State::Idle;
                return Err(coded(
                    Code::Unavailable,
                    format!("downloading enclo's sandbox image failed: {error}"),
                ));
            }
        }
    }
    let (done, total) = match &*current {
        State::Running { done, total, .. } => (*done, *total),
        _ => (0, 0),
    };
    Err(coded_retry(
        Code::Unavailable,
        format!(
            "{DOWNLOADING}, which happens once: {}. Try again in a minute or two, or run \
             `enclo image pull default` to wait for it",
            amount(done, total)
        ),
    ))
}

/// "1.2 GB of 2.8 GB so far", or what is known before the first byte.
fn amount(done: u64, total: u64) -> String {
    let gb = |bytes: u64| format!("{:.1} GB", bytes as f64 / 1e9);
    match total {
        0 => "it has just started".to_owned(),
        total => format!("{} of {} so far", gb(done), gb(total)),
    }
}

/// Runs the download in a thread of its own, which reports to `STATE`.
fn start(pin_path: PathBuf, image: PathBuf) -> Result<()> {
    let text =
        fs::read_to_string(&pin_path).with_context(|| format!("reading {}", pin_path.display()))?;
    let pin = Pin::parse(&text)?;
    let dir = image
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    crate::files::create_private_dir(&dir)
        .or_else(|e| if dir.is_dir() { Ok(()) } else { Err(e) })
        .with_context(|| format!("creating {}", dir.display()))?;
    eprintln!(
        "enclod: downloading the sandbox image, {:.1} GB, to {}",
        pin.download_size() as f64 / 1e9,
        image.display()
    );
    std::thread::Builder::new()
        .name("rootfs".to_owned())
        .spawn(move || {
            let mut last = Instant::now();
            let fetched = remote::fetch(&pin, &image, &mut |done, total| {
                // A lock now and then, not for every megabyte.
                if done != total && last.elapsed() < Duration::from_millis(250) {
                    return;
                }
                last = Instant::now();
                if let State::Running {
                    image: running,
                    done: d,
                    total: t,
                } = &mut *state()
                {
                    if *running == image {
                        (*d, *t) = (done, total);
                    }
                }
                CHANGED.notify_all();
            });
            let mut current = state();
            *current = match fetched {
                Ok(()) => {
                    eprintln!("enclod: the sandbox image is ready");
                    remove_others(&image);
                    State::Idle
                }
                Err(e) => {
                    eprintln!("enclod: downloading the sandbox image failed: {e:#}");
                    State::Failed {
                        image: image.clone(),
                        error: format!("{e:#}"),
                    }
                }
            };
            CHANGED.notify_all();
        })
        .context("starting the download of the sandbox image")?;
    Ok(())
}

/// The images, and the parts of downloads, beside `kept` that are not it.
fn remove_others(kept: &Path) {
    let (Some(dir), Some(name)) = (kept.parent(), kept.file_name()) else {
        return;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let other = entry.file_name();
        if other != name && other.to_string_lossy().starts_with("rootfs-") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_amount_reads_as_gigabytes() {
        assert_eq!(amount(0, 0), "it has just started");
        assert_eq!(
            amount(1_200_000_000, 2_800_000_000),
            "1.2 GB of 2.8 GB so far"
        );
    }

    #[test]
    fn an_image_that_is_here_needs_nothing_and_one_without_a_pin_is_an_error() {
        let dir = std::env::temp_dir().join(format!("enclo-rootfs-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut dist = Dist::in_dir(&dir);
        fs::write(&dist.root_image, b"image").unwrap();
        ensure(&dist, Some(Duration::ZERO)).unwrap();
        fs::remove_file(&dist.root_image).unwrap();
        let err = ensure(&dist, Some(Duration::ZERO)).unwrap_err();
        assert_eq!(crate::error::code_of(&err), Code::ImageNotFound);
        dist.root_pin = Some(dir.join("missing.json"));
        assert!(ensure(&dist, Some(Duration::ZERO)).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
