//! Recipes: how to stand up a machine of a given architecture — the knowledge half of the feature.
//!
//! A recipe is **data**, validated against a closed schema (`specs/qemu-vms-specs.md` §7.1): machine
//! type, firmware, the media to attach, resources, and a tiny `expect`/`send` script for the console
//! answers an installer needs. It is stored in `<db>/vm-recipes/<id>.yml`, seeded on first start from
//! the set below, and the operator may add or override any of them.
//!
//! What a recipe can never carry is a host command, an arbitrary path or a QEMU flag. `expect`/`send`
//! writes **lines to the console**, and the argv stays the manager's business — so an unknown key is a
//! validation error rather than a way to smuggle an option past §3.2.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::definition::FirmwareRef;
use crate::images;
use crate::platform;

/// The media a recipe attaches: a ready base image, or an installer to run first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeMedia {
    /// A library item of kind `base` the target disk is overlaid from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// A library item of kind `installer` the first boot runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer: Option<String>,
}

/// How a recipe knows the install finished (§1.4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DoneWhen {
    /// A pattern the guest prints on a boot from its own target disk (a login prompt).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub console_matches: Option<String>,
    /// `target`, meaning "only after the guest booted from the target disk".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_boot: Option<String>,
}

/// The answers an installer needs, typed onto the console in order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeInstall {
    /// A pattern to wait for before the next line is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<String>,
    /// The lines to send.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub send: Vec<String>,
    /// How the manager may recognise a finished install.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_when: Option<DoneWhen>,
}

/// One recipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    /// The recipe id (the file's name without `.yml`). A create form may leave it out: it is derived
    /// from the name ([`Recipe::with_derived_id`]), and the store refuses an id that is not one.
    #[serde(default)]
    pub id: String,
    /// The display name.
    pub name: String,
    /// The architecture: which `qemu-system-*` binary it needs.
    pub arch: String,
    /// The `-machine` type; the platform's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// The CPU model, where the platform needs one (`cortex-a72`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<String>,
    /// The firmware it expects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<FirmwareRef>,
    /// The media it attaches.
    #[serde(default)]
    pub media: RecipeMedia,
    /// Memory in MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
    /// Virtual CPUs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u16>,
    /// Target disk size in GiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gb: Option<u32>,
    /// The screen, kept only so a recipe written before the choice was removed still parses (§3.6).
    ///
    /// Every machine has a screen, so this is normalized to `vnc` on save rather than offered as a
    /// choice; a value that is not a display mode is still refused by name, because a typo is not a
    /// choice either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    /// The console answers, when the recipe installs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<RecipeInstall>,
    /// One line for the picker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// A longer note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

impl Recipe {
    /// Fill in the id from the name when the caller did not give one.
    ///
    /// A create form asks for a name; the id is the file it is stored in, so deriving it here is what
    /// keeps "New recipe" a one-field decision. A name with nothing id-like in it is a sentence, not
    /// a file called `.yml`.
    pub fn with_derived_id(mut self) -> Result<Recipe, String> {
        if self.id.trim().is_empty() {
            self.id = images::id_from_name(&self.name);
            if self.id.is_empty() {
                return Err(format!("'{}' has no name to make an id from", self.name));
            }
        }
        Ok(self)
    }

    /// The machine type this recipe uses (its own, or the platform's default).
    pub fn machine(&self) -> Result<String, String> {
        match &self.machine {
            Some(machine) if !machine.trim().is_empty() => Ok(machine.clone()),
            _ => platform::default_machine(&self.arch).map(|machine| machine.to_string()),
        }
    }

    /// The media this recipe starts from, as a person reads it (`installer: debian-netinst`).
    pub fn installed_from(&self) -> String {
        if let Some(installer) = &self.media.installer {
            return format!("installer: {installer}");
        }
        match &self.media.base {
            Some(base) => format!("image: {base}"),
            None => "a blank disk".to_string(),
        }
    }

    /// The row a listing shows.
    pub fn summary(&self) -> RecipeSummary {
        RecipeSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            arch: platform::normalize_arch(&self.arch),
            machine: self.machine().unwrap_or_default(),
            summary: self.summary.clone().unwrap_or_else(|| self.installed_from()),
            installed_from: self.installed_from(),
            // The resources and the media a create form prefills from: a recipe is the template a
            // machine is made from, so the picker has to show what it would make.
            media: self.media.clone(),
            memory_mb: self.memory_mb,
            cpus: self.cpus,
            disk_gb: self.disk_gb,
            display: self.display.clone(),
        }
    }

    /// The normalized, validated form of this recipe, or the sentence saying what is wrong.
    ///
    /// Validation is the **closed schema** plus the bounds a typo would break: an unknown
    /// architecture, a media id that is not an id, a resource outside what QEMU can be asked for —
    /// and the one contradiction the schema cannot express, install steps with no installer. A
    /// recipe's screen is not a choice any more: a stored `display` is parsed (so a typo is still
    /// named) and then normalized to `vnc`, which is what a machine made from the recipe gets.
    pub fn validated(mut self) -> Result<Recipe, String> {
        self.id = images::normalize_id(&self.id)
            .map_err(|err| err.replace("media id", "recipe id"))?;
        self.name = self.name.trim().to_string();
        if self.name.is_empty() {
            return Err("a recipe needs a name".to_string());
        }
        self.arch = platform::normalize_arch(&self.arch);
        platform::platform_for(&self.arch)?;
        self.machine = self.machine.as_deref().map(str::trim).filter(|value| !value.is_empty()).map(str::to_string);
        self.cpu = self.cpu.as_deref().map(str::trim).filter(|value| !value.is_empty()).map(str::to_string);
        self.display = match self.display.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
            Some(value) => {
                crate::definition::VmDisplay::parse(value)?;
                Some(crate::definition::VmDisplay::Vnc.as_str().to_string())
            }
            None => None,
        };
        self.summary = self.summary.as_deref().map(str::trim).filter(|value| !value.is_empty()).map(str::to_string);
        self.notes = self.notes.as_deref().map(str::trim).filter(|value| !value.is_empty()).map(str::to_string);
        self.media.base = normalize_media_id("base image", &self.media.base)?;
        self.media.installer = normalize_media_id("installer", &self.media.installer)?;
        if let Some(memory) = self.memory_mb {
            if !(64..=1_048_576).contains(&memory) {
                return Err(format!("{memory} MiB is not a memory size (64 MiB … 1 TiB)"));
            }
        }
        if let Some(cpus) = self.cpus {
            if !(1..=255).contains(&cpus) {
                return Err(format!("{cpus} is not a number of CPUs (1 … 255)"));
            }
        }
        if let Some(disk) = self.disk_gb {
            if !(1..=65_536).contains(&disk) {
                return Err(format!("{disk} GB is not a disk size (1 … 65536 GB)"));
            }
        }
        if self.media.base.is_none() && self.media.installer.is_none() && self.install.is_some() {
            return Err("this recipe has install steps but no installer: nothing would run them".to_string());
        }
        Ok(self)
    }

    /// Whether the recipe names the media it needs, or only points at the library.
    ///
    /// A recipe may name an installer the library does not have yet (the shipped RISC-V one does):
    /// that is a note for the picker, not a validation error.
    pub fn missing_media(&self, library: &[String]) -> Vec<String> {
        [self.media.base.as_ref(), self.media.installer.as_ref()]
            .into_iter()
            .flatten()
            .filter(|id| !library.iter().any(|item| item == *id))
            .cloned()
            .collect()
    }
}

/// One row of `GET /api/vm-recipes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecipeSummary {
    /// The recipe id.
    pub id: String,
    /// The display name.
    pub name: String,
    /// The architecture.
    pub arch: String,
    /// The machine type.
    pub machine: String,
    /// One line about what it is.
    pub summary: String,
    /// What it installs from.
    pub installed_from: String,
    /// The media it attaches (what creating a machine from it would boot).
    pub media: RecipeMedia,
    /// Memory in MiB, when it names one.
    pub memory_mb: Option<u32>,
    /// Virtual CPUs, when it names them.
    pub cpus: Option<u16>,
    /// Target disk in GiB, when it names one.
    pub disk_gb: Option<u32>,
    /// The screen it asks for (`serial`/`vnc`), when it names one.
    pub display: Option<String>,
}

/// The recipe directory, `<db>/vm-recipes`.
#[derive(Debug, Clone)]
pub struct RecipeStore {
    dir: PathBuf,
}

impl RecipeStore {
    /// A store rooted at `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        RecipeStore { dir: dir.into() }
    }

    /// The directory the recipes live in.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Write the shipped recipes into a directory that has none yet.
    ///
    /// This happens **once**: the directory is seeded when it is created, and after that it belongs to
    /// the operator — a recipe they edit, delete or add is theirs (a deleted one is not resurrected
    /// by the next listing, which is what a per-file seed would do). An operator's own file is
    /// therefore never overwritten: a recipe is knowledge, and the one in the database wins over the
    /// one we ship.
    pub fn seed(&self) -> Result<usize, String> {
        if self.dir.exists() {
            return Ok(0);
        }
        std::fs::create_dir_all(&self.dir).map_err(|err| format!("cannot create '{}': {err}", self.dir.display()))?;
        let mut written = 0;
        for (id, text) in shipped() {
            let file = self.dir.join(format!("{id}.yml"));
            std::fs::write(&file, text).map_err(|err| format!("cannot write '{}': {err}", file.display()))?;
            written += 1;
        }
        if written > 0 {
            harness_log::info("harness-qemu", format!("seeded {written} VM recipes into '{}'", self.dir.display()));
        }
        Ok(written)
    }

    /// Write a recipe, creating it or replacing the file of the same id.
    ///
    /// The recipe is validated **first**, so a bad one writes nothing; the file is written under a
    /// temporary name and renamed, so a crash midway leaves the previous recipe (or none) rather than
    /// half a YAML document.
    pub fn save(&self, recipe: &Recipe) -> Result<Recipe, String> {
        let recipe = recipe.clone().validated()?;
        // A write is a use: the shipped set is seeded before the first file of the operator's own
        // lands beside it, exactly as a listing would seed it.
        self.seed_best_effort();
        std::fs::create_dir_all(&self.dir).map_err(|err| format!("cannot create '{}': {err}", self.dir.display()))?;
        let text = serde_yaml::to_string(&recipe)
            .map_err(|err| format!("cannot write the recipe '{}': {err}", recipe.id))?;
        let path = self.dir.join(format!("{}.yml", recipe.id));
        let temporary = self.dir.join(format!(".{}.yml.tmp", recipe.id));
        std::fs::write(&temporary, &text)
            .map_err(|err| format!("cannot write '{}': {err}", temporary.display()))?;
        if let Err(err) = std::fs::rename(&temporary, &path) {
            let _ = std::fs::remove_file(&temporary);
            return Err(format!("cannot write '{}': {err}", path.display()));
        }
        harness_log::info("harness-qemu", format!("saved VM recipe '{}' ({})", recipe.name, recipe.id));
        Ok(recipe)
    }

    /// Create a recipe. Refused when the id is taken: use [`RecipeStore::save`] to replace one.
    pub fn create(&self, recipe: &Recipe) -> Result<Recipe, String> {
        let recipe = recipe.clone().validated()?;
        self.seed_best_effort();
        if self.dir.join(format!("{}.yml", recipe.id)).exists() {
            return Err(format!(
                "a recipe '{}' is already here: edit it instead, or pick another name",
                recipe.id
            ));
        }
        self.save(&recipe)
    }

    /// Remove a recipe.
    pub fn delete(&self, id: &str) -> Result<(), String> {
        let id = recipe_id(id)?;
        self.seed_best_effort();
        let path = self.dir.join(format!("{id}.yml"));
        if !path.is_file() {
            return Err(format!("no recipe '{id}' is in this harness"));
        }
        std::fs::remove_file(&path).map_err(|err| format!("cannot remove '{}': {err}", path.display()))?;
        harness_log::info("harness-qemu", format!("removed VM recipe '{id}'"));
        Ok(())
    }

    /// Every recipe, by name.
    ///
    /// The shipped set is written on the first read rather than when the manager is built: a
    /// deployment that never uses virtual machines should not find a `vm-recipes/` directory in its
    /// database, and a listing that finds none seeds them here.
    pub fn list(&self) -> Result<Vec<RecipeSummary>, String> {
        self.seed_best_effort();
        Ok(self.all()?.iter().map(Recipe::summary).collect())
    }

    /// Seed the shipped set, logging (rather than failing) when the directory cannot be written: a
    /// read-only database still has whatever recipes it already had.
    fn seed_best_effort(&self) {
        if let Err(err) = self.seed() {
            harness_log::warn("harness-qemu", format!("could not seed the VM recipes: {err}"));
        }
    }

    /// Every recipe, parsed and validated.
    pub fn all(&self) -> Result<Vec<Recipe>, String> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(format!("cannot read '{}': {err}", self.dir.display())),
        };
        let mut recipes = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map(|ext| ext != "yml" && ext != "yaml").unwrap_or(true) {
                continue;
            }
            recipes.push(read_recipe(&path)?);
        }
        recipes.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(recipes)
    }

    /// One recipe by id.
    pub fn get(&self, id: &str) -> Result<Recipe, String> {
        self.seed_best_effort();
        let id = recipe_id(id)?;
        let path = self.dir.join(format!("{id}.yml"));
        if !path.is_file() {
            return Err(format!("no recipe '{id}' is in this harness"));
        }
        read_recipe(&path)
    }
}

/// A recipe id from user input, or the sentence saying it is not one.
fn recipe_id(id: &str) -> Result<String, String> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.contains('/') {
        return Err(format!("'{id}' is not a recipe id"));
    }
    images::normalize_id(trimmed).map_err(|err| err.replace("media id", "recipe id"))
}

/// A media id a recipe names, normalized, with the field's name in the refusal.
fn normalize_media_id(label: &str, id: &Option<String>) -> Result<Option<String>, String> {
    match id {
        Some(id) => images::normalize_id(id)
            .map(Some)
            .map_err(|err| format!("the recipe's {label}: {err}")),
        None => Ok(None),
    }
}

/// Read and validate one recipe file.
///
/// The file's name **is** the recipe's id (`§7.1`: `<db>/vm-recipes/<id>.yml`), so a body that says
/// something else is a contradiction rather than a rename.
fn read_recipe(path: &Path) -> Result<Recipe, String> {
    let text = std::fs::read_to_string(path).map_err(|err| format!("cannot read '{}': {err}", path.display()))?;
    let recipe: Recipe = serde_yaml::from_str(&text)
        .map_err(|err| format!("'{}' is not a valid recipe: {err}", path.display()))?;
    let recipe = recipe.validated().map_err(|reason| format!("'{}': {reason}", path.display()))?;
    if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
        if images::normalize_id(stem).map(|id| id != recipe.id).unwrap_or(true) {
            return Err(format!(
                "'{}' says its id is '{}': the file's name is the recipe's id",
                path.display(),
                recipe.id
            ));
        }
    }
    Ok(recipe)
}

/// The recipes shipped with the harness: the platforms with well-known serial installers, plus the
/// bare-metal shape. Deliberately not exhaustive — a host without the binary for one of them refuses
/// it with a sentence (§3.1), and an operator may add their own.
pub fn shipped() -> &'static [(&'static str, &'static str)] {
    &[
        ("debian-13-amd64-netinst", DEBIAN_AMD64),
        ("debian-13-arm64-netinst", DEBIAN_ARM64),
        ("alpine-3-amd64", ALPINE_AMD64),
        ("alpine-3-aarch64", ALPINE_ARM64),
        ("riscv64-virt", RISCV64),
        ("bare-metal-bios", BARE_METAL),
    ]
}

const DEBIAN_AMD64: &str = r#"id: debian-13-amd64-netinst
name: Debian 13 netinst (amd64)
arch: x86_64
machine: q35
media:
  installer: debian-13-amd64-netinst
memory_mb: 2048
cpus: 2
disk_gb: 20
install:
  expect: "Boot menu"
  send: ["install console=ttyS0,115200n8"]
  done_when:
    console_matches: "login:"
    after_boot: target
summary: "Debian's netinst ISO; the installer talks on ttyS0"
"#;

const DEBIAN_ARM64: &str = r#"id: debian-13-arm64-netinst
name: Debian 13 netinst (aarch64)
arch: aarch64
machine: virt
cpu: cortex-a72
media:
  installer: debian-13-arm64-netinst
memory_mb: 2048
cpus: 2
disk_gb: 20
install:
  expect: "Boot menu"
  send: ["install console=ttyAMA0,115200n8"]
  done_when:
    console_matches: "login:"
    after_boot: target
summary: "The arm64 netinst on virt; the serial console is ttyAMA0"
"#;

const ALPINE_AMD64: &str = r#"id: alpine-3-amd64
name: Alpine 3 (amd64, virt ISO)
arch: x86_64
machine: q35
media:
  installer: alpine-3-amd64-virt
memory_mb: 512
cpus: 1
disk_gb: 4
install:
  send: ["root"]
  done_when:
    console_matches: "localhost:~#"
    after_boot: target
summary: "Alpine's virt ISO: the fastest serial-console smoke test there is"
"#;

const ALPINE_ARM64: &str = r#"id: alpine-3-aarch64
name: Alpine 3 (aarch64, virt ISO)
arch: aarch64
machine: virt
cpu: cortex-a72
media:
  installer: alpine-3-aarch64-virt
memory_mb: 512
cpus: 1
disk_gb: 4
summary: "Alpine on arm64 virt; smaller than Debian and equally serial-friendly"
"#;

const RISCV64: &str = r#"id: riscv64-virt
name: RISC-V 64 (virt)
arch: riscv64
machine: virt
media:
  installer: riscv64-virt-iso
memory_mb: 2048
cpus: 2
disk_gb: 8
summary: "A riscv64 distribution on the virt machine, when this host has qemu-system-riscv64"
notes: "The distribution's own ISO must be in the library as an installer; this recipe only names it."
"#;

const BARE_METAL: &str = r#"id: bare-metal-bios
name: Bare metal (uploaded BIOS, blank disk)
arch: x86_64
machine: q35
media: {}
memory_mb: 1024
cpus: 1
disk_gb: 8
summary: "No media: boot the firmware you uploaded against a blank disk"
notes: "Use it to bring your own bootloader, or to see whether a BIOS build works at all."
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let unique = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../temp/qemu-recipes-test")
            .join(format!("{name}-{}-{unique}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_recipe_an_operator_writes_is_saved_validated_and_removable() {
        let dir = scratch("crud");
        let store = RecipeStore::new(&dir);
        store.seed().expect("the shipped set is seeded on first use");

        // Create: a create form asks for a name, and the id follows from it.
        let draft: Recipe = serde_yaml::from_str(
            "name: My Debian\narch: amd64\nmachine: q35\n\
             media:\n  installer: debian-13-amd64-netinst\n\
             memory_mb: 3072\ncpus: 4\ndisk_gb: 32\ndisplay: vnc\nsummary: mine\n",
        )
        .unwrap();
        let derived = || draft.clone().with_derived_id().expect("a name to derive an id from");
        let saved = store.create(&derived()).expect("it saves");
        assert_eq!(saved.id, "my-debian");
        assert_eq!(saved.arch, "x86_64", "the alias is normalized on the way in");
        assert_eq!(saved.display.as_deref(), Some("vnc"));

        // It is a YAML file in the recipe directory, and it reads back as itself.
        let text = std::fs::read_to_string(dir.join("my-debian.yml")).unwrap();
        assert!(text.contains("arch: x86_64"), "{text}");
        assert_eq!(store.get("my-debian").unwrap(), saved);

        // The summary carries what a picker prefills a machine from.
        let row = store.list().unwrap().into_iter().find(|row| row.id == "my-debian").unwrap();
        assert_eq!(row.machine, "q35");
        assert_eq!(row.memory_mb, Some(3072));
        assert_eq!(row.cpus, Some(4));
        assert_eq!(row.disk_gb, Some(32));
        assert_eq!(row.media.installer.as_deref(), Some("debian-13-amd64-netinst"));
        assert_eq!(row.display.as_deref(), Some("vnc"));

        // The screen is not a choice any more (§3.6): a recipe that still carries `serial` is stored as
        // the screen a machine made from it gets, so nothing can pick one.
        let legacy: Recipe = serde_yaml::from_str(
            "name: Serial one\narch: x86_64\ndisplay: serial\nmedia: {}\n",
        )
        .unwrap();
        let normalized = store.create(&legacy.with_derived_id().unwrap()).expect("it saves");
        assert_eq!(normalized.display.as_deref(), Some("vnc"), "a stored recipe records what the machine gets");

        // Creating the same id twice is refused: replacing one is `save`, and says so.
        let refused = store.create(&derived()).unwrap_err();
        assert!(refused.contains("already here"), "{refused}");
        let mut changed = saved.clone();
        changed.memory_mb = Some(4096);
        changed.name = "My Debian, bigger".to_string();
        store.save(&changed).expect("save replaces it");
        assert_eq!(store.get("my-debian").unwrap().memory_mb, Some(4096));
        assert_eq!(store.get("my-debian").unwrap().name, "My Debian, bigger");

        // Delete, and it stays deleted: seeding happens once, so the store does not resurrect it.
        store.delete("my-debian").unwrap();
        assert!(store.get("my-debian").is_err());
        assert_eq!(store.seed().expect("nothing left to seed"), 0, "the directory is the operator's now");
        assert!(!store.list().unwrap().iter().any(|row| row.id == "my-debian"));
        assert!(store.delete("my-debian").is_err(), "removing it twice is a sentence, not a panic");

        // A shipped recipe is the operator's to remove as well — that is what user-defined means.
        store.delete("bare-metal-bios").unwrap();
        assert!(!store.list().unwrap().iter().any(|row| row.id == "bare-metal-bios"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recipe_that_is_wrong_is_refused_with_a_sentence_and_writes_nothing() {
        let dir = scratch("validation");
        let store = RecipeStore::new(&dir);
        store.seed().expect("the shipped set is there to be left alone");
        let draft = |text: &str| serde_yaml::from_str::<Recipe>(text).unwrap();

        // An architecture this harness does not know.
        let refused = store.save(&draft("id: x\nname: X\narch: sparc64\nmedia: {}\n")).unwrap_err();
        assert!(refused.contains("sparc64") && refused.contains("x86_64"), "{refused}");
        // A display mode that is not one.
        let refused = store.save(&draft("id: x\nname: X\narch: x86_64\ndisplay: spice\nmedia: {}\n")).unwrap_err();
        assert!(refused.contains("spice") && refused.contains("serial, vnc"), "{refused}");
        // Resources outside what a machine can be asked for.
        let refused = store.save(&draft("id: x\nname: X\narch: x86_64\nmemory_mb: 8\nmedia: {}\n")).unwrap_err();
        assert!(refused.contains("8 MiB"), "{refused}");
        let refused = store.save(&draft("id: x\nname: X\narch: x86_64\ncpus: 0\nmedia: {}\n")).unwrap_err();
        assert!(refused.contains("0 is not a number of CPUs"), "{refused}");
        let refused = store.save(&draft("id: x\nname: X\narch: x86_64\ndisk_gb: 0\nmedia: {}\n")).unwrap_err();
        assert!(refused.contains("0 GB is not a disk size"), "{refused}");
        // A media id that is not an id.
        let refused =
            store.save(&draft("id: x\nname: X\narch: x86_64\nmedia:\n  installer: ../etc/passwd\n")).unwrap_err();
        assert!(refused.contains("installer"), "{refused}");
        // An id that is not one, and a name nothing can be derived from.
        assert!(store.save(&draft("id: ../x\nname: X\narch: x86_64\nmedia: {}\n")).is_err());
        let nameless = draft("name: '!!!'\narch: x86_64\nmedia: {}\n");
        let refused = nameless.with_derived_id().unwrap_err();
        assert!(refused.contains("no name to make an id"), "{refused}");

        // None of it was written: the book is exactly the shipped set it started from.
        assert_eq!(store.all().unwrap().len(), shipped().len(), "a refused recipe leaves no file behind");
        assert!(!dir.join("x.yml").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recipe_may_name_media_the_library_does_not_have_yet() {
        // The shipped RISC-V recipe does exactly that (§7.1): the picker says the media is missing
        // instead of the store refusing a recipe written before its ISO is uploaded.
        let store = RecipeStore::new(scratch("missing-media"));
        let recipe = store.get("riscv64-virt").unwrap();
        assert_eq!(recipe.missing_media(&[]), vec!["riscv64-virt-iso".to_string()]);
        assert!(recipe.missing_media(&["riscv64-virt-iso".to_string()]).is_empty());
        let bare = store.get("bare-metal-bios").unwrap();
        assert!(bare.missing_media(&[]).is_empty(), "a recipe with no media needs none");
    }

    #[test]
    fn the_shipped_recipes_seed_once_and_an_operators_file_wins() {
        let dir = scratch("seed");
        let store = RecipeStore::new(&dir);
        let written = store.seed().expect("the shipped set is written");
        assert_eq!(written, shipped().len());
        assert_eq!(store.seed().expect("nothing to do the second time"), 0, "an operator's edits stay");

        // Overriding one: the operator's file is what the store reads.
        std::fs::write(
            dir.join("alpine-3-amd64.yml"),
            "id: alpine-3-amd64\nname: Alpine (mine)\narch: x86_64\nmedia:\n  installer: my-alpine\n",
        )
        .unwrap();
        let recipes = store.all().expect("the recipes parse");
        let alpine = recipes.iter().find(|recipe| recipe.id == "alpine-3-amd64").unwrap();
        assert_eq!(alpine.name, "Alpine (mine)");

        // Every shipped recipe parses and validates (the list is data we are responsible for).
        let listed = store.list().expect("a listing");
        assert_eq!(listed.len(), shipped().len());
        let bare = store.get("bare-metal-bios").unwrap();
        assert_eq!(bare.machine().unwrap(), "q35");
        assert_eq!(bare.installed_from(), "a blank disk");
        let debian = store.get("debian-13-arm64-netinst").unwrap();
        assert_eq!(debian.installed_from(), "installer: debian-13-arm64-netinst");
        assert_eq!(debian.machine().unwrap(), "virt", "the recipe names its own machine type");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recipe_is_a_closed_schema() {
        // A recipe must not be able to smuggle a host command or a QEMU flag past §3.2.
        let dir = scratch("strict");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("sneaky.yml"),
            "id: sneaky\nname: Sneaky\narch: x86_64\nmedia:\n  base: something\nrun: [\"rm\", \"-rf\", \"/\"]\n",
        )
        .unwrap();
        let store = RecipeStore::new(&dir);
        let refused = store.get("sneaky").unwrap_err();
        assert!(refused.contains("not a valid recipe"), "{refused}");

        // An architecture we cannot run is refused too, with the platforms we can.
        std::fs::write(dir.join("sparc.yml"), "id: sparc\nname: Sparc\narch: sparc64\nmedia: {}\n").unwrap();
        let refused = store.get("sparc").unwrap_err();
        assert!(refused.contains("sparc64") && refused.contains("x86_64"), "{refused}");

        // Install steps with no installer are a contradiction, not a no-op.
        std::fs::write(
            dir.join("empty.yml"),
            "id: empty\nname: Empty\narch: x86_64\nmedia: {}\ninstall:\n  send: [\"hi\"]\n",
        )
        .unwrap();
        let refused = store.get("empty").unwrap_err();
        assert!(refused.contains("no installer"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_recipe_is_a_sentence_not_a_panic() {
        let store = RecipeStore::new(scratch("missing"));
        let refused = store.get("nothing-here").unwrap_err();
        assert!(refused.contains("nothing-here"), "{refused}");
        assert!(store.get("../etc/passwd").is_err(), "a path is not a recipe id");

        // Reading the store seeds the shipped set: a harness asked for a recipe before anyone wrote
        // one still knows them, and nothing was written until that first read.
        let listed = store.list().expect("the shipped set is seeded on the first read");
        assert_eq!(listed.len(), shipped().len());
    }
}
