//! Conservative clipping-box expansion for text rewriting (#5207).
//! Only a single, scoped rectangle whose subsequent painting is the replaced text may change.

use std::collections::{HashMap, HashSet};

use super::interp::{Carry, interpret, union};
use super::{Dict, Document, Matrix, Object, Op, TextLine};

pub(super) struct ClipBox {
    index: usize,
    transform: Matrix,
    pub(super) page: [f64; 4],
}

/// Graphics-state operators that cannot add to a current path or paint it.
fn state_op(op: &[u8]) -> bool {
    matches!(
        op,
        b"cm"
            | b"w"
            | b"J"
            | b"j"
            | b"M"
            | b"d"
            | b"ri"
            | b"i"
            | b"gs"
            | b"G"
            | b"g"
            | b"RG"
            | b"rg"
            | b"K"
            | b"k"
            | b"CS"
            | b"cs"
            | b"SC"
            | b"SCN"
            | b"sc"
            | b"scn"
    )
}

/// q/Q saves graphics state, not the current path. Refuse even a malformed path that began
/// before the scope: its earlier construction operators may still contribute to the clip.
fn path_empty(ops: &[Op]) -> bool {
    for op in ops.iter().rev() {
        match op.op.as_slice() {
            b"m" | b"l" | b"c" | b"v" | b"y" | b"h" | b"re" => return false,
            b"n" | b"f" | b"F" | b"f*" | b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*" => return true,
            _ => {}
        }
    }
    true
}

/// Nearest still-active clipping path. Do not look past a compound or otherwise unknown path.
/// Require an isolated rectangle after a graphics-state save, not an arbitrary earlier rectangle:
/// painting operators (including B* and b*) end a path, and re can also be one of several subpaths.
fn rectangle_clip(ops: &[Op], at: usize) -> Option<(usize, [f64; 4])> {
    let mut closed = 0usize;
    for (i, op) in ops.get(..at)?.iter().enumerate().rev() {
        match op.op.as_slice() {
            b"Q" => closed = closed.saturating_add(1),
            b"q" => closed = closed.saturating_sub(1),
            b"W" | b"W*" if closed == 0 => {
                let r = i.checked_sub(1)?;
                let rect = ops.get(r)?;
                let end = ops.get(i.checked_add(1)?)?;
                if !rect.is("re") || rect.operands.len() != 4 || !end.is("n") || !op.operands.is_empty() || !end.operands.is_empty() {
                    return None;
                }
                let prefix = ops.get(..r)?;
                let start = prefix.iter().rev().find(|op| !state_op(&op.op))?;
                if !start.is("q") || !start.operands.is_empty() || !path_empty(prefix) {
                    return None;
                }
                return rect.nums::<4>().map(|bounds| (r, bounds));
            }
            _ => {}
        }
    }
    None
}

/// The same clip must not cover an image, a different text run, a path or an unknown operation.
/// Inspect through the restoring Q, not just as far as the text being edited.
fn only_replaced_text(ops: &[Op], index: usize, at: usize, dropped: &HashSet<usize>) -> bool {
    let Some(start) = index.checked_add(3) else { return false };
    let Some(tail) = ops.get(start..) else { return false };
    let mut depth = 1usize;
    for (i, op) in tail.iter().enumerate() {
        let i = start + i;
        match op.op.as_slice() {
            b"q" => depth = depth.saturating_add(1),
            b"Q" => {
                depth -= 1;
                if depth == 0 {
                    return at < i;
                }
            }
            b"Tj" | b"TJ" | b"'" | b"\"" if dropped.contains(&i) => {}
            b"BT" | b"ET" | b"Tf" | b"Tm" | b"Td" | b"TD" | b"T*" | b"Tr" | b"Ts" | b"Tc" | b"Tw" | b"Tz" | b"TL" | b"BMC" | b"BDC" | b"EMC"
            | b"MP" | b"DP" => {}
            name if state_op(name) => {}
            _ => return false,
        }
    }
    false // No restoring Q.
}

/// The CTM in force just before operator `upto`, folding every cm with the q/Q stack.
fn ctm_before(ops: &[Op], upto: usize) -> Matrix {
    let mut ctm = Matrix::IDENTITY;
    let mut stack = Vec::new();
    for op in ops.get(..upto).unwrap_or_default() {
        match op.op.as_slice() {
            b"q" => stack.push(ctm),
            b"Q" => {
                if let Some(m) = stack.pop() {
                    ctm = m;
                }
            }
            b"cm" => {
                if let Some(m) = op.nums::<6>() {
                    ctm = Matrix(m).then(&ctm);
                }
            }
            _ => {}
        }
    }
    ctm
}

fn valid_rect(rect: [f64; 4]) -> bool {
    rect.iter().all(|n| n.is_finite()) && rect[0] < rect[2] && rect[1] < rect[3]
}

/// A tight, upright, unmirrored box around a source run, owned by the text being rewritten.
/// A broad page clip, an inverted rectangle, or a box shared with other paint stays unchanged.
pub(super) fn isolated_clip(ops: &[Op], at: usize, target: &TextLine, dropped: &HashSet<usize>) -> Option<ClipBox> {
    let (index, [x, y, w, h]) = rectangle_clip(ops, at)?;
    if !only_replaced_text(ops, index, at, dropped) {
        return None;
    }
    let transform = ctm_before(ops, index);
    let [a, b, c, d, _, _] = transform.0;
    if !(a > 1e-6 && d > 1e-6 && b == 0.0 && c == 0.0 && w > 1e-6 && h > 1e-6) {
        return None;
    }
    let (left, bottom) = transform.apply(x, y);
    let (right, top) = transform.apply(x + w, y + h);
    let page = [left, bottom, right, top];
    let tol = (target.rect[3] - target.rect[1]).abs().max(target.size).max(2.0);
    // A clip that already cuts the original run can be intentional (rather than a generated
    // text box). Keep it; allow only a sub-point tolerance for metric rounding.
    let [tl, tb, tr, tt] = target.rect;
    let fits = left <= tl + 0.5 && bottom <= tb + 0.5 && right >= tr - 0.5 && top >= tt - 0.5;
    if !fits || !valid_rect(page) || !valid_rect(target.rect) || page.iter().zip(target.rect).any(|(clip, text)| (clip - text).abs() > tol) {
        return None;
    }
    Some(ClipBox { index, transform, page })
}

impl ClipBox {
    /// Preserve the box and enlarge it just enough for the measured replacement in user space.
    pub(super) fn expand(&self, rect: [f64; 4]) -> Option<(usize, Op)> {
        if !valid_rect(rect) {
            return None;
        }
        let expanded = union(self.page, rect);
        if !valid_rect(expanded) || expanded == self.page {
            return None;
        }
        let inverse = self.transform.invert()?;
        let (x0, y0) = inverse.apply(expanded[0], expanded[1]);
        let (x1, y1) = inverse.apply(expanded[2], expanded[3]);
        if !valid_rect([x0, y0, x1, y1]) {
            return None;
        }
        let (w, h) = (x1 - x0, y1 - y0);
        if !w.is_finite() || !h.is_finite() {
            return None;
        }
        let n = pdfcraft_content::num;
        Some((self.index, Op::new("re", vec![n(x0), n(y0), n(w), n(h)])))
    }
}

pub(super) struct BlockClip<'a> {
    pub(super) enabled: bool,
    pub(super) ops: &'a [Op],
    pub(super) at: usize,
    pub(super) anchor: &'a TextLine,
    pub(super) dropped: &'a HashSet<usize>,
    pub(super) replacement: &'a [Op],
    pub(super) resources: &'a Dict,
    pub(super) fonts: &'a Dict,
    pub(super) lines: &'a [TextLine],
}

fn overlaps(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] < b[2] && a[2] > b[0] && a[1] < b[3] && a[3] > b[1]
}

/// The paragraph writer emits new glyphs at the last rewritten row. That row's clip may only
/// enclose a single original run. Measure the actual generated glyph runs, with the fonts and
/// CTM used by the rewrite, and expand only a proven text-only clip. Other text stays protected.
pub(super) fn widen_block_clip(doc: &Document, cx: BlockClip<'_>) -> Option<(usize, Op)> {
    if !cx.enabled {
        return None;
    }
    let clip = isolated_clip(cx.ops, cx.at, cx.anchor, cx.dropped)?;
    let mut resources = cx.resources.clone();
    resources.set(b"Font".to_vec(), Object::Dict(cx.fonts.clone()));
    let mut carry = Carry::new();
    carry.ts.ctm = ctm_before(cx.ops, cx.at);
    let shown = interpret(doc, cx.replacement, &resources, &mut HashMap::new(), &mut carry, None, None).ok()?;
    if shown.iter().any(|run| !valid_rect(run.rect)) {
        return None;
    }
    let rect = shown.iter().map(|run| run.rect).reduce(union)?;
    let source = cx.anchor.rect;
    let expanded = [
        rect[0] - (source[0] - clip.page[0]).max(0.0),
        rect[1] - (source[1] - clip.page[1]).max(0.0),
        rect[2] + (clip.page[2] - source[2]).max(0.0),
        rect[3] + (clip.page[3] - source[3]).max(0.0),
    ];
    // Do not widen over another line. In a styled rewrite a kept row is deliberately not dropped.
    if cx.lines.iter().any(|line| line.ops.iter().any(|op| !cx.dropped.contains(op)) && overlaps(rect, line.rect)) {
        return None;
    }
    clip.expand(expanded)
}
