//! Helpers for the unit tests: a temporary directory that removes itself.
//!
//! Every test that touches the disk works inside one of these and builds its
//! `Home` with `Home::at`, so no test reads `ENCLO_HOME` or goes near the
//! real `~/.enclo`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(name: &str) -> TempDir {
        let path = std::env::temp_dir().join(format!(
            "enclo-cli-test-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        // Whatever the umask of whoever runs the tests: a home that others
        // can write to is refused, and many tests make this their home.
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        // The macOS temporary directory is reached through a symlink. Tests
        // compare paths, so use the real one.
        let path = path.canonicalize().unwrap();
        TempDir { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
