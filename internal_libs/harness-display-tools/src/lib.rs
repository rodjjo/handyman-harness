//! The agent's screen tools (`specs/harness-display.md` §15).
//!
//! The first of them is `screen_capture`, and it is the one the spec's S1 exit criteria name: the
//! agent asks for a picture of the session's screen and gets an image attachment back. It reads the
//! **session's own framebuffer** — the pixels the harness already owns (§7.7) — so there is no
//! client process, no `import`, no `xwd`, no `scrot`, and nothing to install. That is the whole
//! point of building the server in-process, and it is what makes this tool cheap enough to call in a
//! loop.
//!
//! What the caller gets is the same structured attachment block `read_image` returns (the front end
//! renders it as a picture, and a vision route inlines it), plus the numbers a caller wants to act
//! on: the size, the frame's sequence, and where the file was written.

pub mod input;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use harness_display::Frame;
use harness_tools::{Tool, ToolError};

pub use input::{
    keyboard_tool, mouse_tool, pointer_tool, SessionInput, SessionInputResolver, KEYBOARD_TOOL_NAME,
    MOUSE_TOOL_NAME, POINTER_TOOL_NAME,
};

/// Every tool that only makes sense when the session has a screen.
///
/// A workspace can turn its desktop off, and these are what that switch governs: the harness does not
/// offer them to a session whose workspace has none, because they could only fail — and a tool that
/// exists only to fail is worse than a tool that is not there.
pub const SCREEN_TOOL_NAMES: &[&str] =
    &[SCREEN_CAPTURE_TOOL_NAME, POINTER_TOOL_NAME, MOUSE_TOOL_NAME, KEYBOARD_TOOL_NAME];

/// The registered name of the capture tool.
pub const SCREEN_CAPTURE_TOOL_NAME: &str = "screen_capture";

/// One session's screen, as the capture tool sees it.
pub struct Screen {
    /// The frame to capture.
    pub frame: Frame,
    /// Whether the screen had to be **started for this call**. The tools start a session's screen
    /// rather than answering "no screen" (spec §15.4), and a screen that was just started is blank:
    /// saying so is what tells the agent that the empty picture is its own doing and not a failed
    /// application.
    pub just_started: bool,
}

/// Where a session's screen is: the harness hands this in (it owns the framebuffers), and the tool
/// never knows about the display backend itself.
///
/// `None` means *this session has no screen right now* — its workspace may have the desktop
/// switched off — and the tool says so instead of guessing.
pub type ScreenResolver = Arc<dyn Fn(&str) -> Option<Screen> + Send + Sync>;

/// The `screen_capture` tool.
pub fn screen_capture_tool(resolve: ScreenResolver) -> Tool {
    let parameters = serde_json::json!({
        "type": "object",
        "required": ["file_path"],
        "properties": {
            "file_path": {
                "type": "string",
                "description": "Where to write the PNG, relative to the workspace. Required: a capture \
                                writes a file into the workspace, so the caller names the place."
            },
            "region": {
                "type": "object",
                "description": "Capture only this rectangle of the screen (default: all of it).",
                "properties": {
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" }
                },
                "required": ["x", "y", "width", "height"]
            },
            "scale": {
                "type": "number",
                "description": "Scale the capture (0 < scale <= 1). 1 is full size, 0.5 is half."
            }
        }
    });
    Tool::builder(
        SCREEN_CAPTURE_TOOL_NAME,
        Some("Capture the session's screen as an image and return it as an attachment.".to_string()),
        parameters,
    )
    .short_system_prompt(
        "see the session's screen with `screen_capture` — it reads the harness's own framebuffer, so it needs no \
         screenshot tool installed and returns a picture of the screen the operator is watching. It writes the \
         PNG where you say (`file_path`, required, inside the workspace) and never anywhere else.",
    )
    .handler(Arc::new(move |context, arguments| {
        let resolve = Arc::clone(&resolve);
        Box::pin(async move { capture(&context, &arguments, &*resolve) })
    }))
}

/// Do the capture: framebuffer → PNG in the workspace → attachment block.
fn capture(
    context: &harness_tools::ToolContext,
    arguments: &serde_json::Value,
    resolve: &dyn Fn(&str) -> Option<Screen>,
) -> Result<String, ToolError> {
    let session = context
        .caller
        .session_id
        .clone()
        .ok_or_else(|| ToolError::new(SCREEN_CAPTURE_TOOL_NAME, "this call is not scoped to a session"))?;
    let Some(screen) = resolve(&session) else {
        return Err(ToolError::new(
            SCREEN_CAPTURE_TOOL_NAME,
            "this session has no screen: its workspace may have the desktop switched off",
        ));
    };
    let Screen { frame, just_started } = screen;
    let frame = clip(
        &frame,
        arguments.get("region").filter(|region| !region.is_null()),
    )?;
    let scale = arguments.get("scale").and_then(serde_json::Value::as_f64).unwrap_or(1.0);
    if !(scale > 0.0 && scale <= 1.0) {
        return Err(ToolError::new(SCREEN_CAPTURE_TOOL_NAME, "scale must be greater than 0 and at most 1"));
    }
    let frame = resample(&frame, scale)?;

    let root = context
        .caller
        .workspace_root
        .clone()
        .ok_or_else(|| ToolError::new(SCREEN_CAPTURE_TOOL_NAME, "this session has no workspace to write the capture into"))?;
    // **The caller names the place.** A capture is a write into the agent's workspace, and no tool
    // call gets to choose a writing place for itself: the path is required, so a picture can only
    // land where the agent said it would (and the front end and the transcript can point at it).
    let requested = arguments
        .get("file_path")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            ToolError::new(
                SCREEN_CAPTURE_TOOL_NAME,
                "file_path is required: name where in the workspace the picture goes, e.g. \
                 \"shots/after-login.png\" (relative to the workspace). Captures are not written anywhere \
                 the caller did not ask for.",
            )
        })?;
    let relative = workspace_relative(requested)?;
    let path = root.join(&relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            ToolError::new(SCREEN_CAPTURE_TOOL_NAME, format!("cannot create {}: {error}", parent.display()))
        })?;
    }
    write_png(&path, &frame)?;
    let bytes = std::fs::metadata(&path).map(|data| data.len()).unwrap_or(0);
    harness_log::info(
        "harness-display-tools",
        format!(
            "screen_capture: session {session}: {}x{} frame {} (scale {scale}){started} → {} ({bytes} bytes)",
            frame.width,
            frame.height,
            frame.seq,
            relative.display(),
            started = if just_started { " — the screen had just been started, so it is blank" } else { "" },
        ),
    );

    // The attachment block the front end renders and a vision route inlines, plus what the caller
    // needs to reason about the picture without decoding it.
    Ok(serde_json::json!({
        "type": "image",
        "source": { "type": "file_path", "file_path": path.to_string_lossy() },
        "format": "png",
        "width": frame.width,
        "height": frame.height,
        "scale": scale,
        "frame_seq": frame.seq,
        "source_kind": "screen",
        // True when this call is what brought the screen up: the frame is that blank screen, and an
        // agent comparing it with a later one should not read the emptiness as a failed program.
        "screen_started": just_started,
        // The pointer **is** in this picture: the screen composites the arrow into every frame it
        // publishes (§15.1), so the operator and the agent see the same pointer. The `cursor:false`
        // variant the spec names — the raw frame a differential test compares — is not implemented
        // yet; the frame is the one with the pointer.
        "cursor": true,
        "bytes": bytes,
    })
    .to_string())
}

/// Clip a frame to an optional `{x, y, width, height}` region.
fn clip(frame: &Frame, region: Option<&serde_json::Value>) -> Result<Frame, ToolError> {
    let Some(region) = region else { return Ok(frame.clone()) };
    let field = |name: &str| region.get(name).and_then(serde_json::Value::as_i64);
    let (Some(x), Some(y), Some(width), Some(height)) = (field("x"), field("y"), field("width"), field("height"))
    else {
        return Err(ToolError::new(
            SCREEN_CAPTURE_TOOL_NAME,
            "region needs x, y, width and height",
        ));
    };
    let (x, y) = (x.max(0) as u16, y.max(0) as u16);
    let width = width.clamp(1, u16::MAX as i64) as u16;
    let height = height.clamp(1, u16::MAX as i64) as u16;
    let Some(rect) = harness_display::Rect::new(x, y, width, height).intersect(&frame.bounds()) else {
        return Err(ToolError::new(
            SCREEN_CAPTURE_TOOL_NAME,
            "the region is outside the screen",
        ));
    };
    let mut pixels = Vec::with_capacity(usize::from(rect.width) * usize::from(rect.height) * 4);
    for row in 0..rect.height {
        let start = usize::from(rect.y + row) * frame.stride + usize::from(rect.x) * 4;
        pixels.extend_from_slice(&frame.pixels[start..start + usize::from(rect.width) * 4]);
    }
    Ok(Frame::new(rect.width, rect.height, frame.seq, pixels, Vec::new()))
}

/// Scale a frame by nearest neighbour (`scale` of 1 is a no-op).
fn resample(frame: &Frame, scale: f64) -> Result<Frame, ToolError> {
    if (scale - 1.0).abs() < f64::EPSILON {
        return Ok(frame.clone());
    }
    let width = ((f64::from(frame.width) * scale).round() as i64).clamp(1, i64::from(u16::MAX)) as u16;
    let height = ((f64::from(frame.height) * scale).round() as i64).clamp(1, i64::from(u16::MAX)) as u16;
    let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
    for row in 0..height {
        let source_row = (u32::from(row) * u32::from(frame.height) / u32::from(height)) as u16;
        for column in 0..width {
            let source_column = (u32::from(column) * u32::from(frame.width) / u32::from(width)) as u16;
            let at = usize::from(source_row) * frame.stride + usize::from(source_column) * 4;
            pixels.extend_from_slice(&frame.pixels[at..at + 4]);
        }
    }
    Ok(Frame::new(width, height, frame.seq, pixels, Vec::new()))
}

/// A caller-supplied path, kept inside the workspace.
fn workspace_relative(path: &str) -> Result<PathBuf, ToolError> {
    let candidate = Path::new(path.trim());
    if candidate.is_absolute() || candidate.components().any(|part| matches!(part, std::path::Component::ParentDir)) {
        return Err(ToolError::new(
            SCREEN_CAPTURE_TOOL_NAME,
            format!("{path:?} must be a path inside the workspace"),
        ));
    }
    Ok(candidate.to_path_buf())
}

/// Write a canonical BGRA frame as a PNG.
fn write_png(path: &Path, frame: &Frame) -> Result<(), ToolError> {
    let mut rgba = Vec::with_capacity(frame.pixels.len());
    for pixel in frame.pixels.chunks_exact(4) {
        // Canonical is B, G, R, X: the fourth byte is padding and PNG wants R, G, B, A.
        rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 0xff]);
    }
    let image = image::RgbaImage::from_raw(u32::from(frame.width), u32::from(frame.height), rgba)
        .ok_or_else(|| ToolError::new(SCREEN_CAPTURE_TOOL_NAME, "the frame is not a whole image"))?;
    image.save_with_format(path, image::ImageFormat::Png).map_err(|error| {
        ToolError::new(SCREEN_CAPTURE_TOOL_NAME, format!("cannot write {}: {error}", path.display()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_tools::CallerContext;

    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../temp/harness-display-tools")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    fn frame(width: u16, height: u16, colour: u32) -> Frame {
        Frame::solid(width, height, 7, colour)
    }

    async fn call(dir: &Path, arguments: serde_json::Value) -> Result<String, ToolError> {
        call_with(
            Arc::new(|_session: &str| Some(Screen { frame: frame(8, 4, 0x0021_87ff), just_started: false })),
            dir,
            arguments,
        )
        .await
    }

    async fn call_with(
        resolve: ScreenResolver,
        dir: &Path,
        arguments: serde_json::Value,
    ) -> Result<String, ToolError> {
        screen_capture_tool(resolve)
            .spawn(
                "call_capture".to_string(),
                arguments,
                CallerContext::human_session("session-1").with_workspace_root(Some(dir.to_path_buf())),
            )
            .await
    }

    #[tokio::test]
    async fn a_capture_writes_a_png_and_returns_the_attachment_block() {
        let dir = scratch("capture");
        let out = call(&dir, serde_json::json!({ "file_path": "shots/screen.png" }))
            .await
            .expect("the capture succeeds");
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("the block is json");
        assert_eq!(parsed["type"], serde_json::json!("image"));
        assert_eq!(parsed["format"], serde_json::json!("png"));
        assert_eq!(parsed["width"], serde_json::json!(8));
        assert_eq!(parsed["height"], serde_json::json!(4));
        assert_eq!(parsed["frame_seq"], serde_json::json!(7));
        assert_eq!(parsed["cursor"], serde_json::json!(true), "the frame carries the pointer");
        assert_eq!(
            parsed["screen_started"],
            serde_json::json!(false),
            "the screen was already up, so the capture is not its first blank frame"
        );
        let path = parsed["source"]["file_path"].as_str().expect("a file path");
        assert!(path.ends_with("shots/screen.png"), "the caller's own name: {path}");
        let bytes = std::fs::read(path).expect("the image is on disk");
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "and it is a PNG");
        assert!(bytes.len() > 50, "with content: {} bytes", bytes.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_capture_that_started_the_screen_says_so() {
        // The tools start a session's screen rather than answering "no screen" (§15.4). A screen that
        // was just started is blank, so the result has to say that the emptiness is the harness's
        // doing — otherwise an agent reads its own fresh screen as a failed application.
        let dir = scratch("just-started");
        let out = call_with(
            Arc::new(|_session: &str| Some(Screen { frame: frame(8, 4, 0), just_started: true })),
            &dir,
            serde_json::json!({ "file_path": "shots/blank.png" }),
        )
        .await
        .expect("the capture succeeds");
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("the block is json");
        assert_eq!(parsed["screen_started"], serde_json::json!(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_region_and_a_scale_produce_the_size_that_was_asked_for() {
        let dir = scratch("region");
        let out = call(
            &dir,
            serde_json::json!({
                "region": { "x": 1, "y": 1, "width": 4, "height": 2 },
                "scale": 0.5,
                "file_path": "shots/half.png"
            }),
        )
        .await
        .expect("the capture succeeds");
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("the block is json");
        assert_eq!(parsed["width"], serde_json::json!(2), "4 wide at half scale");
        assert_eq!(parsed["height"], serde_json::json!(1), "2 tall at half scale");
        assert_eq!(parsed["scale"], serde_json::json!(0.5));
        let path = parsed["source"]["file_path"].as_str().expect("a file path");
        assert!(path.ends_with("shots/half.png"), "the caller's name: {path}");
        // The picture is the colour of the screen it came from, not a blank buffer.
        let png = image::open(path).expect("the PNG reads back").to_rgba8();
        assert_eq!(png.get_pixel(0, 0).0, [0x21, 0x87, 0xff, 0xff], "blue, as the frame was");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_capture_without_a_file_path_is_refused_and_writes_nothing() {
        // A capture is a write into the agent's workspace. No tool call may pick a writing place for
        // itself — not even a "sensible" default under `.harness/` — so the path is required: the
        // agent says where the picture goes, or there is no picture.
        let dir = scratch("no-path");
        for arguments in [serde_json::json!({}), serde_json::json!({ "file_path": "   " }), serde_json::json!({ "file_path": null })] {
            let refused = call(&dir, arguments.clone()).await.expect_err("refused: {arguments}");
            let message = refused.as_content();
            assert!(message.contains("file_path is required"), "{arguments}: {message}");
            assert!(message.contains("workspace"), "the sentence says where it may go: {message}");
        }
        assert_eq!(
            std::fs::read_dir(&dir).expect("the workspace reads").count(),
            0,
            "nothing was written",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_path_outside_the_workspace_is_refused() {
        let dir = scratch("escape");
        let refused = call(&dir, serde_json::json!({ "file_path": "../../escape.png" }))
            .await
            .expect_err("refused");
        assert!(refused.as_content().contains("inside the workspace"), "{}", refused.as_content());
        let absolute = call(&dir, serde_json::json!({ "file_path": "/tmp/escape.png" }))
            .await
            .expect_err("refused");
        assert!(absolute.as_content().contains("inside the workspace"), "{}", absolute.as_content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_session_without_an_in_process_screen_says_so() {
        let dir = scratch("no-screen");
        let error = call_with(
            Arc::new(|_session: &str| None),
            &dir,
            serde_json::json!({ "file_path": "shots/none.png" }),
        )
        .await
        .expect_err("no screen, no capture");
        let message = error.as_content();
        assert!(message.contains("this session has no screen"), "{message}");
        assert!(message.contains("desktop switched off"), "the workspace switch is named as a cause: {message}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
