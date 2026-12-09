//! The core drawing primitives: lines, polygons and the arcs `X11` describes with them.
//!
//! These are the requests a server with no toolkit in front of it still has to answer — `xeyes`
//! draws its eyes with `PolyArc` and `FillPoly`, `xclock` draws its hands with `PolyLine` and its
//! face with `PolyFillArc` — and they are also what a `PolyFillRectangle`-only server cannot fake.
//!
//! Everything here is software rasterization over a [`Canvas`], and everything is *clipped*: each
//! primitive works on the canvas's own rectangle and leaves what falls outside alone. The rules
//! follow the X11 protocol's:
//!
//! * points are `(x, y)` pairs, and **coordinate mode** decides whether they are absolute
//!   (`Origin`) or relative to the previous point (`Previous`, the first point being relative to the
//!   request's origin);
//! * an **arc** is an axis-aligned ellipse: `(x, y, width, height, angle1, angle2)`, angles in
//!   1/64th of a degree, positive angles counter-clockwise *on the screen* — which, with y growing
//!   downwards, means the point at angle `a` is `(cx + rx·cos a, cy − ry·sin a)`;
//! * `PolyFillArc` closes each arc either with the chord between its endpoints or as a pie slice,
//!   which is the GC's `arc-mode`;
//! * `FillPoly` fills by the even-odd rule or by winding, which is the GC's `fill-rule`.

use crate::frame::Rect;
use crate::xserver::canvas::Canvas;

/// How the points of a request are interpreted (X11's `coord_mode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coordinates {
    /// Absolute coordinates.
    Origin,
    /// Each point is relative to the previous one (the first to the request's origin).
    Previous,
}

impl Coordinates {
    pub fn from_protocol(value: u8) -> Coordinates {
        if value == 1 { Coordinates::Previous } else { Coordinates::Origin }
    }
}

/// The rule `FillPoly` fills by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillRule {
    EvenOdd,
    Winding,
}

/// How `PolyFillArc` closes an arc.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArcClosure {
    Chord,
    PieSlice,
}

/// Read a wire list of `(x: i16, y: i16)` points.
pub fn points(bytes: &[u8], mode: Coordinates, origin: (i16, i16)) -> Vec<(i16, i16)> {
    let mut out = Vec::with_capacity(bytes.len() / 4);
    let mut pen = origin;
    for pair in bytes.chunks_exact(4) {
        let x = i16::from_le_bytes([pair[0], pair[1]]);
        let y = i16::from_le_bytes([pair[2], pair[3]]);
        let point = match mode {
            Coordinates::Origin => (x, y),
            Coordinates::Previous => (pen.0.saturating_add(x), pen.1.saturating_add(y)),
        };
        pen = point;
        out.push(point);
    }
    out
}

/// Read a wire list of `(x, y, width, height, angle1, angle2)` arcs.
pub fn arcs(bytes: &[u8]) -> Vec<Arc> {
    bytes
        .chunks_exact(12)
        .map(|arc| Arc {
            x: i16::from_le_bytes([arc[0], arc[1]]),
            y: i16::from_le_bytes([arc[2], arc[3]]),
            width: u16::from_le_bytes([arc[4], arc[5]]),
            height: u16::from_le_bytes([arc[6], arc[7]]),
            angle1: i16::from_le_bytes([arc[8], arc[9]]),
            angle2: i16::from_le_bytes([arc[10], arc[11]]),
        })
        .collect()
}

/// One X11 arc: the ellipse's bounding box plus the sweep, in 1/64ths of a degree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arc {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    pub angle1: i16,
    pub angle2: i16,
}

impl Arc {
    /// The points along the arc, within `steps` of the sweep.
    ///
    /// A full circle is sampled at one point per degree; the count is capped so a huge sweep stays
    /// cheap, which is invisible at the sizes an X client draws.
    pub fn outline(&self, steps: usize) -> Vec<(i16, i16)> {
        let center_x = f64::from(self.x) + f64::from(self.width) / 2.0;
        let center_y = f64::from(self.y) + f64::from(self.height) / 2.0;
        let radius_x = f64::from(self.width) / 2.0;
        let radius_y = f64::from(self.height) / 2.0;
        let start = f64::from(self.angle1) / 64.0;
        let sweep = f64::from(self.angle2) / 64.0;
        let count = steps.max(2);
        let mut out = Vec::with_capacity(count + 1);
        for step in 0..=count {
            let angle = (start + sweep * (step as f64) / (count as f64)).to_radians();
            // y is negated because X's y axis points down while the angle is measured upwards.
            let x = center_x + radius_x * angle.cos();
            let y = center_y - radius_y * angle.sin();
            let point = (round_i16(x), round_i16(y));
            // A sweep of zero still draws a single point in X; keep every sample but collapse
            // duplicates so the pen does not move without drawing.
            if out.last() != Some(&point) {
                out.push(point);
            }
        }
        out
    }
}

/// Round to the nearest whole pixel (X11 arcs land on the pixel grid).
fn round_i16(value: f64) -> i16 {
    let rounded = value.round();
    rounded.clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
}

/// Draw a line with a square brush of `width` pixels, sampling enough of it that no pixel is missed.
pub fn line(canvas: &mut Canvas, from: (i16, i16), to: (i16, i16), width: u16, foreground: u32) {
    let brush = i32::from(width.max(1));
    // A square brush centred on the line: X11's default (butt caps, miter joins) is close enough at
    // the widths clients use, and the difference only shows on thick diagonal joins.
    let steps = (i32::from(to.0) - i32::from(from.0)).abs().max((i32::from(to.1) - i32::from(from.1)).abs());
    for step in 0..=steps {
        let (x, y) = if steps == 0 {
            (i32::from(from.0), i32::from(from.1))
        } else {
            (
                i32::from(from.0) + (i32::from(to.0) - i32::from(from.0)) * step / steps,
                i32::from(from.1) + (i32::from(to.1) - i32::from(from.1)) * step / steps,
            )
        };
        let half = brush / 2;
        fill_rect(
            canvas,
            (x - half) as i16,
            (y - half) as i16,
            brush as u16,
            brush as u16,
            foreground,
        );
    }
}

/// Draw a connected run of points as lines.
pub fn polyline(canvas: &mut Canvas, points: &[(i16, i16)], width: u16, foreground: u32) {
    for pair in points.windows(2) {
        line(canvas, pair[0], pair[1], width, foreground);
    }
}

/// A single pixel.
pub fn point(canvas: &mut Canvas, at: (i16, i16), foreground: u32) {
    fill_rect(canvas, at.0, at.1, 1, 1, foreground);
}

/// A rectangle's outline with a `width`-pixel brush.
pub fn rectangle(canvas: &mut Canvas, x: i16, y: i16, width: u16, height: u16, brush: u16, foreground: u32) {
    if width == 0 || height == 0 {
        return;
    }
    let right = x.saturating_add(width as i16 - 1);
    let bottom = y.saturating_add(height as i16 - 1);
    line(canvas, (x, y), (right, y), brush, foreground);
    line(canvas, (x, bottom), (right, bottom), brush, foreground);
    line(canvas, (x, y), (x, bottom), brush, foreground);
    line(canvas, (right, y), (right, bottom), brush, foreground);
}

/// Fill an axis-aligned rectangle (the shared body of the rectangle primitives).
pub fn fill_rect(canvas: &mut Canvas, x: i16, y: i16, width: u16, height: u16, foreground: u32) {
    canvas.fill(x, y, width, height, foreground);
}

/// Draw the outline of an arc.
pub fn arc(canvas: &mut Canvas, arc: &Arc, width: u16, foreground: u32) {
    let outline = arc.outline(sweep_steps(arc));
    if outline.len() == 1 {
        point(canvas, outline[0], foreground);
        return;
    }
    polyline(canvas, &outline, width, foreground);
}

/// Fill an arc, closed as `closure` says.
pub fn fill_arc(canvas: &mut Canvas, arc: &Arc, closure: ArcClosure, foreground: u32) {
    let mut polygon = arc.outline(sweep_steps(arc));
    if polygon.len() < 2 {
        return;
    }
    match closure {
        // A chord: the endpoints are already joined by the polygon's implicit closing edge.
        ArcClosure::Chord => {}
        ArcClosure::PieSlice => {
            let center = (
                arc.x.saturating_add((arc.width / 2) as i16),
                arc.y.saturating_add((arc.height / 2) as i16),
            );
            polygon.push(center);
        }
    }
    fill_polygon(canvas, &polygon, FillRule::EvenOdd, foreground);
}

/// How many samples an arc's sweep needs: one per degree, between 2 and 720.
fn sweep_steps(arc: &Arc) -> usize {
    let sweep = (i32::from(arc.angle2).abs() + 63) / 64;
    (sweep.clamp(2, 720)) as usize
}

/// Fill a polygon by the even-odd or winding rule, scanline by scanline.
///
/// This is the standard scanline fill: for each row, every edge crossing gives a crossing point,
/// the crossings are sorted, and alternate spans (even-odd) or winding-number spans (nonzero) are
/// filled.
pub fn fill_polygon(canvas: &mut Canvas, polygon: &[(i16, i16)], rule: FillRule, foreground: u32) {
    if polygon.len() < 3 {
        // A degenerate polygon still draws its outline in X, as a hairline.
        if polygon.len() == 2 {
            line(canvas, polygon[0], polygon[1], 1, foreground);
        }
        return;
    }
    let top = polygon.iter().map(|point| i32::from(point.1)).min().unwrap_or(0);
    let bottom = polygon.iter().map(|point| i32::from(point.1)).max().unwrap_or(0);
    let (canvas_height, canvas_width) = (i32::from(canvas.height), i32::from(canvas.width));
    let top = top.max(0);
    let bottom = bottom.min(canvas_height - 1);
    if bottom < top {
        return;
    }

    for row in top..=bottom {
        // Sample at the pixel centre, which is what keeps a shape's edges where the client expects.
        let sample_y = row as f64 + 0.5;
        let mut crossings: Vec<(f64, i32)> = Vec::new();
        for index in 0..polygon.len() {
            let (x0, y0) = polygon[index];
            let (x1, y1) = polygon[(index + 1) % polygon.len()];
            let (y0, y1) = (f64::from(y0), f64::from(y1));
            // Half-open rule: a vertex is counted by the edge that starts there, not by both.
            let (low, high) = if y0 < y1 { (y0, y1) } else { (y1, y0) };
            if sample_y < low || sample_y >= high {
                continue;
            }
            let t = (sample_y - y0) / (y1 - y0);
            let x = f64::from(x0) + t * (f64::from(x1) - f64::from(x0));
            let direction = if y1 > y0 { 1 } else { -1 };
            crossings.push((x, direction));
        }
        if crossings.is_empty() {
            continue;
        }
        crossings.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

        let mut spans: Vec<(i32, i32)> = Vec::new();
        match rule {
            FillRule::EvenOdd => {
                let mut index = 0;
                while index + 1 < crossings.len() {
                    // The pixel's centre has to be inside the span, hence the −0.5 offset.
                    let start = (crossings[index].0 - 0.5).ceil() as i32;
                    let end = (crossings[index + 1].0 - 0.5).floor() as i32;
                    if end >= start {
                        spans.push((start, end));
                    }
                    index += 2;
                }
            }
            FillRule::Winding => {
                let mut winding = 0;
                let mut open: Option<f64> = None;
                for (x, direction) in &crossings {
                    if winding == 0 {
                        open = Some(*x);
                    }
                    winding += direction;
                    if winding == 0 {
                        if let Some(start) = open.take() {
                            let start = (start - 0.5).ceil() as i32;
                            let end = (*x - 0.5).floor() as i32;
                            if end >= start {
                                spans.push((start, end));
                            }
                        }
                    }
                }
            }
        }

        for (start, end) in spans {
            let start = start.max(0);
            let end = end.min(canvas_width - 1);
            if end >= start {
                canvas.fill(start as i16, row as i16, (end - start + 1) as u16, 1, foreground);
            }
        }
    }
}

/// The bounding box of a point list, clipped to a canvas.
pub fn bounds(points: &[(i16, i16)]) -> Option<Rect> {
    let left = points.iter().map(|point| i32::from(point.0)).min()?;
    let top = points.iter().map(|point| i32::from(point.1)).min()?;
    let right = points.iter().map(|point| i32::from(point.0)).max()?;
    let bottom = points.iter().map(|point| i32::from(point.1)).max()?;
    Some(Rect::new(
        left.max(0) as u16,
        top.max(0) as u16,
        (right - left).max(0) as u16 + 1,
        (bottom - top).max(0) as u16 + 1,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xserver::frame::SCREEN_DEPTH;

    fn canvas(width: u16, height: u16) -> Canvas {
        Canvas::new(width, height, SCREEN_DEPTH)
    }

    fn lit(canvas: &Canvas) -> usize {
        (0..canvas.height)
            .flat_map(|y| (0..canvas.width).map(move |x| (x, y)))
            .filter(|(x, y)| canvas.pixel(*x, *y) != 0)
            .count()
    }

    #[test]
    fn previous_coordinates_accumulate_from_the_origin() {
        // `(10, 10) (5, 0) (-5, 0)` relative to an origin of (20, 30) is (30, 40), (35, 40), (30, 40).
        let bytes: Vec<u8> = [10i16, 10, 5, 0, -5, 0].iter().flat_map(|value| value.to_le_bytes()).collect();
        let absolute = points(&bytes, Coordinates::Origin, (20, 30));
        assert_eq!(absolute, vec![(10, 10), (5, 0), (-5, 0)]);
        let relative = points(&bytes, Coordinates::Previous, (20, 30));
        assert_eq!(relative, vec![(30, 40), (35, 40), (30, 40)]);
    }

    #[test]
    fn a_line_reaches_both_ends_and_every_row_between() {
        let mut canvas = canvas(20, 20);
        line(&mut canvas, (2, 3), (17, 12), 1, 0x00ff_ffff);
        assert_eq!(canvas.pixel(2, 3), 0x00ff_ffff);
        assert_eq!(canvas.pixel(17, 12), 0x00ff_ffff);
        // Every column between them has ink somewhere (no gaps).
        for x in 2..=17 {
            let column_lit = (0..20).any(|y| canvas.pixel(x, y) != 0);
            assert!(column_lit, "column {x} is empty");
        }
        // And nothing outside the line's box.
        assert_eq!(canvas.pixel(19, 19), 0);
    }

    #[test]
    fn a_filled_polygon_fills_its_interior_and_not_its_outside() {
        let mut canvas = canvas(20, 20);
        let triangle = [(2i16, 2i16), (17, 2), (2, 17)];
        fill_polygon(&mut canvas, &triangle, FillRule::EvenOdd, 0x0000_ff00);
        assert_eq!(canvas.pixel(3, 3), 0x0000_ff00, "just inside the corner");
        assert_eq!(canvas.pixel(2, 2), 0x0000_ff00, "on the vertex");
        assert_eq!(canvas.pixel(10, 10), 0, "outside the hypotenuse");
        assert_eq!(canvas.pixel(15, 15), 0, "outside, further along");
        // A triangle half of a 16x16 box: roughly half its pixels.
        let inside = lit(&canvas);
        assert!((90..=140).contains(&inside), "filled {inside} pixels");
    }

    #[test]
    fn the_winding_rule_fills_a_self_overlapping_polygon_where_even_odd_does_not() {
        // A square with a square notch cut by walking back over itself: even-odd leaves a hole,
        // winding fills it.
        let mut even_odd = canvas(12, 12);
        let mut winding = canvas(12, 12);
        let shape = [(2i16, 2i16), (10, 2), (10, 10), (6, 10), (6, 6), (10, 6), (10, 10), (2, 10)];
        fill_polygon(&mut even_odd, &shape, FillRule::EvenOdd, 0x00ff_ffff);
        fill_polygon(&mut winding, &shape, FillRule::Winding, 0x00ff_ffff);
        assert_eq!(even_odd.pixel(7, 7), 0, "even-odd leaves the overlap empty");
        assert_eq!(winding.pixel(7, 7), 0x00ff_ffff, "winding fills it");
    }

    #[test]
    fn a_pie_slice_is_wider_than_a_chord() {
        let arc = Arc { x: 0, y: 0, width: 20, height: 20, angle1: 0, angle2: 90 * 64 };
        let mut chord = canvas(20, 20);
        let mut pie = canvas(20, 20);
        fill_arc(&mut chord, &arc, ArcClosure::Chord, 0x00ff_ffff);
        fill_arc(&mut pie, &arc, ArcClosure::PieSlice, 0x00ff_ffff);
        // The quarter disc is the top-right one, so a point just above and right of the centre is
        // inside it (and inside the pie slice) but outside the circular segment the chord closes.
        assert_eq!(chord.pixel(10, 9), 0, "the chord leaves the pie's inner area empty");
        assert_eq!(pie.pixel(10, 9), 0x00ff_ffff);
        assert!(lit(&pie) > lit(&chord));
        // Angles are counter-clockwise on screen: the 0..90° quarter is the top-right one.
        assert_ne!(pie.pixel(15, 4), 0, "top-right quadrant is inside");
        assert_eq!(pie.pixel(4, 15), 0, "bottom-left quadrant is not");
    }

    #[test]
    fn a_full_circle_arc_covers_its_ring() {
        let mut canvas = canvas(24, 24);
        let ring = Arc { x: 2, y: 2, width: 20, height: 20, angle1: 0, angle2: 360 * 64 };
        arc(&mut canvas, &ring, 1, 0x00ff_ffff);
        // The ring's extremes are on the circle, and its centre is empty.
        assert_ne!(canvas.pixel(22, 12) | canvas.pixel(21, 12) | canvas.pixel(20, 12), 0, "right edge");
        assert_ne!(canvas.pixel(12, 22) | canvas.pixel(12, 21) | canvas.pixel(12, 20), 0, "bottom edge");
        assert_eq!(canvas.pixel(12, 12), 0, "the middle of a ring is empty");
    }
}
