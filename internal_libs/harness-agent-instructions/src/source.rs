//! The filesystem seam.
//!
//! Discovery, reconciliation, and rendering never touch the disk directly: they go
//! through [`FileSource`], so the whole capability is unit-tested with an in-memory
//! tree (and a future sandboxed or remote provider only has to implement this one
//! trait).

use std::path::Path;

/// Reads instruction files and probes for their existence.
pub trait FileSource: Send + Sync {
    /// Read a file's contents, or `None` if it does not exist / cannot be read /
    /// is not valid UTF-8.
    fn read(&self, path: &Path) -> Option<String>;

    /// Whether `path` exists as a file. The default answers by trying to read it.
    fn exists(&self, path: &Path) -> bool {
        self.read(path).is_some()
    }

    /// Whether `path` exists and is a directory.
    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    /// Whether anything (file *or* directory) exists at `path`. The project-root
    /// walk uses this because a marker like `.git` is usually a directory.
    fn path_exists(&self, path: &Path) -> bool {
        self.exists(path) || self.is_dir(path)
    }
}

/// The real filesystem.
#[derive(Debug, Default)]
pub struct FileSystem;

impl FileSource for FileSystem {
    fn read(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn exists(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }
}
