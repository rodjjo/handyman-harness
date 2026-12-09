//! Compile the display guard (`guard/x11_display_guard.c`) into a shared object.
//!
//! The guard is an `LD_PRELOAD` interposition on `connect(2)`: see its header for why a sandboxed
//! command needs one (an X server's *abstract* socket is unreachable by mounts and by Landlock, and
//! a host that grants its local user access needs no cookie either). The wrapper prepends the built
//! library to `LD_PRELOAD` for the commands it runs.
//!
//! A host without a C compiler still builds: the guard is then absent, and the wrapper logs that the
//! containment is partial rather than pretending it is there.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=guard/x11_display_guard.c");
    println!("cargo:rerun-if-changed=build.rs");
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let source = PathBuf::from("guard/x11_display_guard.c");
    let library = out_dir.join("libharness_display_guard.so");

    let compiled = Command::new(std::env::var("CC").unwrap_or_else(|_| "cc".to_string()))
        .args(["-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-o"])
        .arg(&library)
        .arg(&source)
        .status();

    let built = match compiled {
        // No success message: this runs on every build of the crate, and a guard that is simply
        // there is not news. A *failure* is, because the containment is then partial.
        Ok(status) if status.success() && library.is_file() => true,
        Ok(status) => {
            println!("cargo:warning=display guard not built (cc exited with {status}); sandboxed commands will not be guarded against the operator's display");
            false
        }
        Err(err) => {
            println!("cargo:warning=display guard not built ({err}); sandboxed commands will not be guarded against the operator's display");
            false
        }
    };
    // An empty path means "no guard" to the wrapper, which then says so in its own words.
    println!(
        "cargo:rustc-env=HARNESS_DISPLAY_GUARD={}",
        if built { library.display().to_string() } else { String::new() }
    );
}
