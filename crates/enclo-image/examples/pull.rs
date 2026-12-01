//! Pulls an image into a data directory and builds its root image, for
//! trying the crate by hand:
//!
//! ```text
//! cargo run -p enclo-image --example pull -- <reference> <data-dir> [mkfs.erofs] [arch]
//! ```

use std::path::Path;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [reference, data, rest @ ..] = args.as_slice() else {
        anyhow::bail!("usage: pull <reference> <data-dir> [mkfs.erofs] [arch]");
    };
    let mkfs = rest.first().map_or("mkfs.erofs", String::as_str);
    let arch = rest.get(1).map_or(enclo_image::oci_arch(), String::as_str);
    let store = enclo_image::Store::new(Path::new(data), Path::new(mkfs));
    let started = std::time::Instant::now();
    let image = store.pull(reference, arch, &mut |line| eprintln!("  {line}"))?;
    println!("{}", serde_json::to_string_pretty(&image)?);
    eprintln!("took {:.1}s", started.elapsed().as_secs_f64());
    Ok(())
}
