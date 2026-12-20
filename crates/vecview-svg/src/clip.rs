//! `clip-path`, reduced to an axis-aligned rectangle in canvas coordinates.
//!
//! matplotlib clips every plotted line and marker to the axes rectangle, and Typst clips a
//! `box(clip: true)` to its frame, so a rectangle covers what figures use. A clip path of another
//! shape is approximated by its bounding rectangle: everything outside that rectangle is cut, the
//! corners of a rounded or circular clip are not.
//!
//! Cutting happens on the geometry, before tessellation. A path wholly inside keeps its curves; one
//! that crosses the edge is flattened to line segments, its fill cut as polygons and its stroke as
//! polylines. A cut stroke still has its full width at the cut end, so it may reach past the edge
//! by half its width. Raster images are dropped when wholly outside and otherwise kept whole.

use vecview_core::{DrawCommand, PathData, PathSegment};

/// `[x0, y0, x1, y1]` in canvas coordinates. Empty when `x0 >= x1` or `y0 >= y1`.
pub type Rect = [f32; 4];

pub fn is_empty(r: &Rect) -> bool {
    r[0] >= r[2] || r[1] >= r[3]
}

/// `r` narrowed by the clip already in force, if any.
pub fn narrow(outer: Option<Rect>, r: Rect) -> Rect {
    match outer {
        Some(o) => [
            o[0].max(r[0]),
            o[1].max(r[1]),
            o[2].min(r[2]),
            o[3].min(r[3]),
        ],
        None => r,
    }
}

/// The rectangle a `clip-path` leaves visible, for a group whose canvas transform is `ts`. Follows
/// resvg: the clip's own transform applies to its contents, the clip path's own clip does not.
pub fn bounds_of(cp: &usvg::ClipPath, ts: usvg::Transform) -> Rect {
    let mut acc: Option<Rect> = None;
    group_bounds(cp.root(), ts.pre_concat(cp.transform()), &mut acc);
    // A clip path with nothing in it hides everything.
    let r = acc.unwrap_or([0.0; 4]);
    match cp.clip_path() {
        Some(inner) => narrow(Some(bounds_of(inner, ts)), r),
        None => r,
    }
}

fn group_bounds(group: &usvg::Group, ts: usvg::Transform, acc: &mut Option<Rect>) {
    for node in group.children() {
        match node {
            usvg::Node::Path(p) if p.is_visible() => {
                let data = p
                    .data()
                    .clone()
                    .transform(ts)
                    .unwrap_or_else(|| p.data().clone());
                let b = data.bounds();
                grow(acc, [b.left(), b.top(), b.right(), b.bottom()]);
            }
            usvg::Node::Group(g) => group_bounds(g, ts.pre_concat(g.transform()), acc),
            usvg::Node::Text(t) => group_bounds(t.flattened(), ts, acc),
            _ => {}
        }
    }
}

fn grow(acc: &mut Option<Rect>, r: Rect) {
    *acc = Some(match *acc {
        Some(a) => [
            a[0].min(r[0]),
            a[1].min(r[1]),
            a[2].max(r[2]),
            a[3].max(r[3]),
        ],
        None => r,
    });
}

/// Push `path` cut to `clip`.
pub fn push(path: PathData, clip: Option<Rect>, out: &mut Vec<DrawCommand>) {
    let Some(c) = clip else {
        out.push(DrawCommand::Path(path));
        return;
    };
    let Some(b) = segment_bounds(&path.segments) else {
        return;
    };
    let pad = path.stroke.as_ref().map_or(0.0, |s| s.width / 2.0);
    let b = [b[0] - pad, b[1] - pad, b[2] + pad, b[3] + pad];
    if b[0] >= c[0] && b[1] >= c[1] && b[2] <= c[2] && b[3] <= c[3] {
        out.push(DrawCommand::Path(path));
        return;
    }
    if b[2] <= c[0] || b[0] >= c[2] || b[3] <= c[1] || b[1] >= c[3] {
        return;
    }

    let polys = super::flatten(&path.segments);
    if let Some(fill) = path.fill {
        let mut segments = Vec::new();
        for ring in &polys {
            let cut = clip_polygon(ring, &c);
            if cut.len() >= 3 {
                segments.push(PathSegment::MoveTo(cut[0]));
                segments.extend(cut[1..].iter().map(|&p| PathSegment::LineTo(p)));
                segments.push(PathSegment::Close);
            }
        }
        if !segments.is_empty() {
            out.push(DrawCommand::Path(PathData {
                segments,
                fill: Some(fill),
                stroke: None,
            }));
        }
    }
    if let Some(stroke) = path.stroke {
        let mut segments = Vec::new();
        for poly in &polys {
            clip_polyline(poly, &c, &mut segments);
        }
        if !segments.is_empty() {
            out.push(DrawCommand::Path(PathData {
                segments,
                fill: None,
                stroke: Some(stroke),
            }));
        }
    }
}

/// Bounds of every point, control points included (a curve stays inside its control hull).
fn segment_bounds(segments: &[PathSegment]) -> Option<Rect> {
    let mut acc: Option<Rect> = None;
    let mut add = |p: [f32; 2]| grow(&mut acc, [p[0], p[1], p[0], p[1]]);
    for seg in segments {
        match *seg {
            PathSegment::MoveTo(a) | PathSegment::LineTo(a) => add(a),
            PathSegment::QuadTo(c, a) => {
                add(c);
                add(a);
            }
            PathSegment::CubicTo(c1, c2, a) => {
                add(c1);
                add(c2);
                add(a);
            }
            PathSegment::Close => {}
        }
    }
    acc
}

/// Sutherland–Hodgman against the rectangle's four edges. Each ring of a fill is cut on its own;
/// against a convex clip that keeps the winding of every point inside, so both fill rules hold.
fn clip_polygon(ring: &[[f32; 2]], c: &Rect) -> Vec<[f32; 2]> {
    let mut pts = ring.to_vec();
    // (axis, bound, keep the side >= bound?)
    for (axis, bound, keep_ge) in [
        (0, c[0], true),
        (0, c[2], false),
        (1, c[1], true),
        (1, c[3], false),
    ] {
        if pts.is_empty() {
            break;
        }
        let inside = |p: &[f32; 2]| {
            if keep_ge {
                p[axis] >= bound
            } else {
                p[axis] <= bound
            }
        };
        let mut next = Vec::with_capacity(pts.len() + 4);
        for i in 0..pts.len() {
            let a = pts[i];
            let b = pts[(i + 1) % pts.len()];
            let (ia, ib) = (inside(&a), inside(&b));
            if ia {
                next.push(a);
            }
            if ia != ib {
                let t = (bound - a[axis]) / (b[axis] - a[axis]);
                next.push([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]);
            }
        }
        pts = next;
    }
    pts
}

/// Liang–Barsky on each segment; consecutive visible pieces stay one polyline.
fn clip_polyline(poly: &[[f32; 2]], c: &Rect, out: &mut Vec<PathSegment>) {
    let mut pen: Option<[f32; 2]> = None;
    for w in poly.windows(2) {
        let (a, b) = (w[0], w[1]);
        let Some((p0, p1)) = clip_segment(a, b, c) else {
            pen = None;
            continue;
        };
        if pen != Some(p0) {
            out.push(PathSegment::MoveTo(p0));
        }
        out.push(PathSegment::LineTo(p1));
        pen = (p1 == b).then_some(p1);
    }
}

fn clip_segment(a: [f32; 2], b: [f32; 2], c: &Rect) -> Option<([f32; 2], [f32; 2])> {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let (mut t0, mut t1) = (0.0f32, 1.0f32);
    for (p, q) in [
        (-dx, a[0] - c[0]),
        (dx, c[2] - a[0]),
        (-dy, a[1] - c[1]),
        (dy, c[3] - a[1]),
    ] {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else {
            let t = q / p;
            if p < 0.0 {
                t0 = t0.max(t);
            } else {
                t1 = t1.min(t);
            }
        }
    }
    if t0 > t1 {
        return None;
    }
    let at = |t: f32| [a[0] + dx * t, a[1] + dy * t];
    Some((
        if t0 == 0.0 { a } else { at(t0) },
        if t1 == 1.0 { b } else { at(t1) },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vecview_core::{Color, Stroke};

    const BOX: Rect = [0.0, 0.0, 10.0, 10.0];

    fn line(a: [f32; 2], b: [f32; 2]) -> PathData {
        PathData {
            segments: vec![PathSegment::MoveTo(a), PathSegment::LineTo(b)],
            fill: None,
            stroke: Some(Stroke {
                color: Color::rgba(0, 0, 0, 255),
                width: 0.0,
            }),
        }
    }

    fn segments(out: &[DrawCommand]) -> Vec<PathSegment> {
        out.iter()
            .flat_map(|c| match c {
                DrawCommand::Path(p) => p.segments.clone(),
                DrawCommand::Image(_) => Vec::new(),
            })
            .collect()
    }

    #[test]
    fn a_line_crossing_the_box_is_cut_at_its_edges() {
        let mut out = Vec::new();
        push(line([-5.0, 5.0], [15.0, 5.0]), Some(BOX), &mut out);
        assert_eq!(
            segments(&out),
            vec![
                PathSegment::MoveTo([0.0, 5.0]),
                PathSegment::LineTo([10.0, 5.0])
            ]
        );
    }

    #[test]
    fn inside_is_kept_as_is_and_outside_dropped() {
        let mut out = Vec::new();
        push(line([1.0, 1.0], [9.0, 9.0]), Some(BOX), &mut out);
        push(line([20.0, 1.0], [30.0, 9.0]), Some(BOX), &mut out);
        assert_eq!(
            segments(&out),
            vec![
                PathSegment::MoveTo([1.0, 1.0]),
                PathSegment::LineTo([9.0, 9.0])
            ]
        );
    }

    #[test]
    fn a_fill_is_cut_to_the_box() {
        let square = PathData {
            segments: vec![
                PathSegment::MoveTo([5.0, 5.0]),
                PathSegment::LineTo([15.0, 5.0]),
                PathSegment::LineTo([15.0, 15.0]),
                PathSegment::LineTo([5.0, 15.0]),
                PathSegment::Close,
            ],
            fill: Some(vecview_core::Fill {
                color: Color::rgba(0, 0, 0, 255),
                rule: vecview_core::FillRule::NonZero,
            }),
            stroke: None,
        };
        let mut out = Vec::new();
        push(square, Some(BOX), &mut out);
        let pts: Vec<[f32; 2]> = segments(&out)
            .into_iter()
            .filter_map(|s| match s {
                PathSegment::MoveTo(p) | PathSegment::LineTo(p) => Some(p),
                _ => None,
            })
            .collect();
        assert!(pts
            .iter()
            .all(|p| p[0] >= 5.0 && p[0] <= 10.0 && p[1] >= 5.0 && p[1] <= 10.0));
        assert!(pts.contains(&[10.0, 10.0]));
    }

    #[test]
    fn nested_clips_narrow() {
        assert_eq!(
            narrow(Some(BOX), [5.0, -5.0, 20.0, 5.0]),
            [5.0, 0.0, 10.0, 5.0]
        );
        assert!(is_empty(&narrow(Some(BOX), [20.0, 0.0, 30.0, 10.0])));
    }
}
