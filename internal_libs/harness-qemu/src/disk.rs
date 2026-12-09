//! The **target disk**: the machine's own disk, created inside the workspace.
//!
//! Two shapes, both created with `qemu-img` (`specs/qemu-vms-specs.md` §1.2):
//!
//! ```sh
//! # (a) from a base image: an overlay, so the library file is never written
//! qemu-img create -f qcow2 -F qcow2 -b <library>/media.qcow2 <ws>/.harness/vms/<vm>/disk.qcow2 20G
//! # (b) empty, for an installer to fill
//! qemu-img create -f qcow2 <ws>/.harness/vms/<vm>/disk.qcow2 20G
//! ```
//!
//! `qemu-img` is the one external tool this needs. It is resolved by name (or by an operator's path),
//! and a host without it says so in a sentence instead of writing a file that only looks like a disk.
//! Everything the tool prints is kept: "the overlay was created" must mean a file QEMU can open.

use std::path::{Path, PathBuf};
use std::process::Command;

/// What `qemu-img info` reports about a disk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiskInfo {
    /// The virtual size in bytes (what the guest sees).
    pub virtual_size: u64,
    /// The bytes actually allocated on the host.
    pub actual_size: u64,
    /// The backing file, when the disk is an overlay.
    pub backing: Option<PathBuf>,
}

/// The `qemu-img` binary and the operations the manager needs from it.
#[derive(Debug, Clone)]
pub struct DiskTool {
    binary: PathBuf,
}

impl DiskTool {
    /// A tool that runs `binary` (a path, or a name resolved on `PATH`).
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        DiskTool { binary: binary.into() }
    }

    /// The deployment's default: `qemu-img` from `PATH`.
    pub fn from_path() -> Self {
        DiskTool::new("qemu-img")
    }

    /// The binary this tool runs.
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    /// Whether the binary exists: an absolute path that exists, or a name found on `PATH`.
    pub fn available(&self) -> bool {
        resolve(self.binary.as_path()).is_some()
    }

    /// The sentence a caller reports when the tool is missing.
    pub fn unavailable_reason(&self) -> String {
        format!(
            "qemu-img is not installed ('{}' was not found): install qemu-utils (or the qemu package) \
             so a VM's target disk can be created",
            self.binary.display()
        )
    }

    /// Create an overlay whose backing file is a library base image.
    ///
    /// The backing file is **never written**: QEMU opens it read-only through the overlay, and the
    /// library file is read-only anyway.
    pub fn create_overlay(
        &self,
        target: &Path,
        backing: &Path,
        backing_format: &str,
        size_gb: u32,
    ) -> Result<(), String> {
        if !backing.is_file() {
            return Err(format!("the base image '{}' is not a file", backing.display()));
        }
        let size = format!("{size_gb}G");
        let args = vec![
            "create".to_string(),
            "-f".to_string(),
            "qcow2".to_string(),
            "-F".to_string(),
            backing_format.to_string(),
            "-b".to_string(),
            backing.to_string_lossy().into_owned(),
            target.to_string_lossy().into_owned(),
            size,
        ];
        self.run(&args, target)
    }

    /// Create an empty disk for an installer to fill (or for a bare machine).
    pub fn create_empty(&self, target: &Path, size_gb: u32) -> Result<(), String> {
        let size = format!("{size_gb}G");
        let args = vec![
            "create".to_string(),
            "-f".to_string(),
            "qcow2".to_string(),
            target.to_string_lossy().into_owned(),
            size,
        ];
        self.run(&args, target)
    }

    /// What the disk reports about itself, parsed from `qemu-img info --output=json`.
    pub fn info(&self, disk: &Path) -> Result<DiskInfo, String> {
        let output = self.execute(&["info", "--output=json", &disk.to_string_lossy()])?;
        let value: serde_json::Value = serde_json::from_slice(&output)
            .map_err(|err| format!("qemu-img info did not print JSON for '{}': {err}", disk.display()))?;
        Ok(DiskInfo {
            virtual_size: value.get("virtual-size").and_then(|v| v.as_u64()).unwrap_or(0),
            actual_size: value.get("actual-size").and_then(|v| v.as_u64()).unwrap_or(0),
            backing: value
                .get("backing-filename")
                .and_then(|v| v.as_str())
                .map(PathBuf::from),
        })
    }

    /// Run a `create`, checking that the file it claims to have made is really there.
    fn run(&self, args: &[String], target: &Path) -> Result<(), String> {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("cannot create '{}': {err}", parent.display()))?;
        }
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        self.execute(&borrowed)?;
        if !target.is_file() {
            return Err(format!(
                "qemu-img reported success but '{}' was not created",
                target.display()
            ));
        }
        Ok(())
    }

    /// Run the binary, returning its stdout; its stderr is the reason on failure.
    fn execute(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let binary = resolve(self.binary.as_path()).ok_or_else(|| self.unavailable_reason())?;
        let output = Command::new(&binary)
            .args(args)
            .output()
            .map_err(|err| format!("cannot run '{}': {err}", binary.display()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            let detail = if detail.is_empty() { "it printed nothing" } else { detail };
            return Err(format!("qemu-img {} failed: {detail}", args.first().copied().unwrap_or("")));
        }
        Ok(output.stdout)
    }
}

/// Resolve a binary: an explicit path as-is, a bare name against `PATH`.
fn resolve(binary: &Path) -> Option<PathBuf> {
    if binary.components().count() > 1 {
        return binary.is_file().then(|| binary.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(binary))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let unique = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../temp/qemu-disk-test")
            .join(format!("{name}-{}-{unique}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    /// A stub `qemu-img`: it records its argv and creates the file it was asked for, so the test
    /// asserts the command line without a QEMU installation (this host has none).
    fn stub_tool(root: &Path, info_json: Option<&str>) -> DiskTool {
        let path = root.join("qemu-img");
        let info = match info_json {
            Some(json) => format!("printf '%s' '{json}'"),
            None => "printf '%s' '{}'".to_string(),
        };
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {argv}\ncase \"$1\" in\n  create) last=; second=; for a in \"$@\"; do second=\"$last\"; last=\"$a\"; done; : > \"$second\" ;;\n  info) {info} ;;\nesac\n",
            argv = root.join("argv").display(),
            info = info,
        );
        // Written beside its final name and renamed into place, so a reader never sees half a script.
        //
        // It does **not** remove the `Text file busy` race this suite hits under the full gate: an exec
        // refuses a file that some process holds open for writing, and the holder here is a fork in
        // another test's thread that inherited `fs::write`'s descriptor — the rename keeps the **inode**,
        // so the child still blocks our exec until it execs itself. [`run_stub`] retries that one
        // transient error; production never rewrites `qemu-img` while it runs, so the race is the test
        // harness's own.
        let temporary = path.with_extension("writing");
        std::fs::write(&temporary, script).expect("stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755)).expect("executable");
        }
        std::fs::rename(&temporary, &path).expect("in place");
        DiskTool::new(&path)
    }

    #[test]
    fn an_overlay_names_the_backing_file_and_an_empty_disk_does_not() {
        // The two shapes of §1.2, asserted on the command line qemu-img actually receives.
        let root = scratch("argv");
        let tool = stub_tool(&root, None);
        let backing = root.join("media.qcow2");
        std::fs::write(&backing, b"base").unwrap();
        let target = root.join("ws/.harness/vms/debian/disk.qcow2");

        tool.create_overlay(&target, &backing, "qcow2", 20).expect("the overlay is created");
        assert!(target.is_file());

        let empty = root.join("ws/.harness/vms/plain/disk.qcow2");
        tool.create_empty(&empty, 8).expect("the empty disk is created");

        let recorded = std::fs::read_to_string(root.join("argv")).unwrap();
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(
            lines[0],
            format!(
                "create -f qcow2 -F qcow2 -b {} {} 20G",
                backing.display(),
                target.display()
            ),
        );
        assert_eq!(lines[1], format!("create -f qcow2 {} 8G", empty.display()));

        // A missing backing file is refused before anything is written.
        let refused = tool.create_overlay(&root.join("elsewhere.qcow2"), &root.join("nope.qcow2"), "qcow2", 4);
        assert!(refused.unwrap_err().contains("is not a file"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Run a stub-tool call, retrying **`Text file busy`**: a fork in another test's thread inherits the
    /// descriptor `fs::write` held, and Linux refuses to exec a file open for writing until that child
    /// execs. Millisecond-scale and transient; the failure it caused was the full gate reporting a
    /// different flaky test every run.
    fn run_stub<T>(mut call: impl FnMut() -> Result<T, String>) -> T {
        for attempt in 0..100 {
            match call() {
                Ok(value) => return value,
                Err(err) if err.contains("Text file busy") && attempt < 99 => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(err) => panic!("the stub tool failed: {err}"),
            }
        }
        unreachable!("the loop returns or panics")
    }

    #[test]
    fn info_reports_the_virtual_and_actual_sizes_and_the_backing_file() {
        let root = scratch("info");
        let tool = stub_tool(
            &root,
            Some(r#"{"virtual-size":21474836480,"actual-size":1048576,"backing-filename":"/db/media.qcow2"}"#),
        );
        let disk = root.join("disk.qcow2");
        std::fs::write(&disk, b"x").unwrap();
        let info = run_stub(|| tool.info(&disk));
        assert_eq!(info.virtual_size, 21_474_836_480);
        assert_eq!(info.actual_size, 1_048_576);
        assert_eq!(info.backing.as_deref(), Some(Path::new("/db/media.qcow2")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_qemu_img_is_a_sentence_not_a_silent_success() {
        let root = scratch("missing");
        let tool = DiskTool::new(root.join("no-such-tool"));
        assert!(!tool.available());
        let refused = tool.create_empty(&root.join("disk.qcow2"), 8).unwrap_err();
        assert!(refused.contains("qemu-img is not installed"), "{refused}");
        assert!(!root.join("disk.qcow2").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
