//! Recompile this crate when the frontend it **embeds** changes.
//!
//! `include_dir!` reads `frontend/build` at compile time, and cargo tracks a crate's *Rust*
//! sources — not a directory that a `macro_rules!` happened to read. Without this, a frontend-only
//! change (`npm run build` with no Rust edit) leaves the previous bundle baked into the binary:
//! the operator rebuilds, refreshes, and sees the old app, with nothing anywhere saying why.
//! `AGENTS.md` already tells a human to build the frontend first; this is the same rule told to
//! cargo.
fn main() {
    // `frontend/build` is the include root (`$CARGO_MANIFEST_DIR/../../frontend/build`). cargo
    // watches the directory recursively, so a rebuilt asset or a new favicon re-triggers the
    // compile that embeds it.
    println!("cargo:rerun-if-changed=../../frontend/build");
}
