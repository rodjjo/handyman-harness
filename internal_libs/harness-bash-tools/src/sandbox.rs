//! Wiring between the operator's [`PathPolicy`] and the `harness-sandbox-exec` wrapper.
//!
//! Both shell modalities (`bash` and `bash_persistent`) spawn the wrapper instead of
//! `bash` directly, so Landlock confines only the sandboxed child:
//!
//! ```text
//!   harness-sandbox-exec --workspace <ws> [--read <root>]… -- bash …
//! ```
//!
//! The policy is a **shared, live handle**: the settings API replaces the value and the
//! next command picks it up. Enforcement is **fail-closed** — if the wrapper cannot be
//! found or Landlock is unavailable, [`wrap_command`] returns `Err` and the caller
//! refuses to run the command rather than running it unsandboxed.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use harness_sandbox::PathPolicy;
// The shared, live policy handle lives in `harness-sandbox` so the filesystem tools use
// the same one; re-exported here for the bash runtime's callers.
pub use harness_sandbox::{policy_snapshot, shared_policy, SharedPathPolicy};

// The wrapper contract (discovery, the profile, the argv) lives in `harness-sandbox`, so the
// desktop's X server is wrapped by exactly the same code as a shell command; re-exported here
// because this is where the bash runtime has always looked for it.
pub use harness_sandbox::exec::{
    empty_home_enabled, enforcement_ready, wrap_command_with, wrapper_path,
    SandboxProfile, WRAPPER_NAME,
};

/// Build the wrapper argv for `program args…` under `policy` in `workspace`, with no
/// process-side profile: Landlock only, exactly the pre-isolation invocation.
pub fn wrap_command(policy: &PathPolicy, workspace: &Path, program: &str, args: &[&str]) -> Result<(PathBuf, Vec<OsString>), String> {
    wrap_command_with(&SandboxProfile::default(), policy, workspace, program, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wrapper_is_found_next_to_or_above_the_test_binary() {
        // `cargo test -p harness-bash-tools` builds the bin, so it must resolve.
        let found = wrapper_path();
        assert!(found.is_some(), "harness-sandbox-exec should be built next to the test binary");
        assert!(found.unwrap().is_file());
    }

    #[test]
    fn wrap_command_carries_the_workspace_the_read_roots_and_the_program() {
        let policy = PathPolicy::new();
        let (program, argv) = wrap_command(&policy, Path::new("/ws"), "bash", &["-c", "echo hi"]).expect("wrap");
        assert!(program.to_string_lossy().ends_with(WRAPPER_NAME));
        let argv: Vec<String> = argv.into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(argv[0], "--workspace");
        assert_eq!(argv[1], "/ws");
        assert!(argv.contains(&"--".to_string()));
        let sep = argv.iter().position(|a| a == "--").unwrap();
        assert_eq!(&argv[sep + 1..], &["bash".to_string(), "-c".to_string(), "echo hi".to_string()]);
        // The default policy grants the tree — **except every user's home**, which is closed by
        // `private_homes` whether or not an operator blocked anything: the grants are the enumeration
        // around that closure.
        let reads: Vec<String> = argv
            .windows(2)
            .filter(|pair| pair[0] == "--read")
            .map(|pair| pair[1].clone())
            .collect();
        assert!(!reads.is_empty(), "the policy grants what a shell needs: {argv:?}");
        for home in harness_sandbox::home::roots() {
            assert!(
                !reads.iter().any(|root| Path::new(root).starts_with(&home)),
                "no home is granted to a sandboxed process ({home:?}): {reads:?}"
            );
        }
        assert!(reads.iter().any(|root| root == "/usr" || root == "/"), "the system base is granted: {reads:?}");
        assert!(!argv.contains(&"--list".to_string()), "nothing is blocked, so there is no listing tier");
    }

    #[test]
    fn the_profile_decides_whether_the_wrapper_isolates() {
        let policy = PathPolicy::new();
        // The default profile is the pre-isolation invocation: Landlock only.
        let (_, argv) = wrap_command(&policy, Path::new("/ws"), "bash", &["-c", "true"]).expect("wrap");
        let argv: Vec<String> = argv.into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(!argv.contains(&"--isolate".to_string()), "{argv:?}");

        // Isolated: namespaces, a fresh /dev and /proc, before the separator.
        let (_, argv) = wrap_command_with(&SandboxProfile::isolated(), &policy, Path::new("/ws"), "bash", &["-c", "true"]).expect("wrap");
        let argv: Vec<String> = argv.into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let sep = argv.iter().position(|a| a == "--").unwrap();
        assert!(argv[..sep].contains(&"--isolate".to_string()), "{argv:?}");

        // The session directories ride along, and imply the namespaces even when the
        // profile did not ask for them.
        let profile = SandboxProfile {
            bind_sockets: Vec::new(),
            isolate: false,
            empty_home: false,
            tmp: Some(PathBuf::from("/rt/tmp")),
            shm: Some(PathBuf::from("/rt/shm")),
            unshare_net: false,
            guard_display: false,
            gpu_classes: Vec::new(),
            devices: Vec::new(),
            pass_fds: Vec::new(),
            write_roots: Vec::new(),
            read_roots: Vec::new(),
            vm_tap: None,
        };
        let (_, argv) = wrap_command_with(&profile, &policy, Path::new("/ws"), "bash", &["-c", "true"]).expect("wrap");
        let argv: Vec<String> = argv.into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let sep = argv.iter().position(|a| a == "--").unwrap();
        assert!(argv[..sep].contains(&"--isolate".to_string()), "namespaces are implied: {argv:?}");
        assert!(argv.windows(2).any(|w| w == ["--tmp".to_string(), "/rt/tmp".to_string()]), "{argv:?}");
        assert!(argv.windows(2).any(|w| w == ["--shm".to_string(), "/rt/shm".to_string()]), "{argv:?}");
        assert_eq!(&argv[sep + 1..], &["bash".to_string(), "-c".to_string(), "true".to_string()]);
    }

    #[test]
    fn the_gpu_classes_reach_the_wrapper_only_when_a_workspace_has_them() {
        use harness_sandbox::gpu::GpuClass;
        let policy = PathPolicy::new();
        let with_gpu = SandboxProfile {
            isolate: true,
            gpu_classes: vec![GpuClass::Render, GpuClass::Kfd],
            ..SandboxProfile::isolated()
        };
        let (_, argv) = wrap_command_with(&with_gpu, &policy, Path::new("/ws"), "bash", &["-c", "true"]).expect("wrap");
        let argv: Vec<String> = argv.into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(
            argv.windows(2).any(|pair| pair == ["--gpu-classes".to_string(), "render,kfd".to_string()]),
            "the classes are named for the wrapper: {argv:?}",
        );

        // The default profile — every workspace that has not switched GPU access on — asks for none,
        // and the wrapper then binds no device node at all.
        let (_, argv) = wrap_command_with(&SandboxProfile::isolated(), &policy, Path::new("/ws"), "bash", &["-c", "true"]).expect("wrap");
        let argv: Vec<String> = argv.into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(!argv.iter().any(|arg| arg == "--gpu-classes"), "no flag, no GPU: {argv:?}");
    }

    #[test]
    fn a_named_device_grant_reaches_the_wrapper_with_its_access() {
        // A device granted by name is the VM feature's `/dev/kvm`: the flag says which node and
        // whether the program may write it, and the wrapper binds exactly that.
        let policy = PathPolicy::new();
        let profile = SandboxProfile::isolated()
            .with_device(harness_sandbox::exec::DeviceGrant::read_write("/dev/kvm"))
            .with_device(harness_sandbox::exec::DeviceGrant::read_only("/dev/nvidia0"));
        let (_, argv) = wrap_command_with(&profile, &policy, Path::new("/ws"), "qemu-system-x86_64", &[]).expect("wrap");
        let argv: Vec<String> = argv.into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(
            argv.windows(2).any(|pair| pair == ["--device".to_string(), "/dev/kvm".to_string()]),
            "a read-write grant: {argv:?}",
        );
        assert!(
            argv.windows(2).any(|pair| pair == ["--device-readonly".to_string(), "/dev/nvidia0".to_string()]),
            "and a read-only one: {argv:?}",
        );

        // The default profile grants no device by name: an unaware caller cannot hand a sandboxed
        // process a host device by accident.
        let (_, argv) = wrap_command_with(&SandboxProfile::isolated(), &policy, Path::new("/ws"), "true", &[]).expect("wrap");
        let argv: Vec<String> = argv.into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(!argv.iter().any(|arg| arg.starts_with("--device")), "{argv:?}");
    }

    #[test]
    fn a_passed_descriptor_reaches_the_wrapper_as_a_number() {
        // The VM conduit: the fd is inherited by `exec`; the flag is how the wrapper knows to verify
        // it before the program starts (specs/qemu-vms-specs.md §4.5).
        let policy = PathPolicy::new();
        let profile = SandboxProfile::isolated().with_pass_fd(7).with_pass_fd(9);
        let (_, argv) = wrap_command_with(&profile, &policy, Path::new("/ws"), "qemu-system-x86_64", &[]).expect("wrap");
        let argv: Vec<String> = argv.into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(
            argv.windows(2).any(|pair| pair == ["--pass-fd".to_string(), "7".to_string()]),
            "the conduit's descriptor is named for the wrapper: {argv:?}",
        );
        assert!(argv.windows(2).any(|pair| pair == ["--pass-fd".to_string(), "9".to_string()]), "{argv:?}");
        // And nothing is passed when nobody asked.
        let (_, argv) = wrap_command_with(&SandboxProfile::isolated(), &policy, Path::new("/ws"), "true", &[]).expect("wrap");
        let argv: Vec<String> = argv.into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(!argv.iter().any(|arg| arg == "--pass-fd"), "{argv:?}");
    }

    #[test]
    fn wrap_command_adds_the_listing_tier_around_a_blocked_path() {
        // A block turns the read grant of `/` into a per-branch enumeration and adds one
        // `ReadDir | Execute`-only grant, without which the directories above the block would
        // not even be listable.
        let policy = PathPolicy { blocked: vec![PathBuf::from("/secret")], allow_read: vec![], allow_list_only: false , ..Default::default() };
        let (_, argv) = wrap_command(&policy, Path::new("/ws"), "bash", &["-c", "ls /"]).expect("wrap");
        let argv: Vec<String> = argv.into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(argv.windows(2).any(|w| w == ["--list".to_string(), "/".to_string()]), "{argv:?}");
        assert!(
            !argv.windows(2).any(|w| w == ["--read".to_string(), "/".to_string()]),
            "the contents of `/` are no longer granted wholesale: {argv:?}",
        );
    }
}
