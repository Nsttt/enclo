//! `enclo uninstall`: everything enclo put on this machine for this user,
//! taken off again.
//!
//! In order:
//!
//! 1. The harness entries that `enclo setup` made, as `enclo setup
//!    --remove` takes them out. Only for the default home: a home named by
//!    `ENCLO_HOME` leaves the user's harnesses alone.
//! 2. Every sandbox, through the daemon, which is started for it if none
//!    runs, so the sandboxes the interim command left running are adopted
//!    and stopped too. Then the daemon is asked to exit.
//! 3. The home, `~/.enclo` or `ENCLO_HOME`, with the disks, the dist, the
//!    state and the logs in it.
//!
//! It removes everything the sandboxes hold, so it asks first, and takes
//! `--yes` for a script. It refuses a home that does not look like one of
//! enclo's: a mistaken `ENCLO_HOME` must not delete a directory that holds
//! anything else. A binary that a package manager installed is left for
//! that package manager, which the last line names.
//!
//! What this file leaves out: `--system`, which removes what `enclo deploy`
//! installed on a host and arrives with deploy in milestone 2.

use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};

use crate::home::Home;

/// The entries an enclo home can hold. A directory with anything else in
/// it is not removed.
const KNOWN: [&str; 13] = [
    "bin",
    "dist",
    "sandboxes",
    "run",
    "log",
    "data",
    "keys",
    "current",
    "config.json",
    "config.toml",
    "setup-manifest.json",
    ".names.lock",
    "names.lock",
];

/// Whether `root` looks like an enclo home: a directory, not the root and
/// not the user's own home, holding nothing but what enclo makes.
pub fn check_home(root: &Path) -> Result<()> {
    let user_home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    if root == Path::new("/") || Some(root) == user_home.as_deref() {
        bail!(
            "{} cannot be enclo's own directory. Set ENCLO_HOME to the directory to remove",
            root.display()
        );
    }
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", root.display())),
    };
    for entry in entries {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        if !KNOWN.contains(&name.as_ref()) {
            bail!(
                "{} holds {name}, which enclo did not make, so it is not removed. Move it out, \
                 or remove the directory by hand",
                root.display()
            );
        }
    }
    Ok(())
}

fn confirmed(root: &Path) -> Result<bool> {
    if !io::stdin().is_terminal() {
        bail!(
            "enclo uninstall removes {} with every sandbox in it. Run it again with --yes",
            root.display()
        );
    }
    eprint!(
        "This removes the harness entries, every sandbox and their files, and {}. Go on? [y/N] ",
        root.display()
    );
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

/// Runs `enclo uninstall`.
pub fn run(yes: bool) -> Result<u8> {
    let home = Home::from_env()?;
    let root = home.root().to_owned();
    check_home(&root)?;
    if !yes && !confirmed(&root)? {
        eprintln!("enclo: nothing was removed");
        return Ok(1);
    }

    // The harnesses' entries are the user's, not the home's: they are
    // taken out only with the default home, which is the one `enclo setup`
    // registers. A home named by ENCLO_HOME, such as a test's, leaves them.
    if std::env::var_os("ENCLO_HOME").is_some_and(|v| !v.is_empty()) {
        println!(
            "ENCLO_HOME is set, so the harness entries are left. `enclo setup --remove` takes \
             them out"
        );
    } else if crate::setup::run(&["--remove".to_owned()]) != ExitCode::SUCCESS {
        eprintln!("enclo: the harness entries could not all be removed, and the rest goes on");
    }

    if home.sandboxes().is_dir() {
        let program = std::env::current_exe().context("finding this program")?;
        let client = enclo_api::connect::local(&root, &program)
            .context("starting the daemon, to stop the sandboxes")?;
        for sandbox in client.list()? {
            client
                .delete(&sandbox.id, true)
                .with_context(|| format!("removing sandbox {}", sandbox.id))?;
            println!("removed {}", sandbox.id);
        }
        client.exit()?;
        // The daemon gives up its socket at once and its process soon after.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while client.open()?.is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    } else if let Some(client) = enclo_api::connect::running(&root)? {
        client.exit()?;
    }

    if root.exists() {
        fs::remove_dir_all(&root).with_context(|| format!("removing {}", root.display()))?;
        println!("removed {}", root.display());
    }
    let exe = std::env::current_exe().ok();
    if let Some(exe) = exe.filter(|exe| !exe.starts_with(&root) && exe.exists()) {
        println!(
            "{} is left: remove it with the package manager that installed it, such as \
             `brew uninstall enclo`",
            exe.display()
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn only_a_directory_that_holds_what_enclo_makes_is_removed() {
        let tmp = TempDir::new("uninstall");
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("sandboxes")).unwrap();
        fs::write(home.join("config.json"), "{}").unwrap();
        assert!(check_home(&home).is_ok());
        fs::write(home.join("thesis.tex"), "").unwrap();
        let err = check_home(&home).unwrap_err();
        assert!(format!("{err}").contains("thesis.tex"), "{err}");
        assert!(check_home(Path::new("/")).is_err());
        assert!(check_home(&tmp.path().join("missing")).is_ok());
    }
}
