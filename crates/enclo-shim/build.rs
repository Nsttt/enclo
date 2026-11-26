//! Adds a runtime search path for libkrunfw. `enclo-vmm`'s build script
//! explains why and reports the directory.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if let Ok(dir) = std::env::var("DEP_KRUN_FWDIR") {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,{dir}");
    }
}
