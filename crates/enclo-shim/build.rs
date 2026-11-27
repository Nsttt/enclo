//! Adds runtime search paths for libkrun and libkrunfw. `enclo-vmm`'s build
//! script explains why and reports the directories.

use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let linux = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux");

    let mut dirs = Vec::new();
    // A Mach-O binary records libkrun's full path when it links, so only an
    // ELF binary needs to be told where libkrun itself is.
    let names: &[&str] = if linux {
        &["DEP_KRUN_LIBDIR", "DEP_KRUN_FWDIR"]
    } else {
        &["DEP_KRUN_FWDIR"]
    };
    for name in names {
        if let Ok(dir) = env::var(name) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    if dirs.is_empty() {
        return;
    }

    // Linkers on Linux write `-rpath` as DT_RUNPATH, which the loader uses
    // for this binary's own dependencies and nothing else. libkrunfw is not
    // one of those: libkrun opens it by name while it runs. The older
    // DT_RPATH also covers what a dependency opens, so ask for that.
    if linux {
        println!("cargo:rustc-link-arg-bins=-Wl,--disable-new-dtags");
    }
    for dir in dirs {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,{dir}");
    }
}
