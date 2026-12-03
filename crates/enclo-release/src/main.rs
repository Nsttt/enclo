//! `enclo-release`: the release tooling. Not shipped, and not for users.
//!
//! ```text
//! enclo-release keygen <secret-file>      make a key; prints the public half
//! enclo-release manifest <root> <out>     list every file under <root>
//! enclo-release sign <file>               write <file>.sig
//! enclo-release verify <file> [root]      check <file>.sig with the trusted keys,
//!                                         and the files it lists under root
//! enclo-release pack-sparse <src> <dst>   pack a sparse file
//! enclo-release unpack-sparse <src> <dst> and unpack one
//! enclo-release public-key                print the keys this build trusts
//! ```
//!
//! `sign` reads the private key from the environment variable
//! `ENCLO_RELEASE_SIGNING_KEY`, as 64 hex digits, so the key never has to
//! be a file in CI. `keygen` writes one to a new file with mode 0600, for
//! the one moment between making it and storing it as a secret.

use std::env;
use std::fs::{self, OpenOptions};
#[cfg(unix)]
use std::io::Read;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use enclo_release::manifest::{from_hex, public_key, sha256_file, sign, to_hex};
use enclo_release::{Manifest, keys, sparse};

const SIGNING_KEY_ENV: &str = "ENCLO_RELEASE_SIGNING_KEY";

const USAGE: &str = "usage:
  enclo-release keygen <secret-file>
  enclo-release manifest <root> <out>
  enclo-release sign <file>
  enclo-release verify <file> [root]
  enclo-release pack-sparse <src> <dst>
  enclo-release unpack-sparse <src> <dst>
  enclo-release public-key
  enclo-release key-of-env";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["keygen", file] => keygen(Path::new(file)),
        ["manifest", root, out] => write_manifest(Path::new(root), Path::new(out)),
        ["sign", file] => sign_file(Path::new(file)),
        ["verify", file] => verify(Path::new(file), None),
        ["verify", file, root] => verify(Path::new(file), Some(Path::new(root))),
        ["pack-sparse", src, dst] => sparse::pack(Path::new(src), Path::new(dst)),
        ["unpack-sparse", src, dst] => fs::read(src)
            .with_context(|| format!("reading {src}"))
            .and_then(|packed| sparse::unpack(&packed, Path::new(dst))),
        ["public-key"] => public_keys(),
        ["key-of-env"] => {
            signing_key().map(|seed| println!("{}", to_hex(public_key(&seed).as_ref())))
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("enclo-release: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn keygen(file: &Path) -> Result<()> {
    let seed = random_seed()?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut out = options
        .open(file)
        .with_context(|| format!("creating {}", file.display()))?;
    out.write_all(to_hex(&seed).as_bytes())?;
    out.sync_all()?;
    let public = public_key(&seed);
    println!("public key {}", to_hex(public.as_ref()));
    println!("key id     {}", keys::id(&public));
    Ok(())
}

/// 32 bytes from the system's random source.
#[cfg(unix)]
fn random_seed() -> Result<[u8; 32]> {
    let mut seed = [0u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut seed))
        .context("reading /dev/urandom")?;
    Ok(seed)
}

/// Not on Windows, where the key file would get the ACL of the directory
/// it is in. Release keys are made and used on Unix, where it is 0600.
#[cfg(windows)]
fn random_seed() -> Result<[u8; 32]> {
    anyhow::bail!("keys are made on Unix, where the key file is private whatever its directory")
}

fn signing_key() -> Result<[u8; 32]> {
    let hex = env::var(SIGNING_KEY_ENV).with_context(|| format!("{SIGNING_KEY_ENV} is not set"))?;
    from_hex(hex.trim())
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .with_context(|| format!("{SIGNING_KEY_ENV} is not 64 hex digits"))
}

fn sign_file(file: &Path) -> Result<()> {
    let seed = signing_key()?;
    let text = fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    // A manifest that does not parse is not worth a signature.
    Manifest::parse(std::str::from_utf8(&text).context("the file is not UTF-8")?)?;
    let signature = sign(&text, &seed);
    let out = sig_path(file);
    fs::write(&out, &signature).with_context(|| format!("writing {}", out.display()))?;
    println!(
        "signed {} with key {}",
        file.display(),
        keys::id(&public_key(&seed))
    );
    Ok(())
}

/// `root` is the directory the manifest's names are relative to: the
/// manifest's own directory when it is not given.
fn verify(file: &Path, root: Option<&Path>) -> Result<()> {
    let text = fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let signature = fs::read_to_string(sig_path(file))
        .with_context(|| format!("reading {}", sig_path(file).display()))?;
    let manifest = Manifest::verify(&text, &signature)?;
    let dir = root.unwrap_or_else(|| file.parent().unwrap_or(Path::new(".")));
    for name in manifest.names() {
        manifest.check(name, &dir.join(name))?;
    }
    println!(
        "{}: signature good, {} files match",
        file.display(),
        manifest.names().count()
    );
    Ok(())
}

fn sig_path(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".sig");
    PathBuf::from(name)
}

/// Lists every regular file under `root`, except `out` and its signature,
/// by its path relative to `root`.
fn write_manifest(root: &Path, out: &Path) -> Result<()> {
    let skip = [out.to_path_buf(), sig_path(out)];
    let mut entries = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("listing {}", dir.display()))? {
            let path = entry?.path();
            let kind = fs::symlink_metadata(&path)?.file_type();
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                if skip.contains(&path) {
                    continue;
                }
                let name = path
                    .strip_prefix(root)
                    .context("a file outside the root")?
                    .to_str()
                    .context("a file name that is not UTF-8")?
                    // The manifest's names are `/`-separated wherever it is
                    // made.
                    .replace(std::path::MAIN_SEPARATOR, "/");
                entries.push((name, sha256_file(&path)?));
            } else {
                bail!(
                    "{} is neither a file nor a directory, and a release holds only those",
                    path.display()
                );
            }
        }
    }
    let manifest = Manifest::from_entries(entries)?;
    fs::write(out, manifest.to_text()).with_context(|| format!("writing {}", out.display()))?;
    println!("{}: {} files", out.display(), manifest.names().count());
    Ok(())
}

fn public_keys() -> Result<()> {
    if keys::is_overridden() {
        println!("this build trusts a key of its own, set when it was compiled:");
    }
    for key in keys::trusted()? {
        println!("{}  {}", keys::id(&key), to_hex(key.as_ref()));
    }
    Ok(())
}
