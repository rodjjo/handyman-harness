//! The **project tree**: one session's workspace, as the browser's Files tab sees it.
//!
//! The tab lists a directory and opens a file — nothing else. Every path is **relative to the
//! session's workspace root**, which is the only directory this module ever leaves: a path that
//! climbs out of it (`..`, an absolute path, a symlink pointing away) is refused before anything is
//! read, so the tab can show the project without becoming a way to read the host filesystem.
//!
//! Reading is deliberately bounded and classified rather than passed through: a text file comes back
//! as (possibly truncated) UTF-8, an image is reported as one so the browser can draw it from the
//! session's file endpoint, and anything that is not text says so instead of streaming bytes into a
//! `<pre>`. Nothing here writes.

use std::fs;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

/// The most entries one directory listing returns. A project directory past this (a build tree, a
/// `node_modules`) is cut off rather than sent whole: the tree is for finding a file, not for
/// rendering a listing nobody reads.
pub const MAX_ENTRIES: usize = 1000;

/// The most text one file returns. Past this the viewer gets the head and a `truncated` flag —
/// enough to recognise the file, bounded enough that a multi-megabyte log cannot freeze the tab.
pub const MAX_TEXT_BYTES: usize = 256 * 1024;

/// How many leading bytes are inspected for a NUL, which is what marks a file as binary here.
const SNIFF_BYTES: usize = 8000;

/// Why a path or file could not be served, in words the tab can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectError(String);

impl ProjectError {
    fn new(message: impl Into<String>) -> Self {
        ProjectError(message.into())
    }

    /// The sentence to show the operator.
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One entry of a directory: a subdirectory or a file, always with the workspace-relative path the
/// browser asks for it by.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ProjectEntry {
    /// The entry's file name.
    pub name: String,
    /// The entry's path **relative to the workspace root** (what the tab sends back).
    pub path: String,
    /// `"directory"` or `"file"`.
    pub kind: &'static str,
}

/// What one file turned out to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileView {
    /// UTF-8 text, possibly the head of a longer file (`truncated`).
    Text {
        /// The text itself.
        content: String,
        /// Whether the file was longer than [`MAX_TEXT_BYTES`].
        truncated: bool,
        /// The file's size on disk (not the returned slice's).
        bytes: u64,
    },
    /// A picture, a sound or a film: the browser plays it from `GET /api/sessions/{id}/file`.
    Media {
        /// Which player it needs (`"image"`, `"audio"`, `"video"`).
        kind: &'static str,
        /// The container, for the viewer's caption (`"png"`, `"mp3"`, `"mkv"`).
        format: &'static str,
        /// The content type the file endpoint serves it with.
        content_type: &'static str,
        /// The file's size on disk.
        bytes: u64,
    },
    /// Not text and not an image: the tab says so rather than showing mojibake.
    Binary {
        /// The file's size on disk.
        bytes: u64,
    },
}

/// What kind of media a file is — the three the viewer has a player for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    /// A picture (`<img>`).
    Image,
    /// Sound (`<audio controls>`).
    Audio,
    /// Moving pictures (`<video controls>`).
    Video,
}

impl MediaKind {
    /// The word the browser sees (`"image"`, `"audio"`, `"video"`).
    pub fn as_str(self) -> &'static str {
        match self {
            MediaKind::Image => "image",
            MediaKind::Audio => "audio",
            MediaKind::Video => "video",
        }
    }
}

/// One media file: what it is, and the content type it must be served with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Media {
    /// Which player it needs.
    pub kind: MediaKind,
    /// The container, for the viewer's caption (`"mp3"`, `"mkv"`, `"svg"`).
    pub format: &'static str,
    /// The content type the browser decodes it by.
    pub content_type: &'static str,
}

/// Recognise `path` as media, by its **magic bytes** where they decide and its **extension**
/// otherwise.
///
/// The magic is what the browser will actually decode, so it wins: a `.txt` holding a PNG is a PNG,
/// and a `.mkv` and a `.webm` (both EBML) are told apart by their extension because nothing in the
/// header says which it is. SVG is the exception the other way round: it is XML with no signature,
/// so it is recognised by its extension *and* a look at the text (`<svg` near the top), which is
/// what keeps a `notes.xml` from being served as a picture.
///
/// `head` is the file's leading bytes (see [`HEAD_BYTES`]).
pub fn media(path: &Path, head: &[u8]) -> Option<Media> {
    if let Some(format) = harness_images::detect_format(head) {
        let (format, content_type) = match format {
            harness_images::ImageFormat::Png => ("png", "image/png"),
            harness_images::ImageFormat::Jpeg => ("jpeg", "image/jpeg"),
            harness_images::ImageFormat::Gif => ("gif", "image/gif"),
            harness_images::ImageFormat::Webp => ("webp", "image/webp"),
        };
        return Some(Media { kind: MediaKind::Image, format, content_type });
    }
    let extension = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let riff = |tag: &[u8]| head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == tag;
    let starts = |prefix: &[u8]| head.starts_with(prefix);
    // MPEG audio starts with a tag (`ID3`) or a frame sync (`0xFFEx`); ADTS (AAC) is the `0xFFFx`
    // pair just above it.
    let mpeg_audio = starts(b"ID3") || matches!(head.get(0..2), Some([0xff, tag]) if matches!(tag, 0xfb | 0xf3 | 0xf2 | 0xfa));
    // Containers with a signature.
    let magic: Option<Media> = if riff(b"WAVE") {
        Some(media_of(MediaKind::Audio, "wav", "audio/wav"))
    } else if riff(b"AVI ") {
        Some(media_of(MediaKind::Video, "avi", "video/x-msvideo"))
    } else if starts(b"OggS") {
        // One container, two players: `.ogv` is video, everything else is sound.
        Some(if matches!(extension.as_str(), "ogv" | "ogg-video") {
            media_of(MediaKind::Video, "ogv", "video/ogg")
        } else {
            media_of(MediaKind::Audio, "ogg", "audio/ogg")
        })
    } else if starts(b"fLaC") {
        Some(media_of(MediaKind::Audio, "flac", "audio/flac"))
    } else if mpeg_audio {
        Some(media_of(MediaKind::Audio, "mp3", "audio/mpeg"))
    } else if head.len() >= 12 && &head[4..8] == b"ftyp" {
        // The ISO base media file format carries its brand in the next four bytes.
        Some(match &head[8..12] {
            b"M4A " | b"mp4a" => media_of(MediaKind::Audio, "m4a", "audio/mp4"),
            b"qt  " => media_of(MediaKind::Video, "mov", "video/quicktime"),
            _ => media_of(MediaKind::Video, "mp4", "video/mp4"),
        })
    } else if starts(&[0x1a, 0x45, 0xdf, 0xa3]) {
        Some(if extension == "webm" {
            media_of(MediaKind::Video, "webm", "video/webm")
        } else {
            media_of(MediaKind::Video, "mkv", "video/x-matroska")
        })
    } else if matches!(head.get(0..2), Some([0xff, tag]) if matches!(tag, 0xf1 | 0xf9)) {
        Some(media_of(MediaKind::Audio, "aac", "audio/aac"))
    } else {
        None
    };
    if magic.is_some() {
        return magic;
    }
    // No signature (or one we do not know): the extension decides, for the handful of containers a
    // browser plays.
    let by_extension = match extension.as_str() {
        "png" => media_of(MediaKind::Image, "png", "image/png"),
        "jpg" | "jpeg" | "jfif" => media_of(MediaKind::Image, "jpeg", "image/jpeg"),
        "gif" => media_of(MediaKind::Image, "gif", "image/gif"),
        "webp" => media_of(MediaKind::Image, "webp", "image/webp"),
        "avif" => media_of(MediaKind::Image, "avif", "image/avif"),
        "bmp" => media_of(MediaKind::Image, "bmp", "image/bmp"),
        "ico" => media_of(MediaKind::Image, "ico", "image/x-icon"),
        // SVG has no signature at all, so the *text* has to look like one.
        "svg" if looks_like_svg(head) => media_of(MediaKind::Image, "svg", "image/svg+xml"),
        "mp3" => media_of(MediaKind::Audio, "mp3", "audio/mpeg"),
        "m4a" => media_of(MediaKind::Audio, "m4a", "audio/mp4"),
        "aac" => media_of(MediaKind::Audio, "aac", "audio/aac"),
        "wav" => media_of(MediaKind::Audio, "wav", "audio/wav"),
        "flac" => media_of(MediaKind::Audio, "flac", "audio/flac"),
        "ogg" | "oga" | "opus" => media_of(MediaKind::Audio, "ogg", "audio/ogg"),
        "weba" => media_of(MediaKind::Audio, "weba", "audio/webm"),
        "mp4" | "m4v" => media_of(MediaKind::Video, "mp4", "video/mp4"),
        "webm" => media_of(MediaKind::Video, "webm", "video/webm"),
        "ogv" => media_of(MediaKind::Video, "ogv", "video/ogg"),
        "mov" => media_of(MediaKind::Video, "mov", "video/quicktime"),
        "avi" => media_of(MediaKind::Video, "avi", "video/x-msvideo"),
        "mkv" => media_of(MediaKind::Video, "mkv", "video/x-matroska"),
        "mpg" | "mpeg" => media_of(MediaKind::Video, "mpeg", "video/mpeg"),
        "3gp" => media_of(MediaKind::Video, "3gp", "video/3gpp"),
        _ => return None,
    };
    Some(by_extension)
}

fn media_of(kind: MediaKind, format: &'static str, content_type: &'static str) -> Media {
    Media { kind, format, content_type }
}

/// Whether the text of a `.svg` really is one (an `<svg` after whatever XML prologue).
fn looks_like_svg(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    let trimmed = text.trim_start();
    (trimmed.starts_with("<?xml") || trimmed.starts_with("<svg") || trimmed.starts_with("<!DOCTYPE svg"))
        && text.contains("<svg")
}

/// The leading bytes read to recognise a file (`media` and the text/binary decision both fit in it).
pub const HEAD_BYTES: usize = 16;

/// The media an **already-resolved** file is, with its size — or `None` when it is not media.
///
/// The caller has decided the path is one it may serve (the file endpoint resolves it against the
/// session's workspace root and the operator's path policy, exactly as the tools do); this only asks
/// what the file is, from its leading bytes and its name.
pub fn media_of_file(path: &Path) -> Result<Option<(Media, u64)>, ProjectError> {
    if path.is_dir() {
        return Err(ProjectError::new(format!("'{}' is a directory", path.display())));
    }
    let mut file = fs::File::open(path).map_err(|err| ProjectError::new(format!("could not read '{}': {err}", path.display())))?;
    let mut head = [0u8; HEAD_BYTES];
    let head_len = read_up_to(&mut file, &mut head)?;
    let bytes = file
        .metadata()
        .map(|metadata| metadata.len())
        .map_err(|err| ProjectError::new(format!("could not read '{}': {err}", path.display())))?;
    Ok(media(path, &head[..head_len]).map(|media| (media, bytes)))
}

/// Resolve `relative` inside `root`, refusing anything that leaves it.
///
/// The check is on the **resolved** path: a symlink inside the workspace that points outside it
/// resolves out and is refused, and so is `..` climbing past the root or an absolute path. The
/// workspace root itself resolves to itself, so `""` (and `"."`) means "list the root".
pub fn resolve(root: &Path, relative: &str) -> Result<PathBuf, ProjectError> {
    let relative = relative.trim();
    if relative.is_empty() || relative == "." {
        return canonical_root(root);
    }
    let as_path = Path::new(relative);
    if as_path.is_absolute() {
        return Err(ProjectError::new("the path must be relative to the workspace"));
    }
    if as_path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(ProjectError::new("the path must stay inside the workspace"));
    }
    let root = canonical_root(root)?;
    let joined = root.join(as_path);
    // The target must exist for this to be meaningful, and resolving it is what proves it is inside.
    let resolved = fs::canonicalize(&joined)
        .map_err(|err| ProjectError::new(format!("could not read '{relative}': {err}")))?;
    if !resolved.starts_with(&root) {
        return Err(ProjectError::new("the path must stay inside the workspace"));
    }
    Ok(resolved)
}

fn canonical_root(root: &Path) -> Result<PathBuf, ProjectError> {
    fs::canonicalize(root).map_err(|err| ProjectError::new(format!("the workspace is not readable: {err}")))
}

/// The workspace-relative path of `target`, or an error when it is not under `root`.
fn relative_to(root: &Path, target: &Path) -> Result<String, ProjectError> {
    let relative = target
        .strip_prefix(root)
        .map_err(|_| ProjectError::new("the path must stay inside the workspace"))?;
    Ok(relative.to_string_lossy().into_owned())
}

/// List one directory of the workspace: its subdirectories and files.
///
/// Directories come first, then files, each alphabetically — the shape a tree reads in. **Hidden
/// entries are listed too**: a leading dot is a name, not a reason to hide. The tree is the truth
/// about the workspace, and `.git`, `.env`, `.github` or the harness's own `.harness` are exactly
/// what someone opens a file tree to find — asking for them should not mean leaving the panel for a
/// shell. (The `glob` **tool** keeps a narrower rule of its own: an agent listing files recursively
/// does not want every `.git` object, so it still skips hidden entries.)
pub fn list(root: &Path, relative: &str) -> Result<(String, Vec<ProjectEntry>), ProjectError> {
    let root = canonical_root(root)?;
    let target = resolve(&root, relative)?;
    if !target.is_dir() {
        return Err(ProjectError::new(format!("'{relative}' is not a directory")));
    }
    let mut directories: Vec<ProjectEntry> = Vec::new();
    let mut files: Vec<ProjectEntry> = Vec::new();
    let entries = fs::read_dir(&target).map_err(|err| ProjectError::new(format!("could not list '{relative}': {err}")))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(relative_path) = relative_to(&root, &path) else { continue };
        // A symlink is followed only to decide what it *is*; a link out of the workspace is not
        // listed at all (it could not be opened anyway — see `resolve`).
        let Ok(metadata) = fs::metadata(&path) else { continue };
        if metadata.is_dir() {
            directories.push(ProjectEntry { name, path: relative_path, kind: "directory" });
        } else if metadata.is_file() {
            files.push(ProjectEntry { name, path: relative_path, kind: "file" });
        }
    }
    directories.sort_by(|a, b| a.name.cmp(&b.name));
    files.sort_by(|a, b| a.name.cmp(&b.name));
    directories.extend(files);
    directories.truncate(MAX_ENTRIES);
    Ok((relative_to(&root, &target)?, directories))
}

/// Read one file of the workspace, classified (see [`FileView`]).
pub fn read(root: &Path, relative: &str) -> Result<FileView, ProjectError> {
    let root = canonical_root(root)?;
    let target = resolve(&root, relative)?;
    if target.is_dir() {
        return Err(ProjectError::new(format!("'{relative}' is a directory")));
    }
    let metadata = fs::metadata(&target).map_err(|err| ProjectError::new(format!("could not read '{relative}': {err}")))?;
    let bytes = metadata.len();
    let mut file = fs::File::open(&target).map_err(|err| ProjectError::new(format!("could not read '{relative}': {err}")))?;

    // The container is decided from the leading bytes, so a large picture or film is not read into
    // memory to be recognised — the browser fetches it from the file endpoint instead.
    let mut head = [0u8; HEAD_BYTES];
    let head_len = read_up_to(&mut file, &mut head)?;
    if let Some(media) = media(&target, &head[..head_len]) {
        return Ok(FileView::Media {
            kind: media.kind.as_str(),
            format: media.format,
            content_type: media.content_type,
            bytes,
        });
    }

    // `MAX_TEXT_BYTES + 1` so "did it fit?" is answerable without a second read.
    let mut body = Vec::with_capacity(MAX_TEXT_BYTES.min(bytes as usize) + 1);
    body.extend_from_slice(&head[..head_len]);
    let mut rest = (&mut file).take((MAX_TEXT_BYTES + 1 - body.len()) as u64);
    rest.read_to_end(&mut body).map_err(|err| ProjectError::new(format!("could not read '{relative}': {err}")))?;
    let truncated = body.len() > MAX_TEXT_BYTES;
    if truncated {
        body.truncate(MAX_TEXT_BYTES);
    }
    // A NUL in the head is what `file` calls binary; a text file has none.
    if body[..body.len().min(SNIFF_BYTES)].contains(&0) {
        return Ok(FileView::Binary { bytes });
    }
    match std::str::from_utf8(&body) {
        Ok(text) => Ok(FileView::Text { content: text.to_string(), truncated, bytes }),
        // A cut in the middle of a multi-byte character is what truncation looks like; anything else
        // is not UTF-8, and the tab should say so rather than show replacement characters.
        Err(err) if truncated && err.error_len().is_none() => Ok(FileView::Text {
            content: String::from_utf8_lossy(&body[..err.valid_up_to()]).into_owned(),
            truncated,
            bytes,
        }),
        Err(_) => Ok(FileView::Binary { bytes }),
    }
}

/// Read as much as fits, without failing on a short file.
fn read_up_to(file: &mut fs::File, buffer: &mut [u8]) -> Result<usize, ProjectError> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) => return Err(ProjectError::new(format!("could not read the file: {err}"))),
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("harness-project-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn lists_directories_first_then_files_alphabetically() {
        let root = temp_dir("list");
        fs::create_dir_all(root.join("src").join("nested")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();       // hidden: listed like any other
        fs::write(root.join("README.md"), "hi").unwrap();
        fs::write(root.join("main.rs"), "fn main() {}").unwrap();
        fs::write(root.join(".env"), "SECRET=1").unwrap();    // hidden: listed like any other

        let (path, entries) = list(&root, "").unwrap();
        assert_eq!(path, "");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        // Byte order, which is what a tree in every editor shows: a leading dot sorts first, and
        // `README.md` before `main.rs`.
        assert_eq!(names, [".git", "docs", "src", ".env", "README.md", "main.rs"],
                   "directories first, then files — hidden entries included");
        let kinds: Vec<&str> = entries.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, ["directory", "directory", "directory", "file", "file", "file"]);
        // The path is what the tab asks for the entry by, relative to the root. (`entries[0]` is the
        // hidden `.git`, which is listed like any other directory and sorts first.)
        assert_eq!(entries[0].path, ".git");
        assert_eq!(entries[1].path, "docs");

        // A subdirectory lists its own children, with a path relative to the root.
        let (path, entries) = list(&root, "src").unwrap();
        assert_eq!(path, "src");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "src/nested");

        // A file is not a directory, and neither is a path that is not there.
        assert!(list(&root, "main.rs").unwrap_err().message().contains("not a directory"));
        assert!(list(&root, "nope").is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_every_path_that_leaves_the_workspace() {
        let root = temp_dir("escape");
        let outside = temp_dir("escape-outside");
        fs::write(outside.join("secret.txt"), "secret").unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub").join("ok.txt"), "fine").unwrap();
        // A symlink that points out of the workspace: listed only if it resolves inside, which this
        // does not.
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("link.txt")).unwrap();
        fs::write(root.join("sub").join("ok.txt"), "fine").unwrap();

        // Absolute, climbing, and symlinked-out paths are all refused.
        assert!(resolve(&root, "/etc/hosts").is_err());
        assert!(resolve(&root, "../escape-outside/secret.txt").is_err());
        assert!(resolve(&root, "sub/../../escape-outside/secret.txt").is_err());
        assert!(read(&root, "link.txt").unwrap_err().message().contains("inside the workspace"));
        assert!(read(&root, "../secret.txt").is_err());
        // …while the workspace's own files are readable, including through a directory.
        assert_eq!(resolve(&root, "sub/ok.txt").unwrap(), fs::canonicalize(root.join("sub/ok.txt")).unwrap());
        assert_eq!(resolve(&root, ".").unwrap(), fs::canonicalize(&root).unwrap());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn reads_text_and_reports_truncation_and_binary() {
        let root = temp_dir("read");
        fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();
        let view = read(&root, "main.rs").unwrap();
        assert_eq!(view, FileView::Text { content: "fn main() {}\n".into(), truncated: false, bytes: 13 });

        // A file larger than the cap comes back as its head, flagged.
        let big = "x".repeat(MAX_TEXT_BYTES + 500);
        fs::write(root.join("big.txt"), &big).unwrap();
        match read(&root, "big.txt").unwrap() {
            FileView::Text { content, truncated, bytes } => {
                assert!(truncated);
                assert_eq!(content.len(), MAX_TEXT_BYTES);
                assert_eq!(bytes as usize, big.len());
            }
            other => panic!("expected truncated text, got {other:?}"),
        }

        // A multi-byte character straddling the cut is dropped, not mangled into mojibake.
        let accented = "é".repeat(MAX_TEXT_BYTES); // 2 bytes each: the cap lands mid-character
        fs::write(root.join("accented.txt"), &accented).unwrap();
        match read(&root, "accented.txt").unwrap() {
            FileView::Text { content, truncated, .. } => {
                assert!(truncated);
                assert!(content.chars().all(|c| c == 'é'), "no replacement characters");
            }
            other => panic!("expected text, got {other:?}"),
        }

        // A NUL byte, and bytes that are not UTF-8, are reported as binary.
        fs::write(root.join("bin"), b"\x00\x01\x02binary").unwrap();
        assert!(matches!(read(&root, "bin").unwrap(), FileView::Binary { .. }));
        fs::write(root.join("latin.txt"), [0xff, 0xfe, 0x41]).unwrap();
        assert!(matches!(read(&root, "latin.txt").unwrap(), FileView::Binary { .. }));

        // A picture, a sound and a film are reported as media (the browser plays them from the file
        // endpoint), recognised by their magic bytes where there are any and their extension where
        // there are not.
        fs::write(root.join("shot.png"), b"\x89PNG\r\n\x1a\nrest").unwrap();
        assert_eq!(read(&root, "shot.png").unwrap(), FileView::Media {
            kind: "image",
            format: "png",
            content_type: "image/png",
            bytes: 12,
        });
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg"><rect/></svg>"#;
        fs::write(root.join("logo.svg"), svg).unwrap();
        assert_eq!(read(&root, "logo.svg").unwrap(), FileView::Media {
            kind: "image",
            format: "svg",
            content_type: "image/svg+xml",
            bytes: svg.len() as u64,
        });
        // An XML file that is not an SVG stays text, whatever it is called.
        fs::write(root.join("notes.xml"), "<notes><n>1</n></notes>").unwrap();
        assert!(matches!(read(&root, "notes.xml").unwrap(), FileView::Text { .. }));
        let mp3 = b"ID3\x03\x00rest";
        fs::write(root.join("track.mp3"), mp3).unwrap();
        assert_eq!(read(&root, "track.mp3").unwrap(), FileView::Media {
            kind: "audio",
            format: "mp3",
            content_type: "audio/mpeg",
            bytes: mp3.len() as u64,
        });
        // A RIFF container is told apart by what follows `RIFF`.
        fs::write(root.join("clip.wav"), b"RIFF\x24\x00\x00\x00WAVEfmt ").unwrap();
        assert!(matches!(read(&root, "clip.wav").unwrap(), FileView::Media { kind: "audio", format: "wav", .. }));
        fs::write(root.join("clip.avi"), b"RIFF\x24\x00\x00\x00AVI LIST").unwrap();
        assert!(matches!(read(&root, "clip.avi").unwrap(), FileView::Media { kind: "video", format: "avi", .. }));
        // One EBML container, two names: the extension decides between them.
        fs::write(root.join("film.mkv"), b"\x1a\x45\xdf\xa3rest").unwrap();
        assert!(matches!(read(&root, "film.mkv").unwrap(), FileView::Media { kind: "video", format: "mkv", .. }));
        fs::write(root.join("film.webm"), b"\x1a\x45\xdf\xa3rest").unwrap();
        assert!(matches!(read(&root, "film.webm").unwrap(), FileView::Media { kind: "video", format: "webm", .. }));
        // An ISO base media file: the brand says sound or film.
        fs::write(root.join("song.m4a"), b"\x00\x00\x00\x18ftypM4A rest").unwrap();
        assert!(matches!(read(&root, "song.m4a").unwrap(), FileView::Media { kind: "audio", format: "m4a", .. }));
        fs::write(root.join("movie.mp4"), b"\x00\x00\x00\x18ftypisomrest").unwrap();
        assert!(matches!(read(&root, "movie.mp4").unwrap(), FileView::Media { kind: "video", format: "mp4", .. }));
        // No signature at all: the extension is what the viewer has to go on (a container the
        // browser may well refuse to decode, which is the player's error to show, not ours)…
        fs::write(root.join("what.mp3"), b"\x00\x01\x02not really").unwrap();
        assert!(matches!(read(&root, "what.mp3").unwrap(), FileView::Media { kind: "audio", format: "mp3", .. }));
        fs::write(root.join("what.ogg"), b"\x00\x01\x02not really").unwrap();
        assert!(matches!(read(&root, "what.ogg").unwrap(), FileView::Media { kind: "audio", format: "ogg", .. }));
        // …and with neither a signature nor a known extension it is simply binary.
        fs::write(root.join("what.bin"), b"\x00\x01\x02not really").unwrap();
        assert!(matches!(read(&root, "what.bin").unwrap(), FileView::Binary { .. }));
        // A directory is not a file, and an empty file is text.
        assert!(read(&root, "").unwrap_err().message().contains("is a directory"));
        fs::write(root.join("empty.txt"), "").unwrap();
        assert_eq!(read(&root, "empty.txt").unwrap(), FileView::Text { content: String::new(), truncated: false, bytes: 0 });
        let _ = fs::remove_dir_all(&root);
    }
}
