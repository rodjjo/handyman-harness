//! The media library: the bytes an operator (or the agent) put in the database, and their specs.
//!
//! Three kinds share one shape — a directory with `image.yml` beside its files
//! (`specs/qemu-vms-specs.md` §1.0, §1.1):
//!
//! | kind | the file | how a machine uses it |
//! |---|---|---|
//! | `base` | an installed system's disk (`qcow2`, `raw`) | the target disk is an overlay backed by it |
//! | `installer` | bootable installation media (`iso`, `raw`) | attached read-only as a CD-ROM |
//! | `firmware` | a BIOS/UEFI build (`code`, and `vars` for UEFI) | attached read-only, with the vars copied per VM |
//!
//! The library is the **read-only** half of the feature: a running guest must not be able to rewrite
//! the image it booted from, so every stored file is mode `0444` inside a `0555` directory, and the
//! checksum recorded at upload is re-checked before a machine starts.
//!
//! Nothing here executes anything or knows about QEMU: it validates the *declared* specs (a wrong
//! declaration must fail now, not at boot), stores the bytes and hashes them. The one thing a caller
//! may inject is the checksum itself, which is what makes the tests host-independent.

use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::platform;

/// The three kinds of media a workspace can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    /// An already-installed system: a cloud image or a golden build.
    Base,
    /// Bootable installation media: an ISO (or a floppy image, for older systems).
    Installer,
    /// The machine's BIOS/UEFI.
    Firmware,
}

impl MediaKind {
    /// Every kind, in the order the UI shows them.
    pub const ALL: [MediaKind; 3] = [MediaKind::Base, MediaKind::Installer, MediaKind::Firmware];

    /// The word stored in `image.yml` and sent over the API.
    pub fn as_str(self) -> &'static str {
        match self {
            MediaKind::Base => "base",
            MediaKind::Installer => "installer",
            MediaKind::Firmware => "firmware",
        }
    }

    /// Parse the stored word, refusing a typo rather than guessing: the kind decides how a file is
    /// attached, so a near-miss is not a kind.
    pub fn parse(value: &str) -> Result<MediaKind, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "base" => Ok(MediaKind::Base),
            "installer" => Ok(MediaKind::Installer),
            "firmware" => Ok(MediaKind::Firmware),
            other => Err(format!("'{other}' is not a media kind (base, installer, firmware)")),
        }
    }
}

/// The two files a firmware item may have: the code QEMU executes and, for UEFI, the variable store
/// it copies per machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirmwareFiles {
    /// The BIOS/UEFI code file, beside the `image.yml`.
    pub code: String,
    /// The UEFI variable store, copied into each VM's workspace (never attached from here).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vars: Option<String>,
}

/// What a machine created from a base image starts with, overridable per VM.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaDefaults {
    /// Memory in MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
    /// Virtual CPUs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u16>,
    /// Target disk size in GiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gb: Option<u32>,
}

/// `image.yml`: the specs an operator (or an agent) declared for one media item.
///
/// `deny_unknown_fields` is deliberate (the `Config` posture): a misspelled key must be an error,
/// because the value it was meant to set is what decides which QEMU binary opens the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaSpec {
    /// The library id (the directory name). Lowercase, no separators, unique.
    pub id: String,
    /// The display name.
    pub name: String,
    /// Which of the three kinds this is. Not editable after upload.
    pub kind: MediaKind,
    /// The architecture this media runs on (`x86_64`, `aarch64`, …), normalized on the way in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    /// The `-machine` this media expects (`q35`, `virt`, …); the platform's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// The container format (`qcow2`, `raw`, `iso`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// The file name beside this `image.yml` (base and installer items).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// What the disk reports as its size (`8G`); base items only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_size: Option<String>,
    /// The boot order hint an installer item carries (`cdrom`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<String>,
    /// The files of a firmware item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<FirmwareFiles>,
    /// What a machine created from this base starts with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defaults: Option<MediaDefaults>,
    /// The primary file's SHA-256, recorded at upload (the code file, for firmware).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// The UEFI vars file's SHA-256, when the item has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256_vars: Option<String>,
    /// A free-form note shown in the library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// One role to a source file: what the caller is handing the library.
#[derive(Debug, Clone, Copy)]
pub struct MediaFile<'a> {
    /// `file` (base/installer), `code` or `vars` (firmware).
    pub role: &'a str,
    /// Where the bytes are right now.
    pub path: &'a Path,
}

/// A media item as the library sees it: the specs, the directory, and the file's size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaItem {
    /// The declared specs (with the checksums the library computed).
    pub spec: MediaSpec,
    /// `<db>/vm-images/<id>/`.
    pub dir: PathBuf,
    /// The primary file's size in bytes.
    pub size: u64,
}

impl MediaItem {
    /// The primary file (`base`/`installer`: `file`; `firmware`: the code file).
    pub fn file_path(&self) -> Option<PathBuf> {
        if self.spec.kind == MediaKind::Firmware {
            return self.spec.firmware.as_ref().map(|files| self.dir.join(&files.code));
        }
        self.spec.file.as_ref().map(|file| self.dir.join(file))
    }

    /// Every file of the item, as `(role, path)`, in the order they are attached.
    pub fn files(&self) -> Vec<(&'static str, PathBuf)> {
        match self.spec.kind {
            MediaKind::Firmware => {
                let Some(files) = &self.spec.firmware else { return Vec::new() };
                let mut all = vec![("code", self.dir.join(&files.code))];
                if let Some(vars) = &files.vars {
                    all.push(("vars", self.dir.join(vars)));
                }
                all
            }
            _ => self.spec.file.as_ref().map(|file| vec![("file", self.dir.join(file))]).unwrap_or_default(),
        }
    }

    /// The format **QEMU is told** this item's file is (`§1.5`), read from the file itself.
    ///
    /// `spec.format` is what the library recorded; this is what the bytes say. They agree for anything
    /// imported since the format was detected, and they disagree for an item that predates it (a raw
    /// `.img` recorded as `qcow2`) — for which the recorded value produced an overlay QEMU refused to
    /// open. A file that cannot be read falls back to the recorded format, so the failure is reported
    /// by the operation that needed it rather than here.
    pub fn detected_format(&self) -> String {
        self.file_path()
            .and_then(|path| detect_format(&path).ok())
            .unwrap_or_else(|| self.spec.format.clone().unwrap_or_else(|| "qcow2".to_string()))
    }

    /// The architecture this item is for.
    pub fn arch(&self) -> Option<&str> {
        self.spec.arch.as_deref()
    }
}

/// The fields an operator may correct after upload. `kind` is absent on purpose: a file uploaded as
/// an installer is not a BIOS.
#[derive(Debug, Clone, Default)]
pub struct MediaChanges {
    /// A new display name.
    pub name: Option<String>,
    /// A corrected architecture.
    pub arch: Option<String>,
    /// A corrected machine type.
    pub machine: Option<String>,
    /// A corrected format.
    pub format: Option<String>,
    /// A corrected virtual size.
    pub virtual_size: Option<String>,
    /// A corrected note.
    pub notes: Option<String>,
    /// A corrected **kind**.
    ///
    /// An upload can get this wrong and the operator is who knows which one it is: a raw `.img` is
    /// valid media as a base disk *and* as an installer, and a firmware item never had its format
    /// checked at all, so the library accepts the wrong answer without complaint. The new kind is held
    /// to the same [`validate_spec`] the upload was.
    pub kind: Option<String>,
}

/// How recently a file may have been modified and still be hashed **even on a cache hit**.
///
/// The cache's key is the file's size and modification time, and on a filesystem whose times have
/// one-second resolution a write in the same second as the copy that put the file in the library
/// leaves that stamp *identical* — "the media has not changed" would then be decided by a clock that
/// is too coarse to see the change. A stamp this fresh is hashed anyway; an older one is trusted.
const FRESH_STAMP: std::time::Duration = std::time::Duration::from_secs(2);

/// The magic a disk image starts with, and the format it means (`§1.5`).
///
/// `qemu-img info` would answer the same, but this is a 512-byte read instead of a process, and it
/// covers every format the library accepts. **Everything else is `raw`**: a raw disk image has no
/// signature, which is exactly why a wrong guess is invisible until QEMU refuses to open it.
const IMAGE_MAGICS: [(&[u8], &str); 5] = [
    (b"QFI\xfb", "qcow2"),
    (b"KDMV", "vmdk"),
    (b"<<< Oracle VM VirtualBox Disk Image >>>", "vdi"),
    (b"vhdxfile", "vhdx"),
    (b"conectix", "vpc"),
];

/// The format of a disk image file, from its own first bytes.
///
/// The library used to **believe the format it was told** — a form default of `qcow2` for every base
/// image — and copy the file as it found it. A raw `.img` (a Raspberry Pi image, say) then became a
/// library item that *claimed* to be qcow2, and the overlay built from it was created with
/// `-F qcow2`: QEMU refused to open the backing file at the first boot (*"Image is not in qcow2
/// format"*). The file's magic cannot lie, so this is what the library records now.
pub fn detect_format(path: &Path) -> Result<String, String> {
    use std::io::Read as _;
    let mut head = [0u8; 512];
    let mut file = std::fs::File::open(path).map_err(|err| format!("cannot open '{}': {err}", path.display()))?;
    let read = file.read(&mut head).map_err(|err| format!("cannot read '{}': {err}", path.display()))?;
    Ok(IMAGE_MAGICS
        .iter()
        .find(|(magic, _)| head[..read].starts_with(magic))
        .map(|(_, format)| (*format).to_string())
        .unwrap_or_else(|| "raw".to_string()))
}

/// The library, rooted at `<db>/vm-images`.
#[derive(Debug, Clone)]
pub struct MediaLibrary {
    root: PathBuf,
    /// The bytes of a file, by the version they were hashed for.
    ///
    /// **Hashing a multi-gigabyte image on every call was the bug behind "creating a machine from a
    /// base image takes a minute and the interface freezes"**: `verify` runs when a machine is created,
    /// every time one starts, and on every disk replacement, and each call read the whole file. The
    /// file's **size and modification time** are what "the same file" means, so a second call is free
    /// and a changed file is hashed again — and refused if its bytes are not the recorded ones.
    verified: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<PathBuf, (u64, std::time::SystemTime, String)>>>,
}

impl MediaLibrary {
    /// A library rooted at `root` (created lazily by the first write).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        MediaLibrary { root: root.into(), verified: Default::default() }
    }

    /// The library's root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where an upload streams its bytes before it is adopted (same filesystem, so adoption is a
    /// rename rather than a second copy of a multi-gigabyte ISO).
    pub fn incoming_dir(&self) -> PathBuf {
        self.root.join(".incoming")
    }

    /// Every item, by name.
    pub fn list(&self) -> Result<Vec<MediaItem>, String> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            // An empty library is not an error: nobody has added anything yet.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(format!("cannot read the media library '{}': {err}", self.root.display())),
        };
        let mut items = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            // `.incoming` and anything else that is not a library item (a stray file) is skipped
            // rather than reported: the listing is the library's contents, not the directory's.
            if name.starts_with('.') {
                continue;
            }
            if let Ok(item) = self.read_item(&entry.path()) {
                items.push(item);
            }
        }
        items.sort_by(|a, b| a.spec.name.to_lowercase().cmp(&b.spec.name.to_lowercase()));
        Ok(items)
    }

    /// One item by id.
    pub fn get(&self, id: &str) -> Result<MediaItem, String> {
        let dir = self.item_dir(id)?;
        if !dir.is_dir() {
            return Err(format!("no media '{id}' is in the library"));
        }
        self.read_item(&dir)
    }

    /// Add an item from one or more files on disk.
    ///
    /// The declared specs are validated first (so nothing is written for a bad declaration), the
    /// files are moved or copied into `<root>/<id>/`, hashed, and protected (`0444` inside `0555`).
    /// A file whose parent is the [incoming](Self::incoming_dir) directory is **renamed**, which is
    /// what makes an upload one write rather than two.
    pub fn add_paths(&self, mut spec: MediaSpec, files: &[MediaFile<'_>]) -> Result<MediaItem, String> {
        spec.id = normalize_id(&spec.id)?;
        spec.arch = spec.arch.as_deref().map(platform::normalize_arch);
        if let Some(machine) = spec.machine.as_deref() {
            spec.machine = Some(machine.trim().to_string());
        }
        if let Some(format) = spec.format.as_deref() {
            spec.format = Some(format.trim().to_ascii_lowercase());
        }
        let roles = self.roles_for(&mut spec, files)?;
        // **The format is detected, not believed** (`§1.5`): the file's own magic decides, so an `.img`
        // uploaded through a form whose default says `qcow2` is recorded as the raw image it is. A
        // declaration that disagrees is corrected here — with a line in the log naming both — rather
        // than becoming an overlay QEMU cannot open at the first boot.
        if matches!(spec.kind, MediaKind::Base | MediaKind::Installer) {
            if let Some((_, source, _)) = roles.first() {
                let detected = detect_format(source)?;
                let declared = spec.format.clone().unwrap_or_else(|| match spec.kind {
                    MediaKind::Installer => "iso".to_string(),
                    _ => "qcow2".to_string(),
                });
                if detected != declared {
                    harness_log::warn(
                        "harness-qemu",
                        format!(
                            "media '{}' is recorded as '{detected}' ({}), not the '{declared}' it was declared as",
                            spec.id,
                            source.display()
                        ),
                    );
                }
                spec.format = Some(detected);
            }
        }
        validate_spec(&spec)?;

        let dir = self.item_dir(&spec.id)?;
        if dir.exists() {
            return Err(format!("a media item '{}' is already in the library", spec.id));
        }
        std::fs::create_dir_all(&dir).map_err(|err| format!("cannot create '{}': {err}", dir.display()))?;
        let mut hashes: Vec<(String, String, &'static str)> = Vec::new();
        for (role, source, file_name) in &roles {
            let target = dir.join(file_name);
            store_file(source, &target)?;
            let hash = sha256_file(&target)?;
            hashes.push((hash, file_name.clone(), role));
        }
        let primary = hashes.first().ok_or_else(|| "no file was given".to_string())?;
        // The import *computed* every file's hash, so record it against the stamp that file has now:
        // the first machine created from it does not read the whole image again.
        for (hash, file_name, _) in &hashes {
            let stored = dir.join(file_name);
            if let Ok(metadata) = std::fs::metadata(&stored) {
                if let Ok(modified) = metadata.modified() {
                    self.verified.lock().expect("the verification cache").insert(
                        stored,
                        (metadata.len(), modified, hash.clone()),
                    );
                }
            }
        }
        spec.sha256 = Some(primary.0.clone());
        spec.sha256_vars = hashes.iter().find(|(_, _, role)| *role == "vars").map(|(hash, _, _)| hash.clone());
        write_spec(&dir, &spec)?;
        protect_item(&dir)?;
        harness_log::info(
            "harness-qemu",
            format!("added {} media '{}' ({}) to the library", spec.kind.as_str(), spec.name, spec.id),
        );
        self.get(&spec.id)
    }

    /// Add one more file to an existing item: the UEFI variable store of a firmware item.
    ///
    /// A firmware pair is two files in one item (`§1.1`), and an operator may well upload the code
    /// first (a plain BIOS works on its own) and add the variables when they have them. The item's
    /// specs are rewritten with the new file's name and hash.
    pub fn add_file(
        &self,
        id: &str,
        role: &str,
        file_name: &str,
        source: &Path,
    ) -> Result<MediaItem, String> {
        let mut item = self.get(id)?;
        if item.spec.kind != MediaKind::Firmware {
            return Err(format!(
                "'{}' is a {} item: only firmware has a second file",
                item.spec.name,
                item.spec.kind.as_str()
            ));
        }
        if role != "vars" {
            return Err(format!("'{role}' is not a firmware file role (code, vars)"));
        }
        let name = if file_name.trim().is_empty() {
            source
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .ok_or_else(|| format!("'{}' has no file name", source.display()))?
        } else {
            file_name.trim().to_string()
        };
        unprotect_item(&item.dir)?;
        let target = item.dir.join(&name);
        let stored = store_file(source, &target);
        if let Err(err) = stored {
            protect_item(&item.dir)?;
            return Err(err);
        }
        let hash = sha256_file(&target)?;
        let files = item.spec.firmware.get_or_insert_with(|| FirmwareFiles {
            code: String::new(),
            vars: None,
        });
        files.vars = Some(name);
        item.spec.sha256_vars = Some(hash);
        let result = write_spec(&item.dir, &item.spec);
        protect_item(&item.dir)?;
        result?;
        self.get(id)
    }

    /// Change the fields an operator may correct — the **kind** among them.
    ///
    /// The kind decides how a file is attached (a base disk is overlaid, an installer is booted,
    /// firmware is what a machine boots into), and an upload can pick the wrong one: a raw `.img` is
    /// valid as a base *and* as an installer, and a firmware item's format was never checked, so the
    /// library takes the wrong answer quietly. Living with that is how the library ends up holding a
    /// disk nobody can use, so the kind is corrected here — held to the very `validate_spec` the upload
    /// was.
    ///
    /// A `virtual_size` the new kind cannot carry is **dropped** rather than refused: it is a disk's
    /// property (`§1.5`), correcting the kind is the operator saying this is not a disk, and
    /// `MediaChanges` has no way to express "clear this field" (an absent one means "leave it alone").
    ///
    /// The kind of an item a machine is using is that machine's business — a definition overlays it as
    /// a base image, a recipe boots it as installation media — so changing it while `in_use` names
    /// machines is refused, unless `force`: the same rule `remove` follows, with the same escape.
    pub fn update(
        &self,
        id: &str,
        changes: MediaChanges,
        in_use: &[String],
        force: bool,
    ) -> Result<MediaItem, String> {
        let mut item = self.get(id)?;
        if let Some(kind) = changes.kind.clone() {
            let kind = MediaKind::parse(&kind)?;
            if kind != item.spec.kind {
                if !in_use.is_empty() && !force {
                    return Err(format!(
                        "'{}' is used by {}; changing what kind of media it is would break {}, so remove those machines first or pass force",
                        item.spec.name,
                        in_use.join(", "),
                        if in_use.len() == 1 { "it" } else { "them" }
                    ));
                }
                harness_log::info(
                    "harness-qemu",
                    format!(
                        "media '{}' is now {} (was {})",
                        item.spec.id,
                        kind.as_str(),
                        item.spec.kind.as_str()
                    ),
                );
                item.spec.kind = kind;
                if kind != MediaKind::Base {
                    item.spec.virtual_size = None;
                }
            }
        }
        if let Some(name) = changes.name {
            item.spec.name = name;
        }
        if let Some(arch) = changes.arch {
            item.spec.arch = Some(platform::normalize_arch(&arch));
        }
        if let Some(machine) = changes.machine {
            item.spec.machine = Some(machine);
        }
        if let Some(format) = changes.format {
            item.spec.format = Some(format.to_ascii_lowercase());
        }
        if let Some(size) = changes.virtual_size {
            item.spec.virtual_size = Some(size);
        }
        if let Some(notes) = changes.notes {
            item.spec.notes = Some(notes);
        }
        validate_spec(&item.spec)?;
        unprotect_item(&item.dir)?;
        let result = write_spec(&item.dir, &item.spec);
        protect_item(&item.dir)?;
        result?;
        self.get(id)
    }

    /// Remove an item. Refused while `in_use` names machines, unless `force`.
    pub fn remove(&self, id: &str, in_use: &[String], force: bool) -> Result<(), String> {
        let item = self.get(id)?;
        if !in_use.is_empty() && !force {
            return Err(format!(
                "'{}' is used by {}; remove those machines first or pass force",
                item.spec.name,
                in_use.join(", ")
            ));
        }
        unprotect_item(&item.dir)?;
        std::fs::remove_dir_all(&item.dir)
            .map_err(|err| format!("cannot remove '{}': {err}", item.dir.display()))?;
        harness_log::info("harness-qemu", format!("removed media '{}' ({id})", item.spec.name));
        Ok(())
    }

    /// Re-check an item's checksums and return it: what "this is the file that was uploaded" means
    /// before a machine boots from it.
    pub fn verify(&self, id: &str) -> Result<MediaItem, String> {
        let item = self.get(id)?;
        for (role, path) in item.files() {
            let Some(expected) = (match role {
                "vars" => item.spec.sha256_vars.as_deref(),
                _ => item.spec.sha256.as_deref(),
            }) else {
                continue;
            };
            let found = self.verified_hash(&path)?;
            if found != expected {
                return Err(format!(
                    "the library item '{}' changed on disk ({role} file {}: expected {}, found {found}); \
                     re-upload it or restore the file",
                    item.spec.name,
                    path.display(),
                    short_hash(expected),
                ));
            }
        }
        Ok(item)
    }

    /// The SHA-256 of a library file, **computed once per version of it**.
    ///
    /// A hit needs the size *and* the modification time to match what was hashed; anything else — a
    /// replaced file, a truncated one, a different file at the same path — is hashed again, so the
    /// check still refuses a library that changed under the harness. This is the difference between a
    /// create that reads three gigabytes and one that reads nothing.
    fn verified_hash(&self, path: &Path) -> Result<String, String> {
        let metadata = std::fs::metadata(path).map_err(|err| format!("cannot read '{}': {err}", path.display()))?;
        let size = metadata.len();
        let modified = metadata.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if let Some((cached_size, cached_modified, hash)) =
            self.verified.lock().expect("the verification cache").get(path)
        {
            // …and a stamp that is *still warm* is hashed again rather than trusted: two writes inside
            // one filesystem timestamp tick are indistinguishable by metadata alone (`FRESH_STAMP`).
            let fresh = modified.elapsed().map(|age| age < FRESH_STAMP).unwrap_or(false);
            if *cached_size == size && *cached_modified == modified && !fresh {
                return Ok(hash.clone());
            }
        }
        let hash = sha256_file(path)?;
        self.verified
            .lock()
            .expect("the verification cache")
            .insert(path.to_path_buf(), (size, modified, hash.clone()));
        Ok(hash)
    }

    /// The directory one item lives in.
    pub fn item_dir(&self, id: &str) -> Result<PathBuf, String> {
        let id = normalize_id(id)?;
        Ok(self.root.join(id))
    }

    /// Read one item's specs and file size from its directory.
    fn read_item(&self, dir: &Path) -> Result<MediaItem, String> {
        let file = dir.join("image.yml");
        let text = std::fs::read_to_string(&file)
            .map_err(|err| format!("cannot read '{}': {err}", file.display()))?;
        let spec: MediaSpec = serde_yaml::from_str(&text)
            .map_err(|err| format!("'{}' is not a valid image.yml: {err}", file.display()))?;
        let item = MediaItem { spec, dir: dir.to_path_buf(), size: 0 };
        let size = item.file_path().and_then(|path| std::fs::metadata(path).ok()).map(|meta| meta.len()).unwrap_or(0);
        Ok(MediaItem { size, ..item })
    }

    /// Turn the caller's files into `(role, source, file name inside the item)` triples, filling in
    /// the names the specs did not spell out.
    fn roles_for<'a>(
        &self,
        spec: &mut MediaSpec,
        files: &'a [MediaFile<'a>],
    ) -> Result<Vec<(&'static str, &'a Path, String)>, String> {
        let file_name = |path: &Path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .ok_or_else(|| format!("'{}' has no file name", path.display()))
        };
        match spec.kind {
            MediaKind::Firmware => {
                let code = files
                    .iter()
                    .find(|file| file.role == "code")
                    .ok_or_else(|| "a firmware item needs its code file (role 'code')".to_string())?;
                let vars = files.iter().find(|file| file.role == "vars");
                let code_name = spec
                    .firmware
                    .as_ref()
                    .map(|files| files.code.clone())
                    .filter(|name| !name.is_empty())
                    .map(Ok)
                    .unwrap_or_else(|| file_name(code.path))?;
                let vars_name = match vars {
                    Some(vars) => Some(
                        spec.firmware
                            .as_ref()
                            .and_then(|files| files.vars.clone())
                            .filter(|name| !name.is_empty())
                            .map(Ok)
                            .unwrap_or_else(|| file_name(vars.path))?,
                    ),
                    None => None,
                };
                spec.firmware = Some(FirmwareFiles { code: code_name.clone(), vars: vars_name.clone() });
                let mut roles = vec![("code", code.path, code_name)];
                if let (Some(vars), Some(name)) = (vars, vars_name) {
                    roles.push(("vars", vars.path, name));
                }
                Ok(roles)
            }
            _ => {
                let file = files
                    .iter()
                    .find(|file| file.role == "file")
                    .ok_or_else(|| "a base or installer item needs its file (role 'file')".to_string())?;
                let name = spec.file.clone().filter(|name| !name.is_empty()).map(Ok).unwrap_or_else(|| file_name(file.path))?;
                spec.file = Some(name.clone());
                Ok(vec![("file", file.path, name)])
            }
        }
    }
}

/// Validate a declared spec: everything that can be wrong before any byte is written.
pub fn validate_spec(spec: &MediaSpec) -> Result<(), String> {
    if spec.name.trim().is_empty() {
        return Err("the media needs a name".to_string());
    }
    match spec.kind {
        MediaKind::Base => {
            let arch = spec.arch.as_deref().ok_or("a base image needs its architecture (arch: x86_64)")?;
            platform::platform_for(arch)?;
            let format = spec.format.as_deref().unwrap_or("qcow2");
            if !["qcow2", "raw", "vmdk", "vdi", "vhdx", "qcow"].contains(&format) {
                return Err(format!("'{format}' is not a disk format a base image can be (qcow2, raw, …)"));
            }
            if spec.file.is_none() {
                return Err("a base image needs its file".to_string());
            }
        }
        MediaKind::Installer => {
            let arch = spec.arch.as_deref().ok_or("an installation image needs its architecture (arch: x86_64)")?;
            platform::platform_for(arch)?;
            let format = spec.format.as_deref().unwrap_or("iso");
            if !["iso", "raw", "img"].contains(&format) {
                return Err(format!("'{format}' is not installation media (iso, raw)"));
            }
            if let Some(size) = &spec.virtual_size {
                return Err(format!(
                    "an installation image has no virtual_size ('{size}'): it is optical media, not a disk"
                ));
            }
            if spec.file.is_none() {
                return Err("an installation image needs its file".to_string());
            }
        }
        MediaKind::Firmware => {
            let files = spec.firmware.as_ref().ok_or("a firmware item needs firmware.code (and vars, for UEFI)")?;
            if files.code.trim().is_empty() {
                return Err("a firmware item needs its code file".to_string());
            }
            if let Some(arch) = spec.arch.as_deref() {
                platform::platform_for(arch)?;
            }
        }
    }
    Ok(())
}

/// Derive a library id from a display name: lowercase, `-` between words, nothing else.
///
/// The API and the agent both offer "just upload it and call it something", so the id is derived in
/// one place rather than twice with two answers.
pub fn id_from_name(name: &str) -> String {
    let mut id = String::new();
    let mut last_dash = true;
    for character in name.trim().chars() {
        if character.is_ascii_alphanumeric() {
            id.push(character.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            id.push('-');
            last_dash = true;
        }
    }
    id.trim_matches('-').to_string()
}

/// Normalize an id: lowercase, `[a-z0-9._-]`, no path separators (it is a directory name).
pub fn normalize_id(id: &str) -> Result<String, String> {
    let trimmed = id.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("the media needs an id".to_string());
    }
    if !trimmed.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return Err(format!("'{id}' is not a valid media id (letters, digits, '-', '_', '.')"));
    }
    if trimmed.starts_with('.') {
        return Err(format!("'{id}' cannot start with a dot"));
    }
    Ok(trimmed)
}

/// The SHA-256 of a file, lower-case hex.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|err| format!("cannot open '{}': {err}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut buffer).map_err(|err| format!("cannot read '{}': {err}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// The SHA-256 of bytes (the upload path hashes the stream as it arrives).
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// The first eight characters of a hash, for a message a person reads.
fn short_hash(hash: &str) -> String {
    hash.chars().take(8).collect()
}

/// Move a file into the library (or copy it, when it comes from somewhere else).
fn store_file(source: &Path, target: &Path) -> Result<(), String> {
    if !source.is_file() {
        return Err(format!("'{}' is not a file", source.display()));
    }
    let incoming = source.parent().map(|parent| parent.file_name().map(|name| name == ".incoming").unwrap_or(false));
    if incoming == Some(true) {
        return std::fs::rename(source, target).map_err(|err| format!("cannot move '{}' into the library: {err}", source.display()));
    }
    std::fs::copy(source, target)
        .map(|_| ())
        .map_err(|err| format!("cannot copy '{}' into the library: {err}", source.display()))
}

/// Write `image.yml`.
fn write_spec(dir: &Path, spec: &MediaSpec) -> Result<(), String> {
    let text = serde_yaml::to_string(spec).map_err(|err| format!("cannot serialize the image specs: {err}"))?;
    let file = dir.join("image.yml");
    std::fs::write(&file, text).map_err(|err| format!("cannot write '{}': {err}", file.display()))
}

/// Make an item's files read-only (`0444`).
///
/// This is what keeps a guest from rewriting the image it booted from (§8). The **directory** stays
/// the operator's (`0755`): a read-only directory makes `rm -rf`, a backup tool and a restore fail in
/// ways that look like corruption, and the guarantee that matters — the bytes cannot change under a
/// running machine — is the file mode, which the API's in-use check backs up.
fn protect_item(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for entry in std::fs::read_dir(dir).map_err(|err| format!("cannot read '{}': {err}", dir.display()))?.flatten() {
            let _ = std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o444));
        }
    }
    Ok(())
}

/// Make an item's files writable again, for the one write that removes or edits it.
fn unprotect_item(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))
            .map_err(|err| format!("cannot unprotect '{}': {err}", dir.display()))?;
        for entry in std::fs::read_dir(dir).map_err(|err| format!("cannot read '{}': {err}", dir.display()))?.flatten() {
            let _ = std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o644));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory under the project's `temp/` (AGENTS.md rules 1–2).
    fn scratch(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let unique = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../temp/qemu-images-test")
            .join(format!("{name}-{}-{unique}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).expect("parent");
        std::fs::write(path, bytes).expect("fixture file");
    }

    fn base_spec(id: &str) -> MediaSpec {
        MediaSpec {
            id: id.to_string(),
            name: format!("Base {id}"),
            kind: MediaKind::Base,
            arch: Some("amd64".to_string()),
            machine: Some("q35".to_string()),
            format: Some("qcow2".to_string()),
            file: None,
            virtual_size: Some("8G".to_string()),
            boot: None,
            firmware: None,
            defaults: Some(MediaDefaults { memory_mb: Some(2048), cpus: Some(2), disk_gb: Some(20) }),
            sha256: None,
            sha256_vars: None,
            notes: None,
        }
    }

    #[test]
    fn a_disk_images_format_comes_from_its_own_bytes() {
        // §1.5, and the operator's report: a raw Raspberry Pi `.img` was recorded as `qcow2` (the form's
        // default), copied as it was, and the overlay made from it could never be opened — *"Image is
        // not in qcow2 format"*. The file's magic is what the library records now.
        let root = scratch("detect");
        let qcow2 = root.join("disk.qcow2");
        let mut header = b"QFI\xfb".to_vec();
        header.extend_from_slice(&[0u8; 64]);
        write_file(&qcow2, &header);
        assert_eq!(detect_format(&qcow2).unwrap(), "qcow2");

        let vmdk = root.join("disk.vmdk");
        write_file(&vmdk, b"KDMV\x00\x00\x00\x00");
        assert_eq!(detect_format(&vmdk).unwrap(), "vmdk");

        // A raw image has no signature at all, which is exactly why a wrong guess is invisible.
        let raw = root.join("raspios.img");
        write_file(&raw, &[0u8; 4096]);
        assert_eq!(detect_format(&raw).unwrap(), "raw");
        let empty = root.join("empty.img");
        write_file(&empty, b"");
        assert_eq!(detect_format(&empty).unwrap(), "raw", "an empty file is not a qcow2");

        // …and an import records what the file is, not what it was declared as.
        let library = MediaLibrary::new(&root.join("library"));
        let item = library
            .add_paths(base_spec("raspios"), &[MediaFile { role: "file", path: &raw }])
            .expect("the raw image is added");
        assert_eq!(item.spec.format.as_deref(), Some("raw"), "the declaration said qcow2");
        assert_eq!(item.detected_format(), "raw");
    }

    #[test]
    fn verifying_an_image_reads_it_once_and_still_catches_a_change() {
        // The cost that made *"creating a machine freezes the interface"*: `verify` hashed the whole
        // file, and it runs on the create path, on every start and on every disk replacement.
        let root = scratch("verify-cache");
        let library = MediaLibrary::new(&root);
        let source = root.join("base.qcow2");
        let mut header = b"QFI\xfb".to_vec();
        header.extend_from_slice(&[7u8; 4096]);
        write_file(&source, &header);
        let item = library
            .add_paths(base_spec("cache-base"), &[MediaFile { role: "file", path: &source }])
            .expect("the image is added");
        assert!(library.verify("cache-base").is_ok());

        // **The second check does not read the file again**: with the bytes made unreadable and the
        // size and modification time untouched, it still answers — it answered from what it read. The
        // file is aged first, because a stamp this fresh is deliberately hashed again (`FRESH_STAMP`:
        // two writes inside one filesystem tick are indistinguishable by metadata).
        let stored = item.file_path().unwrap();
        unprotect_item(&item.dir).unwrap();
        #[cfg(unix)]
        {
            let aged = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
            std::fs::File::options()
                .write(true)
                .open(&stored)
                .unwrap()
                .set_modified(aged)
                .unwrap();
            assert!(library.verify("cache-base").is_ok(), "the aged file verifies and is remembered");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&stored, std::fs::Permissions::from_mode(0o000)).unwrap();
            assert!(library.verify("cache-base").is_ok(), "the file was not read a second time");
            std::fs::set_permissions(&stored, std::fs::Permissions::from_mode(0o644)).unwrap();

            // …and a file that changed is hashed again and refused, even when the new bytes are the same
            // length as the old ones: the size and the modification time are what "the same file" means.
            let mut tampered = header.clone();
            tampered[8] = 9;
            std::fs::write(&stored, &tampered).unwrap();
            let refused = library.verify("cache-base").expect_err("a changed image is refused");
            assert!(refused.contains("changed on disk"), "{refused}");
        }
    }

    #[test]
    fn adding_a_base_image_normalizes_its_arch_and_records_the_checksum() {
        let root = scratch("add-base");
        let library = MediaLibrary::new(&root);
        let source = root.join("incoming-image.qcow2");
        write_file(&source, b"not really a qcow2, but the bytes are the bytes");

        let item = library
            .add_paths(base_spec("debian-13-amd64"), &[MediaFile { role: "file", path: &source }])
            .expect("the media is added");
        assert_eq!(item.spec.arch.as_deref(), Some("x86_64"), "the alias is normalized");
        assert_eq!(item.spec.file.as_deref(), Some("incoming-image.qcow2"), "the file name is recorded");
        assert_eq!(item.size, std::fs::metadata(&source).unwrap().len(), "the stored size is the file's");
        assert_eq!(item.spec.sha256.as_deref(), Some(sha256_file(&item.file_path().unwrap()).unwrap().as_str()));

        // It is on disk under its id, and the library lists it.
        assert!(root.join("debian-13-amd64/image.yml").is_file());
        let listed = library.list().expect("a listing");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].spec.id, "debian-13-amd64");

        // The checksum re-check passes, and a changed file is refused with the item named.
        assert!(library.verify("debian-13-amd64").is_ok());
        let stored = item.file_path().unwrap();
        unprotect_item(&item.dir).unwrap();
        std::fs::write(&stored, b"tampered").unwrap();
        let refused = library.verify("debian-13-amd64").unwrap_err();
        assert!(refused.contains("changed on disk") && refused.contains("Base debian-13-amd64"), "{refused}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_stored_item_is_read_only() {
        // The guest must not be able to rewrite the image it booted from, and neither should an
        // accident: the file is 0444 inside a 0555 directory (§8).
        let root = scratch("readonly");
        let library = MediaLibrary::new(&root);
        let source = root.join("install.iso");
        write_file(&source, b"iso bytes");
        let spec = MediaSpec {
            id: "debian-netinst".to_string(),
            name: "Debian netinst".to_string(),
            kind: MediaKind::Installer,
            arch: Some("x86_64".to_string()),
            machine: None,
            format: Some("iso".to_string()),
            file: None,
            virtual_size: None,
            boot: Some("cdrom".to_string()),
            firmware: None,
            defaults: None,
            sha256: None,
            sha256_vars: None,
            notes: None,
        };
        let item = library.add_paths(spec, &[MediaFile { role: "file", path: &source }]).expect("added");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let file = std::fs::metadata(item.file_path().unwrap()).unwrap().permissions().mode() & 0o777;
            let dir = std::fs::metadata(&item.dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(file, 0o444, "the file is read-only");
            assert_ne!(dir & 0o200, 0, "while the directory stays the operator's, so a removal or a backup works");
            assert!(
                std::fs::write(item.file_path().unwrap(), b"nope").is_err(),
                "writing the stored file fails",
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_id_is_derived_from_a_name() {
        assert_eq!(id_from_name("Debian 13 netinst (amd64)"), "debian-13-netinst-amd64");
        assert_eq!(id_from_name("  OVMF (x86_64)  "), "ovmf-x86-64");
        assert_eq!(id_from_name("!!!"), "");
        assert_eq!(id_from_name("x86_64"), "x86-64", "a separator that is not alphanumeric becomes a dash");
    }

    #[test]
    fn a_firmware_item_stores_its_pair_and_hashes_both() {
        let root = scratch("firmware");
        let library = MediaLibrary::new(&root);
        let code = root.join("OVMF_CODE.fd");
        let vars = root.join("OVMF_VARS.fd");
        write_file(&code, b"code");
        write_file(&vars, b"vars");
        let spec = MediaSpec {
            id: "ovmf-x86_64".to_string(),
            name: "OVMF (x86_64)".to_string(),
            kind: MediaKind::Firmware,
            arch: Some("x86_64".to_string()),
            machine: None,
            format: None,
            file: None,
            virtual_size: None,
            boot: None,
            firmware: None,
            defaults: None,
            sha256: None,
            sha256_vars: None,
            notes: None,
        };
        let item = library
            .add_paths(
                spec,
                &[
                    MediaFile { role: "code", path: &code },
                    MediaFile { role: "vars", path: &vars },
                ],
            )
            .expect("the firmware pair is added");
        let files = item.spec.firmware.clone().expect("the pair is recorded");
        assert_eq!(files.code, "OVMF_CODE.fd");
        assert_eq!(files.vars.as_deref(), Some("OVMF_VARS.fd"));
        assert_eq!(item.spec.sha256.as_deref(), Some(sha256_bytes(b"code").as_str()));
        assert_eq!(item.spec.sha256_vars.as_deref(), Some(sha256_bytes(b"vars").as_str()));
        assert_eq!(item.files().len(), 2, "both files are attachable");
        assert!(library.verify("ovmf-x86_64").is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_firmware_items_variables_can_arrive_after_the_code() {
        // A plain BIOS works alone; the UEFI variables are what make it a pair, and they may be
        // uploaded afterwards. The item then has two files, each with its own hash.
        let root = scratch("firmware-vars");
        let library = MediaLibrary::new(&root);
        let code = root.join("bios.bin");
        write_file(&code, b"code bytes");
        let spec = MediaSpec {
            id: "bios".to_string(),
            name: "BIOS".to_string(),
            kind: MediaKind::Firmware,
            arch: Some("x86_64".to_string()),
            machine: None,
            format: None,
            file: None,
            virtual_size: None,
            boot: None,
            firmware: None,
            defaults: None,
            sha256: None,
            sha256_vars: None,
            notes: None,
        };
        let item = library
            .add_paths(spec, &[MediaFile { role: "code", path: &code }])
            .expect("the code file is added");
        assert!(item.spec.firmware.as_ref().unwrap().vars.is_none());

        let vars = root.join("OVMF_VARS.fd");
        write_file(&vars, b"vars bytes");
        let updated = library.add_file("bios", "vars", "OVMF_VARS.fd", &vars).expect("the variables are added");
        assert_eq!(updated.spec.firmware.as_ref().unwrap().vars.as_deref(), Some("OVMF_VARS.fd"));
        assert_eq!(updated.files().len(), 2);
        assert!(library.verify("bios").is_ok(), "both files are checked");

        // A role that is not a firmware role is refused, and a base item has no second file.
        assert!(library.add_file("bios", "code", "", &vars).unwrap_err().contains("not a firmware file role"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_wrong_declaration_is_refused_before_anything_is_written() {
        let root = scratch("validate");
        let library = MediaLibrary::new(&root);
        let source = root.join("disk.qcow2");
        write_file(&source, b"bytes");

        // An installer is optical media: a virtual_size on it is a declaration error, not a field to
        // ignore (the same posture as an unknown key).
        let mut spec = base_spec("netinst");
        spec.kind = MediaKind::Installer;
        spec.format = Some("iso".to_string());
        spec.virtual_size = Some("8G".to_string());
        let refused = library.add_paths(spec, &[MediaFile { role: "file", path: &source }]).unwrap_err();
        assert!(refused.contains("no virtual_size"), "{refused}");
        assert!(!root.join("netinst").exists(), "nothing was written");

        // An unknown architecture is refused by the platform table, with the list.
        let mut spec = base_spec("mystery");
        spec.arch = Some("sparc64".to_string());
        let refused = library.add_paths(spec, &[MediaFile { role: "file", path: &source }]).unwrap_err();
        assert!(refused.contains("sparc64") && refused.contains("x86_64"), "{refused}");

        // An unknown key in the YAML is an error, not a silently dropped field.
        let dir = root.join("strict");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("image.yml"),
            "id: strict\nname: Strict\nkind: base\narch: x86_64\nformat: qcow2\nfile: disk.qcow2\nvirtual_size: 1G\nvirtal_size: 2G\n",
        )
        .unwrap();
        let refused = library.get("strict").unwrap_err();
        assert!(refused.contains("image.yml"), "{refused}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_item_in_use_is_not_removed_without_force() {
        let root = scratch("in-use");
        let library = MediaLibrary::new(&root);
        let source = root.join("disk.qcow2");
        write_file(&source, b"bytes");
        library.add_paths(base_spec("base-one"), &[MediaFile { role: "file", path: &source }]).unwrap();

        let refused = library.remove("base-one", &["debian (running)".to_string()], false).unwrap_err();
        assert!(refused.contains("debian (running)"), "the machines are named: {refused}");
        assert!(library.get("base-one").is_ok(), "and it is still there");
        library.remove("base-one", &["debian (running)".to_string()], true).expect("force removes it");
        assert!(library.get("base-one").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn editing_an_item_reprotects_it_and_leaves_the_kind_alone_when_it_is_not_named() {
        let root = scratch("edit");
        let library = MediaLibrary::new(&root);
        let source = root.join("disk.qcow2");
        write_file(&source, b"bytes");
        library.add_paths(base_spec("editable"), &[MediaFile { role: "file", path: &source }]).unwrap();

        let updated = library
            .update(
                "editable",
                MediaChanges { name: Some("Renamed".to_string()), arch: Some("arm64".to_string()), ..Default::default() },
                &[],
                false,
            )
            .expect("the specs are corrected");
        assert_eq!(updated.spec.name, "Renamed");
        assert_eq!(updated.spec.arch.as_deref(), Some("aarch64"));
        assert_eq!(updated.spec.kind, MediaKind::Base, "a kind nobody named is left as it is");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let file = std::fs::metadata(updated.file_path().unwrap()).unwrap().permissions().mode() & 0o777;
            assert_eq!(file, 0o444, "and its files are protected again");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_kind_can_be_corrected_after_an_upload_got_it_wrong() {
        // The operator's *"I can upload with this set incorrectly, so I need to be able to change this
        // when editing a VM image."* It is a real hole: a raw `.img` is valid media for a base disk
        // *and* for an installer (`validate_spec` takes `raw` for both), so the library accepts the
        // wrong answer and the machine made from it cannot boot. Correcting the kind is held to the
        // same rules the upload was — and a disk's size does not survive becoming optical media.
        let root = scratch("edit-kind");
        let library = MediaLibrary::new(&root);
        let raw = root.join("media.img");
        write_file(&raw, b"bytes");
        let mut spec = base_spec("wrong-kind");
        spec.format = None; // detected from the file's own magic
        spec.virtual_size = Some("8G".to_string());
        library.add_paths(spec, &[MediaFile { role: "file", path: &raw }]).unwrap();
        assert_eq!(library.get("wrong-kind").unwrap().spec.kind, MediaKind::Base);

        let corrected = library
            .update(
                "wrong-kind",
                MediaChanges { kind: Some("installer".to_string()), ..Default::default() },
                &[],
                false,
            )
            .expect("the kind is corrected");
        assert_eq!(corrected.spec.kind, MediaKind::Installer);
        assert_eq!(corrected.spec.virtual_size, None, "a size is a disk's property, not optical media's");

        // The new kind's own rules hold: a `qcow2` is not installation media, and the correction is
        // refused by naming what it is instead of writing a spec QEMU could never boot.
        let disk = root.join("disk.qcow2");
        write_file(&disk, b"QFI\xfbbytes");
        let mut spec = base_spec("a-disk");
        spec.format = None;
        library.add_paths(spec, &[MediaFile { role: "file", path: &disk }]).unwrap();
        let refused = library
            .update(
                "a-disk",
                MediaChanges { kind: Some("installer".to_string()), ..Default::default() },
                &[],
                false,
            )
            .expect_err("a qcow2 is not installation media");
        assert!(refused.contains("not installation media"), "{refused}");
        assert_eq!(library.get("a-disk").unwrap().spec.kind, MediaKind::Base, "and nothing was written");

        // An unknown kind is a sentence, not a kind.
        let bad = library
            .update("a-disk", MediaChanges { kind: Some("floppy".to_string()), ..Default::default() }, &[], false)
            .expect_err("an unknown kind is refused");
        assert!(bad.contains("floppy"), "{bad}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_kind_of_an_item_a_machine_uses_is_not_changed_under_it() {
        // A definition overlays a base image and a recipe boots an installer: changing what the item is
        // while a machine names it would break that machine's next start, so it is refused and the
        // refusal names the machine — unless the operator forces it, the same escape `remove` has.
        let root = scratch("edit-kind-in-use");
        let library = MediaLibrary::new(&root);
        let raw = root.join("media.img");
        write_file(&raw, b"bytes");
        let mut spec = base_spec("used");
        spec.format = None;
        library.add_paths(spec, &[MediaFile { role: "file", path: &raw }]).unwrap();

        let in_use = vec!["debian".to_string()];
        let refused = library
            .update(
                "used",
                MediaChanges { kind: Some("installer".to_string()), ..Default::default() },
                &in_use,
                false,
            )
            .expect_err("a machine is using it");
        assert!(refused.contains("debian"), "the refusal names the machine: {refused}");
        assert_eq!(library.get("used").unwrap().spec.kind, MediaKind::Base);

        // Correcting a *name* under a machine is not the kind changing: it stays allowed.
        library
            .update("used", MediaChanges { name: Some("Still a base".to_string()), ..Default::default() }, &in_use, false)
            .expect("a name is not the kind");

        let forced = library
            .update(
                "used",
                MediaChanges { kind: Some("installer".to_string()), ..Default::default() },
                &in_use,
                true,
            )
            .expect("force is the escape");
        assert_eq!(forced.spec.kind, MediaKind::Installer);
        let _ = std::fs::remove_dir_all(&root);
    }
}
