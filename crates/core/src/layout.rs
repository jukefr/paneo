use paneo_protocol::{Direction, PaneId, Rect, SplitAxis};
use serde::{Deserialize, Serialize};

/// Binary Space Partitioning (BSP) layout tree for tiled panes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LayoutNode {
    Leaf(PaneId),
    Split {
        axis: SplitAxis,
        /// Fraction allocated to `first` (clamped to `0.15..=0.85`).
        ratio: f32,
        first: Box<LayoutNode>,
        second: Box<LayoutNode>,
    },
}

/// Interactive drag handle & shared hairline divider between two split children.
#[derive(Debug, Clone)]
pub struct DividerHit {
    /// Path of child steps from root (`false` = first, `true` = second) to this Split node.
    pub path: Vec<bool>,
    pub axis: SplitAxis,
    /// Column (for Vertical split) or Row (for Horizontal split) of the seam.
    pub seam: u16,
    /// Span start/end along the perpendicular axis.
    pub span_start: u16,
    pub span_end: u16,
    pub container: Rect,
}

impl DividerHit {
    pub fn hits(&self, col: u16, row: u16, tolerance: u16) -> bool {
        match self.axis {
            SplitAxis::Vertical => {
                col.abs_diff(self.seam) <= tolerance
                    && row >= self.span_start
                    && row < self.span_end
            }
            SplitAxis::Horizontal => {
                row.abs_diff(self.seam) <= tolerance
                    && col >= self.span_start
                    && col < self.span_end
            }
        }
    }
}

impl LayoutNode {
    pub fn single(pane: PaneId) -> Self {
        Self::Leaf(pane)
    }

    pub fn pane_ids(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.collect_ids(&mut out);
        out
    }

    fn collect_ids(&self, out: &mut Vec<PaneId>) {
        match self {
            Self::Leaf(id) => out.push(*id),
            Self::Split { first, second, .. } => {
                first.collect_ids(out);
                second.collect_ids(out);
            }
        }
    }

    pub fn contains(&self, pane: PaneId) -> bool {
        match self {
            Self::Leaf(id) => *id == pane,
            Self::Split { first, second, .. } => first.contains(pane) || second.contains(pane),
        }
    }

    pub fn pane_count(&self) -> usize {
        match self {
            Self::Leaf(_) => 1,
            Self::Split { first, second, .. } => first.pane_count() + second.pane_count(),
        }
    }

    /// Replace `old_pane` leaf in-place with `new_pane` without changing split layout.
    pub fn replace_pane(&mut self, old_pane: PaneId, new_pane: PaneId) -> bool {
        match self {
            Self::Leaf(id) if *id == old_pane => {
                *id = new_pane;
                true
            }
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                first.replace_pane(old_pane, new_pane) || second.replace_pane(old_pane, new_pane)
            }
        }
    }

    /// Replace `target` leaf with a split containing `target` (first) and `new_pane` (second).
    pub fn split_pane(&mut self, target: PaneId, axis: SplitAxis, new_pane: PaneId) -> bool {
        match self {
            Self::Leaf(id) if *id == target => {
                let old = *id;
                *self = Self::Split {
                    axis,
                    ratio: 0.5,
                    first: Box::new(Self::Leaf(old)),
                    second: Box::new(Self::Leaf(new_pane)),
                };
                true
            }
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                first.split_pane(target, axis, new_pane)
                    || second.split_pane(target, axis, new_pane)
            }
        }
    }

    /// Replace `target` leaf with a split placing `new_pane` on `side` of `target`.
    pub fn split_pane_on_side(
        &mut self,
        target: PaneId,
        side: Direction,
        new_pane: PaneId,
    ) -> bool {
        match self {
            Self::Leaf(id) if *id == target => {
                let old = *id;
                let (axis, first, second) = match side {
                    Direction::Left => (SplitAxis::Vertical, new_pane, old),
                    Direction::Right => (SplitAxis::Vertical, old, new_pane),
                    Direction::Up => (SplitAxis::Horizontal, new_pane, old),
                    Direction::Down => (SplitAxis::Horizontal, old, new_pane),
                };
                *self = Self::Split {
                    axis,
                    ratio: 0.5,
                    first: Box::new(Self::Leaf(first)),
                    second: Box::new(Self::Leaf(second)),
                };
                true
            }
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                first.split_pane_on_side(target, side, new_pane)
                    || second.split_pane_on_side(target, side, new_pane)
            }
        }
    }

    /// Swap the positions of two panes in place without changing split ratios.
    pub fn swap_panes(&mut self, a: PaneId, b: PaneId) -> bool {
        if a == b || !self.contains(a) || !self.contains(b) {
            return false;
        }
        self.swap_panes_inner(a, b);
        true
    }

    fn swap_panes_inner(&mut self, a: PaneId, b: PaneId) {
        match self {
            Self::Leaf(id) => {
                if *id == a {
                    *id = b;
                } else if *id == b {
                    *id = a;
                }
            }
            Self::Split { first, second, .. } => {
                first.swap_panes_inner(a, b);
                second.swap_panes_inner(a, b);
            }
        }
    }

    /// Detach `source` from its current split and dock it on `side` of `target`.
    pub fn move_pane_beside(self, source: PaneId, target: PaneId, side: Direction) -> Self {
        if source == target || !self.contains(source) || !self.contains(target) {
            return self;
        }
        let (reduced, _) = self.remove_pane(source);
        let mut tree = match reduced {
            Some(t) => t,
            None => return Self::Leaf(source),
        };
        tree.split_pane_on_side(target, side, source);
        tree
    }

    /// Remove `target` from the tree.
    pub fn remove_pane(self, target: PaneId) -> (Option<Self>, Option<PaneId>) {
        match self {
            Self::Leaf(id) if id == target => (None, None),
            Self::Leaf(id) => (Some(Self::Leaf(id)), None),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                if first.contains(target) {
                    let (new_first, focus) = first.remove_pane(target);
                    match new_first {
                        Some(f) => (
                            Some(Self::Split {
                                axis,
                                ratio,
                                first: Box::new(f),
                                second,
                            }),
                            focus,
                        ),
                        None => {
                            let next_focus = second.pane_ids().into_iter().next();
                            (Some(*second), next_focus)
                        }
                    }
                } else if second.contains(target) {
                    let (new_second, focus) = second.remove_pane(target);
                    match new_second {
                        Some(s) => (
                            Some(Self::Split {
                                axis,
                                ratio,
                                first,
                                second: Box::new(s),
                            }),
                            focus,
                        ),
                        None => {
                            let next_focus = first.pane_ids().into_iter().last();
                            (Some(*first), next_focus)
                        }
                    }
                } else {
                    (
                        Some(Self::Split {
                            axis,
                            ratio,
                            first,
                            second,
                        }),
                        None,
                    )
                }
            }
        }
    }

    pub fn compute_rects(&self, area: Rect, gap: u16) -> Vec<(PaneId, Rect)> {
        let mut out = Vec::new();
        self.compute_rects_inner(area, gap, &mut out);
        out
    }

    fn compute_rects_inner(&self, area: Rect, gap: u16, out: &mut Vec<(PaneId, Rect)>) {
        match self {
            Self::Leaf(id) => out.push((*id, area)),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let (r1, r2, _) = split_rect(area, *axis, *ratio, gap);
                first.compute_rects_inner(r1, gap, out);
                second.compute_rects_inner(r2, gap, out);
            }
        }
    }

    pub fn compute_dividers(&self, area: Rect, gap: u16) -> Vec<DividerHit> {
        let mut out = Vec::new();
        let mut path = Vec::new();
        self.compute_dividers_inner(area, gap, &mut path, &mut out);
        out
    }

    fn compute_dividers_inner(
        &self,
        area: Rect,
        gap: u16,
        path: &mut Vec<bool>,
        out: &mut Vec<DividerHit>,
    ) {
        if let Self::Split {
            axis,
            ratio,
            first,
            second,
        } = self
        {
            let (r1, r2, seam) = split_rect(area, *axis, *ratio, gap);
            let hit = match axis {
                SplitAxis::Vertical => DividerHit {
                    path: path.clone(),
                    axis: *axis,
                    seam,
                    span_start: area.y,
                    span_end: area.y.saturating_add(area.rows),
                    container: area,
                },
                SplitAxis::Horizontal => DividerHit {
                    path: path.clone(),
                    axis: *axis,
                    seam,
                    span_start: area.x,
                    span_end: area.x.saturating_add(area.cols),
                    container: area,
                },
            };
            out.push(hit);

            path.push(false);
            first.compute_dividers_inner(r1, gap, path, out);
            path.pop();

            path.push(true);
            second.compute_dividers_inner(r2, gap, path, out);
            path.pop();
        }
    }

    pub fn set_ratio_at_path(&mut self, path: &[bool], new_ratio: f32) -> bool {
        let clamped = new_ratio.clamp(0.15, 0.85);
        match (self, path.split_first()) {
            (Self::Split { ratio, .. }, None) => {
                *ratio = clamped;
                true
            }
            (Self::Split { first, second, .. }, Some((go_second, rest))) => {
                if *go_second {
                    second.set_ratio_at_path(rest, clamped)
                } else {
                    first.set_ratio_at_path(rest, clamped)
                }
            }
            _ => false,
        }
    }

    /// Resize the nearest enclosing split of `target` along the axis implied by `direction`.
    pub fn resize_pane(
        &mut self,
        target: PaneId,
        direction: Direction,
        delta_cells: i16,
        area: Rect,
        gap: u16,
    ) -> bool {
        let wanted_axis = match direction {
            Direction::Left | Direction::Right => SplitAxis::Vertical,
            Direction::Up | Direction::Down => SplitAxis::Horizontal,
        };
        let sign = match direction {
            Direction::Right | Direction::Down => 1.0f32,
            Direction::Left | Direction::Up => -1.0f32,
        };
        self.resize_inner(target, wanted_axis, sign * (delta_cells as f32), area, gap)
    }

    fn resize_inner(
        &mut self,
        target: PaneId,
        wanted_axis: SplitAxis,
        delta_cells: f32,
        area: Rect,
        gap: u16,
    ) -> bool {
        let Self::Split {
            axis,
            ratio,
            first,
            second,
        } = self
        else {
            return false;
        };

        let (r1, r2, _) = split_rect(area, *axis, *ratio, gap);
        let in_first = first.contains(target);
        let in_second = !in_first && second.contains(target);
        if !in_first && !in_second {
            return false;
        }

        // Prefer adjusting the deepest enclosing split on the matching axis first.
        let child_handled = if in_first {
            first.resize_inner(target, wanted_axis, delta_cells, r1, gap)
        } else {
            second.resize_inner(target, wanted_axis, delta_cells, r2, gap)
        };
        if child_handled {
            return true;
        }

        if *axis == wanted_axis {
            let total = match axis {
                SplitAxis::Vertical => area.cols.saturating_sub(gap).max(1) as f32,
                SplitAxis::Horizontal => area.rows.saturating_sub(gap).max(1) as f32,
            };
            let delta_ratio = delta_cells / total;
            *ratio = (*ratio + delta_ratio).clamp(0.15, 0.85);
            return true;
        }

        false
    }

    /// Find the best neighboring pane in `direction` using geometric edge proximity.
    pub fn find_neighbor(
        &self,
        area: Rect,
        current: PaneId,
        direction: Direction,
        gap: u16,
    ) -> Option<PaneId> {
        let rects = self.compute_rects(area, gap);
        let (_, cur) = rects.iter().find(|(id, _)| *id == current)?;

        let cur_cx = cur.x as i32 + (cur.cols as i32) / 2;
        let cur_cy = cur.y as i32 + (cur.rows as i32) / 2;

        let mut best: Option<(i32, PaneId)> = None;

        for &(id, r) in &rects {
            if id == current {
                continue;
            }
            let r_right = r.x.saturating_add(r.cols);
            let r_bottom = r.y.saturating_add(r.rows);
            let cur_right = cur.x.saturating_add(cur.cols);
            let cur_bottom = cur.y.saturating_add(cur.rows);

            let (primary_dist, overlap, secondary_dist) = match direction {
                Direction::Left => {
                    if r_right > cur.x {
                        continue;
                    }
                    let dist = (cur.x - r_right) as i32;
                    let ov = range_overlap(cur.y, cur_bottom, r.y, r_bottom);
                    let r_cy = r.y as i32 + (r.rows as i32) / 2;
                    (dist, ov, (cur_cy - r_cy).abs())
                }
                Direction::Right => {
                    if r.x < cur_right {
                        continue;
                    }
                    let dist = (r.x - cur_right) as i32;
                    let ov = range_overlap(cur.y, cur_bottom, r.y, r_bottom);
                    let r_cy = r.y as i32 + (r.rows as i32) / 2;
                    (dist, ov, (cur_cy - r_cy).abs())
                }
                Direction::Up => {
                    if r_bottom > cur.y {
                        continue;
                    }
                    let dist = (cur.y - r_bottom) as i32;
                    let ov = range_overlap(cur.x, cur_right, r.x, r_right);
                    let r_cx = r.x as i32 + (r.cols as i32) / 2;
                    (dist, ov, (cur_cx - r_cx).abs())
                }
                Direction::Down => {
                    if r.y < cur_bottom {
                        continue;
                    }
                    let dist = (r.y - cur_bottom) as i32;
                    let ov = range_overlap(cur.x, cur_right, r.x, r_right);
                    let r_cx = r.x as i32 + (r.cols as i32) / 2;
                    (dist, ov, (cur_cx - r_cx).abs())
                }
            };

            if overlap == 0 {
                continue;
            }
            let score = primary_dist * 1000 + secondary_dist;
            if best.is_none_or(|(best_score, _)| score < best_score) {
                best = Some((score, id));
            }
        }

        best.map(|(_, id)| id)
    }
}

/// Split `area` along `axis` with an optional `gap` (0 for touching panes, 1 for a shared hairline).
/// Returns `(first_rect, second_rect, seam_coord)`.
pub fn split_rect(area: Rect, axis: SplitAxis, ratio: f32, gap: u16) -> (Rect, Rect, u16) {
    match axis {
        SplitAxis::Vertical => {
            if area.cols <= 1 {
                return (area, area, area.x);
            }
            let eff_gap = if area.cols >= 5 { gap } else { 0 };
            let avail = area.cols.saturating_sub(eff_gap).max(2);
            let min_w = if avail >= 8 { 4u16 } else { 1u16 };
            let max_w = avail.saturating_sub(min_w).max(min_w);
            let first_cols = ((avail as f32) * ratio)
                .round()
                .clamp(min_w as f32, max_w as f32) as u16;
            let second_cols = avail.saturating_sub(first_cols).max(1);
            let seam = area.x.saturating_add(first_cols);
            (
                Rect {
                    x: area.x,
                    y: area.y,
                    cols: first_cols,
                    rows: area.rows,
                },
                Rect {
                    x: seam.saturating_add(eff_gap),
                    y: area.y,
                    cols: second_cols,
                    rows: area.rows,
                },
                seam,
            )
        }
        SplitAxis::Horizontal => {
            if area.rows <= 1 {
                return (area, area, area.y);
            }
            let eff_gap = if area.rows >= 4 { gap } else { 0 };
            let avail = area.rows.saturating_sub(eff_gap).max(2);
            let min_h = if avail >= 6 { 2u16 } else { 1u16 };
            let max_h = avail.saturating_sub(min_h).max(min_h);
            let first_rows = ((avail as f32) * ratio)
                .round()
                .clamp(min_h as f32, max_h as f32) as u16;
            let second_rows = avail.saturating_sub(first_rows).max(1);
            let seam = area.y.saturating_add(first_rows);
            (
                Rect {
                    x: area.x,
                    y: area.y,
                    cols: area.cols,
                    rows: first_rows,
                },
                Rect {
                    x: area.x,
                    y: seam.saturating_add(eff_gap),
                    cols: area.cols,
                    rows: second_rows,
                },
                seam,
            )
        }
    }
}

pub fn centered_float_rect(workspace: Rect, width_pct: u16, height_pct: u16) -> Rect {
    positioned_float_rect(workspace, width_pct, height_pct, (0, 0))
}

/// Compute a floating pane rectangle offset from center and clamped strictly inside `workspace`.
pub fn positioned_float_rect(
    workspace: Rect,
    width_pct: u16,
    height_pct: u16,
    offset: (i16, i16),
) -> Rect {
    if workspace.cols == 0 || workspace.rows == 0 {
        return workspace;
    }
    let max_cols = workspace.cols.saturating_sub(2).max(workspace.cols.min(4)).max(1);
    let min_cols = 12u16.min(max_cols);
    let cols = ((workspace.cols as u32 * width_pct as u32) / 100)
        .clamp(min_cols as u32, max_cols as u32) as u16;
    let max_rows = workspace.rows.saturating_sub(2).max(workspace.rows.min(3)).max(1);
    let min_rows = 6u16.min(max_rows);
    let rows = ((workspace.rows as u32 * height_pct as u32) / 100)
        .clamp(min_rows as u32, max_rows as u32) as u16;
    let cx = workspace.x as i32 + (workspace.cols.saturating_sub(cols) / 2) as i32;
    let cy = workspace.y as i32 + (workspace.rows.saturating_sub(rows) / 2) as i32;
    let min_x = workspace.x as i32;
    let max_x = workspace.x as i32 + workspace.cols.saturating_sub(cols) as i32;
    let min_y = workspace.y as i32;
    let max_y = workspace.y as i32 + workspace.rows.saturating_sub(rows) as i32;
    let x = (cx + offset.0 as i32).clamp(min_x, max_x) as u16;
    let y = (cy + offset.1 as i32).clamp(min_y, max_y) as u16;
    Rect { x, y, cols, rows }
}

fn range_overlap(a0: u16, a1: u16, b0: u16, b1: u16) -> u16 {
    a1.min(b1).saturating_sub(a0.max(b0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_focus_resize_and_remove_with_shared_divider() {
        let area = Rect {
            x: 0,
            y: 0,
            cols: 101,
            rows: 41,
        };
        let mut tree = LayoutNode::single(1);
        assert!(tree.split_pane(1, SplitAxis::Vertical, 2));
        assert!(tree.split_pane(2, SplitAxis::Horizontal, 3));

        let rects = tree.compute_rects(area, 1);
        // Left pane (50) + 1 divider + right column (50) == 101 cols.
        assert_eq!(rects[0].1.cols + 1 + rects[1].1.cols, 101);
        // Right top (20) + 1 divider + right bottom (20) == 41 rows.
        assert_eq!(rects[1].1.rows + 1 + rects[2].1.rows, 41);

        assert_eq!(tree.find_neighbor(area, 1, Direction::Right, 1), Some(2));
        assert_eq!(tree.find_neighbor(area, 2, Direction::Down, 1), Some(3));
        assert_eq!(tree.find_neighbor(area, 3, Direction::Up, 1), Some(2));
        assert_eq!(tree.find_neighbor(area, 3, Direction::Left, 1), Some(1));

        let before = tree.compute_rects(area, 1);
        assert!(tree.resize_pane(1, Direction::Right, 10, area, 1));
        let after = tree.compute_rects(area, 1);
        assert!(after[0].1.cols > before[0].1.cols);

        let (reduced, next_focus) = tree.remove_pane(2);
        let reduced = reduced.unwrap();
        assert_eq!(reduced.pane_ids(), vec![1, 3]);
        assert_eq!(next_focus, Some(3));
    }

    #[test]
    fn swap_panes_move_beside_and_positioned_float_clamp() {
        let area = Rect {
            x: 0,
            y: 1,
            cols: 101,
            rows: 30,
        };
        let mut tree = LayoutNode::single(1);
        tree.split_pane(1, SplitAxis::Vertical, 2);
        tree.split_pane(2, SplitAxis::Horizontal, 3);

        // Swap top-right (2) and bottom-right (3).
        assert!(tree.swap_panes(2, 3));
        assert_eq!(tree.pane_ids(), vec![1, 3, 2]);

        // Move bottom-right (2) to left side of pane 1.
        let moved = tree.move_pane_beside(2, 1, Direction::Left);
        assert_eq!(moved.pane_ids(), vec![2, 1, 3]);
        let rects = moved.compute_rects(area, 1);
        assert_eq!(rects[0].0, 2);
        assert_eq!(rects[0].1.x, 0);

        // Floating pane offset clamps strictly inside workspace bounds.
        let clamped_left = positioned_float_rect(area, 60, 60, (-500, -500));
        assert_eq!(clamped_left.x, area.x);
        assert_eq!(clamped_left.y, area.y);
        let clamped_right = positioned_float_rect(area, 60, 60, (500, 500));
        assert_eq!(clamped_right.x + clamped_right.cols, area.x + area.cols);
        assert_eq!(clamped_right.y + clamped_right.rows, area.y + area.rows);
    }

    #[test]
    fn tiny_viewports_never_panic_or_overflow_layout() {
        for cols in 1..=18 {
            for rows in 1..=12 {
                let area = Rect { x: 0, y: 0, cols, rows };
                let f = positioned_float_rect(area, 80, 78, (0, 0));
                assert!(f.cols >= 1 && f.rows >= 1);
                assert!(f.x + f.cols <= cols);
                assert!(f.y + f.rows <= rows);

                let (v1, v2, _) = split_rect(area, SplitAxis::Vertical, 0.5, 1);
                assert!(v1.x + v1.cols <= cols);
                assert!(v2.x + v2.cols <= cols);

                let (h1, h2, _) = split_rect(area, SplitAxis::Horizontal, 0.5, 1);
                assert!(h1.y + h1.rows <= rows);
                assert!(h2.y + h2.rows <= rows);
            }
        }
        // Zero-sized workspace returns zero-sized rect without overflowing bounds.
        let empty = positioned_float_rect(Rect { x: 0, y: 0, cols: 0, rows: 0 }, 80, 78, (0, 0));
        assert_eq!(empty.cols, 0);
        assert_eq!(empty.rows, 0);
    }
}
