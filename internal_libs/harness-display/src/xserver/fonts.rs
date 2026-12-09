//! Core fonts: what a client can list, open, and draw text with.
//!
//! The X11 *core* font path is a name service plus a rasterizer. A client asks for XLFD names
//! (`ListFonts`), opens one (`OpenFont`), asks how wide a string is (`QueryTextExtents`) and draws it
//! (`ImageText8`, `PolyText8`). Without a catalogue the honest-but-useless answer is "no fonts": that
//! is what this server shipped until now, and it is why `xterm` refused to start ("unable to locate a
//! suitable font") and `xclock` asked and drew nothing.
//!
//! The two libraries are the ones upstream's KMS backend uses, and the ones `Xvfb` itself needs:
//!
//! * **fontconfig** turns the name a client asks for — an alias like `fixed`, a `6x13`, an XLFD
//!   pattern — into a real font file on this machine.
//! * **freetype** rasterizes it, in monochrome (`FT_LOAD_TARGET_MONO`), which is the 1-bit form the
//!   core protocol's text requests draw with.
//!
//! The catalogue is deliberately small and *named*: a handful of aliases (the fixed-size family and
//! the three generic families) with an XLFD derived from the real face. Every name we hand out in
//! `ListFonts` is a name `OpenFont` can resolve, because the two go through the same list — the rule
//! libX11's `XCreateFontSet` depends on when it re-opens the `XA_FONT` property we reported.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use yserver_protocol::x11::{CharInfo, FontMetrics, FontPropValue};

/// The X font path: the directories whose `fonts.dir` (file → XLFD) and `fonts.alias` (a name a
/// client asks for → the XLFD it stands for) this server serves.
///
/// This is where `Xvfb` and every other X server get their core fonts, and reading the same two files
/// is what makes our catalogue *the font path* rather than a list we invented: `fonts.alias` is what
/// answers `fixed` and `9x15`, and `fonts.dir` is what answers the long XLFD `xterm` opens at
/// startup. The files are plain text, and the fonts they name are PCF bitmaps that freetype loads
/// directly.
const FONT_PATHS: &[&str] = &["/usr/share/fonts/X11/misc", "/usr/share/fonts/X11/75dpi"];

/// The scalable families to add on top of the bitmap path, resolved through fontconfig:
/// `(alias, family, pixel size, spacing, the family name to report in the XLFD)`.
///
/// These are what a client gets when it asks for `sans`/`serif`/`monospace` by name, which the
/// bitmap path has no entry for.
const FAMILIES: &[(&str, &str, u32, char, &str)] = &[
    ("monospace", "monospace", 14, 'c', "monospace"),
    ("courier", "monospace", 14, 'c', "courier"),
    ("sans", "sans-serif", 14, 'p', "sans-serif"),
    ("sans-serif", "sans-serif", 14, 'p', "sans-serif"),
    ("helvetica", "sans-serif", 14, 'p', "helvetica"),
    ("serif", "serif", 14, 'p', "serif"),
    ("times", "serif", 14, 'p', "times"),
];

/// One resolved catalogue entry: a name, and the file behind it.
pub struct Entry {
    /// The short name a client asks for (`fixed`, `9x15`).
    pub alias: String,
    /// The XLFD this entry answers to: what `ListFonts` reports and `OpenFont` resolves.
    pub xlfd: String,
    path: PathBuf,
    index: i32,
    /// The pixel size the face is rendered at.
    pub pixels: u32,
    /// `c` (character cell) or `p` (proportional), as the XLFD's spacing field reports it.
    pub spacing: char,
    /// The face's family name, as fontconfig resolved it.
    pub family: String,
}

/// The names this server can serve, resolved once at startup.
pub struct Catalogue {
    entries: Vec<Entry>,
    /// `fonts.alias`: a short name X clients use (`fixed`, `9x15`, `variable`, …) and the XLFD it
    /// stands for. Kept beside the entries because several names can point at one font.
    aliases: Vec<(String, String)>,
}

impl Catalogue {
    /// Resolve the catalogue: the X font path first, then the scalable families.
    ///
    /// Anything that is not on this machine is skipped rather than fatal: a machine with no fonts at
    /// all gets an empty catalogue, and `ListFonts` says so honestly.
    pub fn new() -> Catalogue {
        let mut entries = Vec::new();
        let mut aliases = Vec::new();
        for directory in FONT_PATHS {
            let directory = Path::new(directory);
            if let Ok(text) = std::fs::read_to_string(directory.join("fonts.dir")) {
                for (file, xlfd) in parse_fonts_dir(&text) {
                    let path = directory.join(&file);
                    if !path.is_file() {
                        continue;
                    }
                    let (family, pixels, spacing) = xlfd_shape(&xlfd);
                    entries.push(Entry {
                        alias: file_stem(&file),
                        xlfd,
                        path,
                        index: 0,
                        pixels,
                        spacing,
                        family,
                    });
                }
            }
            if let Ok(text) = std::fs::read_to_string(directory.join("fonts.alias")) {
                aliases.extend(parse_fonts_alias(&text));
            }
        }
        if let Some(fc) = fontconfig::Fontconfig::new() {
            for (alias, family, pixels, spacing, reported) in FAMILIES {
                let Ok(font) = fc.find(family, None) else { continue };
                entries.push(Entry {
                    alias: (*alias).to_string(),
                    xlfd: xlfd(reported, *pixels, *spacing),
                    path: font.path,
                    index: font.index.unwrap_or(0),
                    pixels: *pixels,
                    spacing: *spacing,
                    family: (*reported).to_string(),
                });
            }
        }
        Catalogue { entries, aliases }
    }

    /// Whether there is anything to serve.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The names matching an X font pattern, capped at `max_names` and reported once each.
    ///
    /// `*` (what `xlsfonts` sends) matches everything; a bare alias (`fixed`) matches through
    /// `fonts.alias`. What comes back is always the **XLFD**, because that is the name libX11's
    /// `XCreateFontSet` re-opens from the `FONT` property we hand it.
    pub fn names(&self, pattern: &str, max_names: usize) -> Vec<String> {
        if max_names == 0 {
            return Vec::new();
        }
        let pattern = pattern.trim();
        let mut out: Vec<String> = Vec::new();
        for entry in &self.entries {
            if !self.entry_matches(pattern, entry) {
                continue;
            }
            // One line per font, however many aliases point at it (what `xlsfonts` shows).
            if out.iter().any(|name| name == &entry.xlfd) {
                continue;
            }
            out.push(entry.xlfd.clone());
            if out.len() >= max_names {
                break;
            }
        }
        out
    }

    /// Every catalogue entry (used by `ListFontsWithInfo`, which reports the same set as
    /// `ListFonts`).
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Whether a pattern names this entry: its XLFD, the file it came from, or an alias that
    /// resolves to it.
    fn entry_matches(&self, pattern: &str, entry: &Entry) -> bool {
        if pattern.is_empty() || matches_pattern(pattern, &entry.xlfd) || matches_pattern(pattern, &entry.alias) {
            return true;
        }
        self.aliases.iter().any(|(name, target)| {
            target == &entry.xlfd && matches_pattern(pattern, name)
        })
    }

    /// Find the entry a name refers to: an exact XLFD or file name, an alias from `fonts.alias`, a
    /// pattern match, or (last) an entry whose alias resolves to the same font.
    pub fn resolve(&self, name: &str) -> Option<&Entry> {
        let name = name.trim();
        if let Some(entry) = self.entries.iter().find(|entry| entry.xlfd == name || entry.alias == name) {
            return Some(entry);
        }
        if let Some((_, target)) = self.aliases.iter().find(|(alias, _)| alias == name) {
            if let Some(entry) = self.entries.iter().find(|entry| &entry.xlfd == target) {
                return Some(entry);
            }
        }
        self.entries
            .iter()
            .find(|entry| self.entry_matches(name, entry))
    }

    /// Open a font by name.
    pub fn open(&self, name: &str) -> std::io::Result<Font> {
        let entry = self.resolve(name).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, format!("no font named {name:?} in the catalogue"))
        })?;
        Font::load(entry)
    }
}

/// A loaded face, its X11 metrics, and the glyphs rasterized so far.
pub struct Font {
    face: freetype::Face,
    /// The XLFD name this font answers to.
    pub name: String,
    /// What the client sees in `OpenFont`/`QueryTextExtents`.
    pub metrics: FontMetrics,
    glyphs: HashMap<u16, Glyph>,
}

/// One rasterized glyph: a monochrome bitmap plus the metrics X positions it with.
#[derive(Clone, Debug)]
pub struct Glyph {
    pub width: u16,
    pub height: u16,
    /// The ink's left edge and top edge, relative to the pen (the top is above the baseline).
    pub left: i16,
    pub top: i16,
    /// How far the pen moves after this glyph.
    pub advance: i16,
    /// One bit per pixel, rows padded to whole bytes, most significant bit first.
    pub rows: Vec<u8>,
}

impl Font {
    fn load(entry: &Entry) -> std::io::Result<Font> {
        let library = freetype::Library::init().map_err(to_io)?;
        let face = library.new_face(&entry.path, entry.index as isize).map_err(to_io)?;
        face.set_pixel_sizes(0, entry.pixels).map_err(to_io)?;
        let metrics = face_metrics(&face, &entry.family, entry.pixels, entry.spacing);
        Ok(Font { face, name: entry.xlfd.clone(), metrics, glyphs: HashMap::new() })
    }

    /// The glyph for a character code, rasterized on first use.
    ///
    /// Monochrome on purpose: `ImageText8` paints a 1-bit mask with the GC's foreground and
    /// background, so a 1-bit bitmap is exactly the form the protocol draws with.
    pub fn glyph(&mut self, ch: u16) -> Option<&Glyph> {
        if !self.glyphs.contains_key(&ch) {
            let glyph = self.rasterize(ch);
            self.glyphs.insert(ch, glyph);
        }
        self.glyphs.get(&ch)
    }

    fn rasterize(&self, ch: u16) -> Glyph {
        let flags = freetype::face::LoadFlag::RENDER | freetype::face::LoadFlag::TARGET_MONO;
        if self.face.load_char(ch as usize, flags).is_err() {
            return Glyph { width: 0, height: 0, left: 0, top: 0, advance: 0, rows: Vec::new() };
        }
        let slot = self.face.glyph();
        let advance = (slot.advance().x >> 6) as i16;
        let bitmap = slot.bitmap();
        let width = bitmap.width().max(0) as u16;
        let height = bitmap.rows().max(0) as u16;
        // Freetype hands back one byte per row-pixel-run with its own pitch; keep the bits and drop
        // the padding, so a glyph is `ceil(width / 8)` bytes per row here.
        let pitch = bitmap.pitch().unsigned_abs() as usize;
        let source = bitmap.buffer();
        let row_bytes = width.div_ceil(8) as usize;
        let mut rows = vec![0u8; row_bytes * usize::from(height)];
        for row in 0..usize::from(height) {
            let start = row * pitch;
            if start + pitch > source.len() {
                break;
            }
            let take = row_bytes.min(pitch);
            rows[row * row_bytes..row * row_bytes + take].copy_from_slice(&source[start..start + take]);
        }
        Glyph {
            width,
            height,
            left: slot.bitmap_left() as i16,
            top: slot.bitmap_top() as i16,
            advance,
            rows,
        }
    }
}

impl std::fmt::Debug for Font {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Font").field("name", &self.name).finish()
    }
}

/// The X11 metrics for a face: per-character boxes plus the font-wide ascent and descent.
fn face_metrics(face: &freetype::Face, family: &str, pixels: u32, spacing: char) -> FontMetrics {
    // The font's box comes from the *face's* metrics (26.6 fixed point), not from `ascender()`:
    // a bitmap strike (every X11 `fonts.dir` font) reports its ascender/descender there, and only a
    // scalable face has the outline-level values. The descent is reported positive, which is what
    // the X11 metrics want; both are rounded to whole pixels.
    let (ascent, descent): (i32, i32) = match face.size_metrics() {
        Some(metrics) => (
            (metrics.ascender as i32 + 32) >> 6,
            ((-(metrics.descender as i32)) + 32) >> 6,
        ),
        None => (
            (i32::from(face.ascender()) + 32) >> 6,
            ((-i32::from(face.descender())) + 32) >> 6,
        ),
    };
    let font_ascent = ascent.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    let font_descent = descent.clamp(0, i32::from(i16::MAX)) as i16;
    // The 8-bit range is what `ImageText8` can address; wider codes still rasterize on demand.
    let mut char_infos = Vec::with_capacity(256);
    let mut max_width = 0u16;
    for code in 0..=255u16 {
        let info = char_info(face, code);
        max_width = max_width.max(info.character_width.unsigned_abs());
        char_infos.push(info);
    }
    let min_bounds = bounds(&char_infos);
    let max_bounds = bounds(&char_infos);
    let properties = vec![
        ("FAMILY_NAME".to_string(), FontPropValue::Str(family.to_string())),
        ("PIXEL_SIZE".to_string(), FontPropValue::Card(pixels)),
        ("POINT_SIZE".to_string(), FontPropValue::Card(pixels * 10)),
        ("RESOLUTION_X".to_string(), FontPropValue::Card(75)),
        ("RESOLUTION_Y".to_string(), FontPropValue::Card(75)),
        ("SPACING".to_string(), FontPropValue::Card(u32::from(spacing == 'c'))),
        ("CHARSET_REGISTRY".to_string(), FontPropValue::Str("iso10646".to_string())),
        ("CHARSET_ENCODING".to_string(), FontPropValue::Str("1".to_string())),
    ];
    FontMetrics {
        min_bounds,
        max_bounds,
        min_char_or_byte2: 0,
        max_char_or_byte2: 255,
        default_char: u16::from(b'?'),
        draw_direction: 0, // FontLeftToRight
        min_byte1: 0,
        max_byte1: 0,
        all_chars_exist: true,
        font_ascent,
        font_descent,
        properties: Vec::new(),
        named_properties: properties,
        char_infos,
    }
}

/// One character's X11 box, from the face's own glyph metrics.
fn char_info(face: &freetype::Face, code: u16) -> CharInfo {
    let flags = freetype::face::LoadFlag::RENDER | freetype::face::LoadFlag::TARGET_MONO;
    if face.load_char(code as usize, flags).is_err() {
        return CharInfo::default();
    }
    let slot = face.glyph();
    let bitmap = slot.bitmap();
    let left = slot.bitmap_left() as i16;
    let width = bitmap.width() as i16;
    let top = slot.bitmap_top() as i16;
    let height = bitmap.rows() as i16;
    CharInfo {
        left_side_bearing: left,
        // X measures the right bearing from the origin to the ink's right edge.
        right_side_bearing: left + width,
        character_width: (slot.advance().x >> 6) as i16,
        ascent: top,
        descent: height - top,
        attributes: 0,
    }
}

/// The smallest box that contains every glyph (X's `min_bounds`), and the largest (`max_bounds`).
fn bounds(infos: &[CharInfo]) -> CharInfo {
    let mut out = CharInfo::default();
    let mut seen = false;
    for info in infos {
        if info.character_width == 0 && info.ascent == 0 && info.descent == 0 {
            continue;
        }
        if !seen {
            out = info.clone();
            seen = true;
            continue;
        }
        out.left_side_bearing = out.left_side_bearing.min(info.left_side_bearing);
        out.right_side_bearing = out.right_side_bearing.min(info.right_side_bearing);
        out.character_width = out.character_width.min(info.character_width);
        out.ascent = out.ascent.min(info.ascent);
        out.descent = out.descent.min(info.descent);
    }
    out
}

/// `fonts.dir`: the first line is a count, then one `file XLFD` per font.
///
/// Most entries are full XLFDs, but not all: the cursor font is listed as
/// `cursor.pcf.gz cursor`, and that bare word is exactly the name a client opens it by, so it is
/// kept as the font's name rather than filtered out.
fn parse_fonts_dir(text: &str) -> Vec<(String, String)> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let file = fields.next()?;
            let xlfd = fields.next()?;
            Some((file.to_string(), xlfd.to_string()))
        })
        .collect()
}

/// `fonts.alias`: `name XLFD` per line, `!` starts a comment, and the target may be another alias.
fn parse_fonts_alias(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('!'))
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let name = fields.next()?;
            let target = fields.next()?;
            Some((name.to_string(), target.to_string()))
        })
        .collect()
}

/// The file name without its `.pcf.gz` tail: the short name a client may ask for.
fn file_stem(file: &str) -> String {
    file.trim_end_matches(".gz").trim_end_matches(".pcf").to_string()
}

/// What an XLFD says about a font: `(family, pixel size, spacing)`, with the usual fallbacks when a
/// field is empty.
fn xlfd_shape(xlfd: &str) -> (String, u32, char) {
    let fields: Vec<&str> = xlfd.split('-').collect();
    let field = |index: usize| fields.get(index).copied().unwrap_or("");
    let family = if field(2).is_empty() { "fixed".to_string() } else { field(2).to_string() };
    // Fields: 0 empty, 1 foundry, 2 family, 3 weight, 4 slant, 5 setwidth, 6 addstyle, 7 pixels…
    let pixels = field(7).parse().unwrap_or(13);
    let spacing = match field(11).chars().next() {
        Some('p') => 'p',
        _ => 'c',
    };
    (family, pixels, spacing)
}

/// An XLFD for a face we resolved: `-misc-<family>-medium-r-normal--<px>-<pt>-75-75-<spacing>-0-iso10646-1`.
fn xlfd(family: &str, pixels: u32, spacing: char) -> String {
    let points = pixels * 10 * 72 / 75;
    format!("-misc-{family}-medium-r-normal--{pixels}-{points}-75-75-{spacing}-0-iso10646-1")
}

/// X's font pattern match: `*` any run, `?` one character, case-insensitive, no other metacharacters.
fn matches_pattern(pattern: &str, name: &str) -> bool {
    fn matches(pattern: &[u8], name: &[u8]) -> bool {
        match pattern.split_first() {
            None => name.is_empty(),
            Some((b'*', rest)) => (0..=name.len()).any(|skip| matches(rest, &name[skip..])),
            Some((b'?', rest)) => matches(rest, name.get(1..).unwrap_or_default()),
            Some((first, rest)) => match name.split_first() {
                Some((candidate, tail)) if candidate.eq_ignore_ascii_case(first) => matches(rest, tail),
                _ => false,
            },
        }
    }
    matches(pattern.as_bytes(), name.as_bytes())
}

fn to_io(error: freetype::Error) -> std::io::Error {
    std::io::Error::other(format!("freetype: {error:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_the_way_x_font_names_do() {
        assert!(matches_pattern("*", "-misc-fixed-medium-r-normal--13-120-75-75-c-0-iso10646-1"));
        assert!(matches_pattern("fixed", "fixed"));
        assert!(matches_pattern("FIXED", "fixed"), "case-insensitive");
        assert!(matches_pattern("-*-fixed-*", "-misc-fixed-medium-r-normal--13-120-75-75-c-0-iso10646-1"));
        assert!(matches_pattern("*-iso10646-1", "-misc-fixed-medium-r-normal--13-120-75-75-c-0-iso10646-1"));
        assert!(!matches_pattern("fixed", "9x15"));
        assert!(!matches_pattern("6x13", "9x15"));
        assert!(!matches_pattern("*-iso8859-1", "-misc-fixed-*-iso10646-1"));
    }

    #[test]
    fn the_catalogue_offers_names_it_can_open() {
        let catalogue = Catalogue::new();
        if catalogue.is_empty() {
            eprintln!("skipping: this machine has no fonts fontconfig can resolve");
            return;
        }
        // Everything `names` reports must resolve — that is the property `XCreateFontSet` needs.
        let names = catalogue.names("*", 64);
        assert!(!names.is_empty());
        for name in &names {
            let font = catalogue.open(name).unwrap_or_else(|err| panic!("cannot open {name}: {err}"));
            assert_eq!(&font.name, name);
            assert!(font.metrics.font_ascent > 0, "{name} has an ascent");
        }
        // The aliases a client actually asks for resolve too.
        for alias in ["fixed", "6x13", "9x15", "10x20"] {
            assert!(catalogue.resolve(alias).is_some(), "{alias} resolves");
        }
    }

    #[test]
    fn a_glyph_has_ink_and_the_metrics_to_place_it() {
        let catalogue = Catalogue::new();
        if catalogue.is_empty() {
            eprintln!("skipping: this machine has no fonts fontconfig can resolve");
            return;
        }
        let mut font = catalogue.open("fixed").expect("the fixed alias resolves");
        let glyph = font.glyph(u16::from(b'M')).expect("a glyph").clone();
        assert!(glyph.height > 0 && glyph.width > 0, "M has a bitmap: {glyph:?}");
        assert!(glyph.advance > 0, "and an advance");
        assert_eq!(glyph.rows.len(), usize::from(glyph.height) * usize::from(glyph.width.div_ceil(8)));
        assert!(glyph.rows.iter().any(|byte| *byte != 0), "M is not blank");
        // Space is blank but still advances.
        let space = font.glyph(u16::from(b' ')).expect("a glyph").clone();
        assert!(space.advance > 0, "a space moves the pen");
        assert!(space.rows.iter().all(|byte| *byte == 0), "and has no ink");
    }

    #[test]
    fn the_metrics_describe_the_characters_a_client_will_draw() {
        let catalogue = Catalogue::new();
        if catalogue.is_empty() {
            return;
        }
        let font = catalogue.open("9x15").expect("the 9x15 alias resolves");
        let metrics = &font.metrics;
        assert_eq!(metrics.char_infos.len(), 256);
        let m = &metrics.char_infos[usize::from(b'M')];
        assert!(m.character_width > 0 && m.ascent > 0);
        assert!(m.descent >= 0, "the ink below the baseline is not negative");
        assert!(m.ascent > 0, "and the ink above it is real");
        // A monospace font has one advance for every printable character.
        let widths: std::collections::HashSet<i16> =
            (33..=126).map(|code| metrics.char_infos[code].character_width).collect();
        assert_eq!(widths.len(), 1, "9x15 is a character cell: {widths:?}");
        // The font-wide box is a real baseline: some ink above it, and a descent that is not
        // negative. (A bitmap font's tallest *character* may sit above the face's ascent — X fonts
        // do that for accented glyphs — so this is not an inequality between the two.)
        assert!(metrics.font_ascent > 0, "the font has an ascent: {}", metrics.font_ascent);
        assert!(metrics.font_descent >= 0, "and a non-negative descent");
    }
}
