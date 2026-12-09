//! The session's own X authority: a cookie we generate and the `.Xauthority` file that carries it.
//!
//! The goal of the display work is a screen with **no external display dependencies** — no `Xvfb`,
//! no `x11vnc` and no `xauth`. The `Xvfb` path writes its authority file by running the `xauth`
//! binary; ours writes the same Xau format directly (spec §7.2), so the cookie a sandboxed command
//! presents is one this process created.
//!
//! The file is written in the layout `os/auth.c` reads: a sequence of records, each field preceded by
//! a big-endian `u16` length — `family, address, number, name, data`. Two records carry the same
//! cookie: one for `FamilyLocal` with this host's name (what `xauth add :0` writes, and what libX11
//! matches against the local hostname) and one `FamilyWild` with an empty address (libX11's
//! fallback, which keeps a client working when the sandbox's hostname differs from ours). The
//! *server* side only reads the cookies, but the client side selects a record by family/address, so
//! both records exist.
//!
//! Enforcing it matters even though the transport is a pathname socket: the socket lives in the
//! session's runtime directory, which is a path on the **host** filesystem, and a host that already
//! serves `:0` of its own would otherwise let a client from anywhere attach to the session's screen.

use std::io;
use std::path::Path;

/// The only authorization protocol the vendored core validates.
pub const MIT_MAGIC_COOKIE: &str = "MIT-MAGIC-COOKIE-1";
/// A MIT-MAGIC-COOKIE-1 cookie is 128 bits.
pub const COOKIE_BYTES: usize = 16;

/// Xau address families: the local host, and "any address at all".
const FAMILY_LOCAL: u16 = 256;
const FAMILY_WILD: u16 = 65535;

/// One session's X authority cookie. Never rendered: `Debug` redacts it, so it cannot reach a log
/// line by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Cookie([u8; COOKIE_BYTES]);

impl Cookie {
    /// A fresh cookie from the kernel's random source.
    pub fn generate() -> io::Result<Cookie> {
        let mut bytes = [0u8; COOKIE_BYTES];
        // `/dev/urandom` rather than a userspace PRNG: nothing here needs to be reproducible, and
        // this is the same source `xauth` uses.
        std::fs::File::open("/dev/urandom")?.read_exact_into(&mut bytes)?;
        Ok(Cookie(bytes))
    }

    /// A cookie from known bytes (tests, and an embedder that manages its own secrets).
    pub fn from_bytes(bytes: [u8; COOKIE_BYTES]) -> Cookie {
        Cookie(bytes)
    }

    /// The cookie's bytes.
    pub fn as_bytes(&self) -> &[u8; COOKIE_BYTES] {
        &self.0
    }
}

impl std::fmt::Debug for Cookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cookie(<redacted>)")
    }
}

/// A small helper so `generate` reads as one expression (`File`'s own `read_exact` needs `&mut`).
trait ReadExactInto {
    fn read_exact_into(&mut self, buf: &mut [u8]) -> io::Result<()>;
}

impl ReadExactInto for std::fs::File {
    fn read_exact_into(&mut self, buf: &mut [u8]) -> io::Result<()> {
        use std::io::Read as _;
        self.read_exact(buf)
    }
}

/// Write `path` as an X authority file carrying `cookie` for `display_number` (`:0` → `"0"`).
///
/// The file is created 0600: it is a credential, and the session's runtime directory is the only
/// place anything is expected to read it from.
pub fn write_xauthority(path: &Path, display_number: u32, cookie: &Cookie) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let number = display_number.to_string();
    let host = hostname();
    let mut bytes = Vec::new();
    push_record(&mut bytes, FAMILY_LOCAL, host.as_bytes(), number.as_bytes(), cookie);
    push_record(&mut bytes, FAMILY_WILD, b"", number.as_bytes(), cookie);
    std::fs::write(path, &bytes)?;
    set_owner_only(path)?;
    Ok(())
}

/// How many display numbers a session's socket answers to.
///
/// The sandbox wrapper links `X1`…`X{MAX_DISPLAY_NUMBER}` to the session's `X0` (spec: every display
/// number is the session's own screen), and the authority file has to carry a record for each of
/// them: libX11 selects a record by the display it was asked for, so a `DISPLAY=:7` finds the `:0`
/// record only if there is one for `7`. This is the single place the range is defined.
pub const MAX_DISPLAY_NUMBER: u32 = 63;

/// Write `path` so the cookie is accepted for **every** display number the session answers to.
///
/// Used where a screen must be reachable under any `DISPLAY` a command (or a script, or a model
/// copying an environment) happens to name. Two records per number — `FamilyLocal` and `FamilyWild`
/// — exactly as [`write_xauthority`] writes them for one.
pub fn write_xauthority_for_every_display(path: &Path, cookie: &Cookie) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let host = hostname();
    let mut bytes = Vec::new();
    for number in 0..=MAX_DISPLAY_NUMBER {
        let number = number.to_string();
        push_record(&mut bytes, FAMILY_LOCAL, host.as_bytes(), number.as_bytes(), cookie);
        push_record(&mut bytes, FAMILY_WILD, b"", number.as_bytes(), cookie);
    }
    std::fs::write(path, &bytes)?;
    set_owner_only(path)?;
    Ok(())
}

/// One Xau record: `family, address, number, name, data`, every field length-prefixed big-endian.
fn push_record(out: &mut Vec<u8>, family: u16, address: &[u8], number: &[u8], cookie: &Cookie) {
    out.extend_from_slice(&family.to_be_bytes());
    for field in [address, number, MIT_MAGIC_COOKIE.as_bytes(), &cookie.0] {
        out.extend_from_slice(&(field.len() as u16).to_be_bytes());
        out.extend_from_slice(field);
    }
}

/// This host's name, as libX11's `FamilyLocal` matching will look for it.
fn hostname() -> String {
    // `/proc` first: it is what the kernel calls this host even when the environment lies.
    if let Ok(name) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let name = name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".to_string())
}

/// 0600, on the file we just wrote.
fn set_owner_only(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../temp/harness-display-auth")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn a_generated_cookie_is_sixteen_random_bytes() {
        let first = Cookie::generate().expect("urandom");
        let second = Cookie::generate().expect("urandom");
        assert_eq!(first.as_bytes().len(), COOKIE_BYTES);
        assert_ne!(first, second, "two cookies are not the same 128 bits");
        assert_eq!(format!("{first:?}"), "Cookie(<redacted>)", "never printed");
    }

    #[test]
    fn the_authority_file_is_what_the_x_server_parses() {
        // The round trip that matters: the vendored core's own decoder is what reads this file at
        // boot, so the test uses it rather than a hand-rolled reader that could agree with a bug.
        let dir = scratch("round-trip");
        let path = dir.join(".Xauthority");
        let cookie = Cookie::from_bytes([0x2a; COOKIE_BYTES]);
        write_xauthority(&path, 0, &cookie).expect("written");

        let bytes = std::fs::read(&path).expect("read back");
        let records = yserver_core::xauth::parse_records(&bytes);
        assert_eq!(records.len(), 2, "FamilyLocal and FamilyWild: {records:?}");
        for record in &records {
            assert_eq!(record.name, MIT_MAGIC_COOKIE.as_bytes());
            assert_eq!(record.data, cookie.as_bytes(), "the cookie travels verbatim");
            assert_eq!(record.number, b"0", "display :0");
        }
        assert_eq!(records[0].family, FAMILY_LOCAL);
        assert!(!records[0].address.is_empty(), "the local record names this host");
        assert_eq!(records[1].family, FAMILY_WILD);
        assert!(records[1].address.is_empty());

        // 0600, because it is a credential.
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "owner-only: {mode:o}");
    }

    #[test]
    fn the_cookie_is_carried_for_every_display_number_the_session_answers_to() {
        // A command may name any display number (`DISPLAY=:7`), and the sandbox's socket directory
        // answers all of them; the authority file therefore has to carry a record per number, or
        // libX11 finds nothing to present and the server refuses with "Authorization required".
        let dir = scratch("every-display");
        let path = dir.join(".Xauthority");
        let cookie = Cookie::from_bytes([0x33; COOKIE_BYTES]);
        write_xauthority_for_every_display(&path, &cookie).expect("written");
        let records = yserver_core::xauth::parse_records(&std::fs::read(&path).expect("read"));
        assert_eq!(records.len(), 2 * (MAX_DISPLAY_NUMBER as usize + 1), "two per number");
        for number in [0u32, 1, 7, MAX_DISPLAY_NUMBER] {
            let wanted = number.to_string();
            assert!(
                records.iter().any(|record| record.number == wanted.as_bytes() && record.data == cookie.as_bytes()),
                "a record for :{number} carries the cookie"
            );
        }
        assert!(records.iter().all(|record| record.name == MIT_MAGIC_COOKIE.as_bytes()));
    }

    #[test]
    fn a_display_number_is_written_as_the_client_will_ask_for_it() {
        let dir = scratch("display-number");
        let path = dir.join(".Xauthority");
        let cookie = Cookie::from_bytes([0x11; COOKIE_BYTES]);
        write_xauthority(&path, 7, &cookie).expect("written");
        let records = yserver_core::xauth::parse_records(&std::fs::read(&path).expect("read"));
        assert!(records.iter().all(|record| record.number == b"7"));
    }
}
