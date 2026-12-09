# Fixing the flickering regions: clips, and children in the compositor

This is a guide for the two defects that make small regions of a
`harness-display` desktop flicker — alternating between the current picture and an
older one, a video that looks like it is playing a previous frame in one patch of
the screen, an element that seems to change size or colour in a small area — and
for the shared-memory hole in the vendored X core that goes with the first of them.

**The fix is applied in this checkout**, in two commits:

| Commit | What it fixes |
|---|---|
| `363431f` *Compose a child inside its parent, and only from the top* | compositor rules for child windows |
| `af85e2e` *Apply the clip the client asked for* | GC clips, in the backend and in the SHM path |

`cargo test -p harness-display --lib` passes (64 tests, including the four new ones).
The same changes were made first in a sibling project
(`~/projects/private-screen`, `my-private-window`) that was ported from this one and
had all three defects; that is where they were diagnosed and where the reasoning below
comes from.

The rest of this document is the explanation, file by file — the diagnosis is the
valuable part, the diff is just the conclusion. It is also the reference for anyone
meeting the same symptom in another X server, which is why it is written as a guide
rather than as a changelog.

---

## The symptom, and why it looks like a cache

A small region alternates between two pictures at speed. It is not a cache: it is
two programs taking turns drawing the same pixels.

A client draws a frame, then the compositor draws something the client believes is
hidden or outside the area it asked to change, then the client's next frame paints
over it, and so on. Anything that makes the compositor draw pixels the client did
not ask for shows up exactly like this, and it shows up *worst in a video*, because
a video is a client redrawing a small rectangle thirty times a second and
correcting it immediately.

## Cause 1: a GC's clip is dropped (the big one)

X lets a client confine a drawing request to a set of rectangles — a *clip*. It is
used constantly: a video player clips a frame update to the rectangle that changed,
a toolkit clips a widget to its own edges or a scroll to the viewport. Drawing
outside the clip is drawing the client did not ask for.

The core resolves the clip of every drawing request into `DrawState.clip`
(`third_party/yserver/crates/yserver-core/src/backend/params.rs`, the `ClipState`
type: `None`, `Rectangles { origin, rects }`, or `Pixmap { … }`) and pushes it to
the backend before the op — `apply_clip_state(origin, &st.clip)` and
`apply_draw_state(origin, &st)`, which every drawing handler calls
(`handle_put_image`, `handle_image_text8/16`, `handle_poly_*`, `handle_copy_area`,
`handle_copy_plane`, …).

In `internal_libs/harness-display/src/xserver/backend.rs` all of that is thrown
away:

* `apply_clip_state` (≈ line 597) — `Ok(())`
* `apply_draw_state` (≈ line 602) — reads the font, line width, fill rule and arc
  mode, and ignores `state.clip`
* `clear_clip_rectangles` (≈ line 657) — `Ok(())`
* `set_clip_rectangles` (≈ line 1532) and `set_clip_pixmap` (≈ line 1527) — `Ok(())`

(Only `apply_clip_state`/`apply_draw_state` matter in practice: the core never calls
`backend.set_clip_rectangles`. Implementing the others is harmless completeness.)

### The fix

**1. Teach `Canvas` about the clip** (`internal_libs/harness-display/src/xserver/canvas.rs`).

Every write already funnels through `Canvas`, so this is the one place that has to
know. Add a field and two helpers:

```rust
pub struct Canvas {
    pub width: u16,
    pub height: u16,
    pub depth: u8,
    pixels: Vec<u8>,
    /// Where the clip of the GC in force allows drawing, or `None` for the whole drawable.
    clip: Option<Vec<Rect>>,
}

impl Canvas {
    /// Confine drawing to these rectangles, or to the whole drawable with `None`.
    pub fn set_clip(&mut self, clip: Option<Vec<Rect>>) { self.clip = clip; }

    /// Whether a point is inside the clip.
    fn allowed(&self, x: u16, y: u16) -> bool { /* any rect contains it; true when None */ }

    /// The parts of a requested rectangle that drawing may touch.
    fn parts(&self, x: i16, y: i16, width: u16, height: u16) -> Vec<Rect> {
        let Some(rect) = self.clip(x, y, width, height) else { return Vec::new() };
        match &self.clip {
            None => vec![rect],
            Some(clip) => clip.iter().filter_map(|allowed| rect.intersect(allowed)).collect(),
        }
    }
}
```

Then make `fill`, `copy`, `copy_self` and `put_image_within` loop over
`self.parts(...)` instead of over the single `self.clip(...)` rectangle (each part is
the existing body, and the return value is the union of what landed), and make `set`
return early when `!self.allowed(x, y)`.

Two details that matter:

* **Reads stay unclipped.** `GetImage`, `read_region`, and — crucially — the
  *source* of a copy (`take_region`) must not see the clip. An X clip belongs to the
  request, not to the drawable. This is why the clip is separate from the drawable's
  own bounds clipping.
* **An empty clip allows nothing**, it does not mean "no clip": `Some(Vec::new())`
  must not fall into the `None` branch.

**2. Apply it in the backend** (`backend.rs`).

```rust
/// The clip of the GC in force, in the target drawable's own coordinates.
current_clip: Option<Vec<crate::frame::Rect>>,   // None in `new()`
```

Parse the state (rectangles are 8 wire bytes each: x i16, y i16, w u16, h u16, moved
by the GC's clip origin), and turn a rectangle list that is entirely off-screen or
empty into `Some(vec![])` rather than `None`:

```rust
fn clip_from_state(state: &yserver_core::backend::ClipState) -> Option<Vec<crate::frame::Rect>> {
    let ClipState::Rectangles { origin, rects } = state else { return None };
    // … offset each rectangle by `origin`, drop empty ones, `Some(out)`
}
```

Set it in both hooks and clear it in the third:

```rust
fn apply_clip_state(&mut self, …, clip: &ClipState) { self.current_clip = clip_from_state(clip); Ok(()) }
fn apply_draw_state(&mut self, …, state: &DrawState) { …; self.current_clip = clip_from_state(&state.clip); Ok(()) }
fn clear_clip_rectangles(&mut self, …) { self.current_clip = None; Ok(()) }
```

Install it wherever drawing happens — the point is that the clip belongs to the
*request*, so it is set on the target canvas per op:

```rust
/// The drawable's canvas with the GC's clip in force: what every drawing op uses.
fn canvas_for_drawing(&mut self, host_xid: u32) -> Option<&mut Canvas> {
    let clip = self.current_clip.clone();
    let canvas = self.canvas_of_mut(host_xid)?;
    canvas.set_clip(clip);
    Some(canvas)
}
```

and use `canvas_for_drawing` instead of `canvas_of_mut` in exactly the drawing paths:
`fill_at`, `blit_canvas`, `draw_on`, `put_image`, and both branches of `copy_area`
(the same-drawable `copy_self` and the cross-drawable `copy`). Everything else that
writes — text (it blits a glyph box through `blit_canvas`), lines, arcs, polygons —
already goes through `draw_on` or `blit_canvas`, so it comes along for free.

Compositing is *not* clipped by this: the screen's own canvas is never given a clip,
and `Screen::blit_from` reads the window canvases as sources.

**3. What is still not covered.** A clip by pixmap mask (`ChangeGC` with
`clip_mask`) is not expressible in these canvases and is still treated as no clip;
the patch leaves it that way rather than half-doing it. XRender's picture clips are
moot in this backend, which implements no XRender drawing.

## Cause 2: child windows in the compositor

Two rules of X, missing from `paint_tree` (≈ line 381):

* an unmapped window is not on the screen, **and neither is anything inside it** — a
  client hides a toolbar by unmapping it and leaves its children mapped, and painting
  them anyway keeps an interface on the screen the program believes it has hidden;
* a child is **clipped to its parent** — a window cannot draw outside the window it
  is inside. A compositor that lets it shows a rectangle the client never asked for,
  and the client's next frame paints over it again: the same two-pictures-in-turn
  flicker, from a different cause.

And one rule missing from `composite` (≈ line 359): it starts a paint from *every*
mapped window (`let tops: Vec<u32> = self.mapped_order.clone();`), so a child is
painted again after whatever is stacked above its parent — the inside of a window
drawn on top of the window that covers it.

```rust
fn composite(&mut self, clip: Option<crate::frame::Rect>) {
    …
    for top in self.tops() {                     // top-level windows only
        self.paint_tree(&mut screen, top, clip);
    }
}

/// The top-level windows, in mapping order: the last one mapped is the one on top.
fn tops(&self) -> Vec<u32> {
    self.mapped_order.iter().copied()
        .filter(|xid| *xid != ROOT_HOST_XID
            && self.windows.get(xid).is_some_and(|window| window.parent == ROOT_HOST_XID))
        .collect()
}

fn paint_tree(&self, screen: &mut Screen, host_xid: u32, clip: crate::frame::Rect) {
    let Some(window) = self.windows.get(&host_xid) else { return };
    if !window.mapped { return; }                 // an unmapped window hides its children
    … place the window, intersect with `clip` …
    let Some(visible) = placed.intersect(&clip) else { return };
    screen.blit_from(&window.canvas, source_x, source_y, visible.x as i16, visible.y as i16, …);
    // The children get the parent's *visible* rectangle as their clip.
    for child in self.children_of(host_xid) { self.paint_tree(screen, child, visible); }
}
```

## Cause 3: `ShmPutImage` clears the clip (vendored core)

`third_party/yserver/crates/yserver-core/src/core_loop/process_request.rs`,
`handle_mit_shm_put_image` (≈ line 7905) does:

```rust
backend.clear_clip_rectangles(origin)?;
backend.put_image(origin, target.host_xid(), …)?;
```

so anything a client puts through shared memory — which is how a video frame usually
gets to the screen — is drawn unclipped whatever its GC says. This file is
byte-identical between the two projects, so the patch applies verbatim. The fix
resolves the request's own GC (`req.gc`) and applies it like every other op:

```rust
let draw_state = state.resources
    .resolve_draw_state(ResourceId(req.gc))
    .unwrap_or_default();          // a GC the client has freed is no clip, as elsewhere
backend.apply_clip_state(origin, &draw_state.clip)?;
backend.apply_draw_state(origin, &draw_state)?;
```

Note that this is vendored third-party code. If you would rather not patch it, the
two `harness-display` changes above are still worth having — but expect a video to
keep flickering, because the SHM path is the one it uses.

## The tests the patches add

In `canvas.rs`:

* `a_clip_confines_writing_but_not_reading` — a fill and a copy are confined; a read
  is not, and a copy's source is read whole;
* `several_clip_rectangles_are_all_drawn` — every rectangle of the clip is drawn, and
  the gaps between them are not;
* `an_empty_clip_allows_nothing` — `Some(vec![])` permits no pixels at all.

In `backend.rs`:

* `a_gc_clip_confines_a_fill_to_its_rectangle` — the clip is honoured through
  `apply_draw_state`, including its origin, and `clear_clip_rectangles` restores
  ordinary drawing;
* `a_child_of_an_unmapped_window_is_not_on_the_screen` — the child goes when its
  parent is unmapped, and comes back with it;
* `a_child_drawing_outside_its_parent_is_clipped_to_it` — clipped at the parent's
  edge, no further, and compositing twice draws the same picture (that one uses
  `Screen::canvas_signature`, added by the first patch: a cheap hash of the whole
  picture, so a test can say "the same picture" without comparing pixels by hand);
* `a_child_is_not_painted_over_the_window_above_its_parent` — stacking counts for
  children too.

## Checking it on a live desktop

The artifact is far too fast to photograph, so check it by eye, in this order:

1. **A video**, on a page that plays one (X, Reddit, YouTube): watch one spot rather
   than the whole frame. A patch that shows a slightly older frame — or shimmers —
   while the rest is current is the clip bug. Before the fix it is obvious within a
   few seconds of playback.
2. **Scrolling a long page** quickly, and opening and closing menus and popups: the
   child-window rules show up here (a hidden toolbar or an `override-redirect` popup
   leaving something behind).
3. **Ordinary windows** (a file manager, a terminal): if those flicker too, the cause
   is general and not media-specific, which points at the clip.

Press the reveal key and let the window be hidden for a few seconds between checks:
a hidden desktop consumes no frames, and the first revealed frame is a full one, which
is a useful way to tell "still stale" from "flickering".

## If it still flickers

The remaining suspect is the *timing* of the shared-memory path rather than its
clipping: a client reusing its SHM buffer while the server reads it. That is a
different bug with a different fix (the completion handshake, not the compositor),
and it is easy to tell apart from this one:

> stop advertising the MIT-SHM extension for a run, so clients fall back to ordinary
> `PutImage`. If the flicker goes with it, it is buffer reuse and not clipping.

Also worth ruling out, because it looks identical and is not this: a pointer that
jitters between two positions damages the cursor's old and new rectangles thirty
times a second, which is a small region alternating between two pictures. Move the
mouse to a corner and see whether the flicker follows it.
