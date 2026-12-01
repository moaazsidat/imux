//! Reconstructing and representing an iTerm2 tab's split pane tree.
//!
//! iTerm2's AppleScript API returns a tab's sessions in DFS pre-order of its
//! split tree (left-to-right for vertical splits, top-to-bottom for horizontal
//! splits) together with each session's `(columns, rows)`. Dynamic programming
//! over contiguous slices of that pre-order recovers the binary split tree and
//! each split's proportion (`bias`).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A tab's binary split tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SplitNode {
    Leaf {
        session_id: String,
    },
    Split {
        /// True for a vertical divider (side-by-side panes, `split vertically`);
        /// false for a horizontal divider (stacked panes, `split horizontally`).
        vertical: bool,
        /// Fraction of space belonging to `first`, in `0.0..1.0`.
        bias: f64,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

impl SplitNode {
    /// Structure-only fingerprint (omitting session IDs) so snapshots of an
    /// unchanged layout compare equal.
    pub fn fingerprint(&self) -> Value {
        match self {
            SplitNode::Leaf { .. } => json!("leaf"),
            SplitNode::Split {
                vertical,
                bias,
                first,
                second,
            } => {
                // Bucket bias to whole percents so 1-cell jitter does not count
                // as a layout change.
                let pct = (bias * 100.0).round() as u8;
                json!({
                    "v": vertical,
                    "b": pct,
                    "1": first.fingerprint(),
                    "2": second.fingerprint(),
                })
            }
        }
    }

    /// Short human-readable description for `imux show` / `imux resume -n`.
    pub fn summary(&self) -> String {
        match self {
            SplitNode::Leaf { .. } => "single".to_string(),
            SplitNode::Split { .. } => {
                let (v, h) = self.counts();
                match (v, h) {
                    (_, 0) => format!("{}v", v + 1),
                    (0, _) => format!("{}h", h + 1),
                    _ => "splits".to_string(),
                }
            }
        }
    }

    fn counts(&self) -> (usize, usize) {
        match self {
            SplitNode::Leaf { .. } => (0, 0),
            SplitNode::Split {
                vertical,
                first,
                second,
                ..
            } => {
                let (v1, h1) = first.counts();
                let (v2, h2) = second.counts();
                if *vertical {
                    (v1 + v2 + 1, h1 + h2)
                } else {
                    (v1 + v2, h1 + h2 + 1)
                }
            }
        }
    }
}

/// One pane's measured geometry for tree inference.
#[derive(Debug, Clone)]
pub struct PaneRect<'a> {
    pub id: &'a str,
    pub cols: u32,
    pub rows: u32,
}

#[derive(Debug, Clone)]
struct Cell {
    node: SplitNode,
    /// Achievable width interval `[w_min, w_max]` accounting for split dividers.
    w_min: f64,
    w_max: f64,
    w_nom: f64,
    /// Achievable height interval `[h_min, h_max]` accounting for dividers and
    /// optional per-pane title bars (1..=3 rows per horizontal split).
    h_min: f64,
    h_max: f64,
    h_nom: f64,
    /// Lower is a better geometric match.
    cost: f64,
}

/// Infers the binary split tree from panes in iTerm2's DFS pre-order.
pub fn infer(panes: &[PaneRect<'_>]) -> Option<SplitNode> {
    let n = panes.len();
    if n == 0 {
        return None;
    }
    if n == 1 {
        return Some(SplitNode::Leaf {
            session_id: panes[0].id.to_string(),
        });
    }

    // dp[l][len - 1] keeps the best reconstruction for each distinct bounding
    // shape `(w_bucket, h_bucket)` of `panes[l..l + len]`, so a valid subtree
    // needed by a parent split is never pruned in favour of a taller/wider one.
    let mut dp: Vec<Vec<Vec<Cell>>> = (0..n).map(|l| vec![Vec::new(); n - l]).collect();

    for (i, p) in panes.iter().enumerate() {
        let w = p.cols.max(1) as f64;
        let h = p.rows.max(1) as f64;
        dp[i][0].push(Cell {
            node: SplitNode::Leaf {
                session_id: p.id.to_string(),
            },
            w_min: w,
            w_max: w,
            w_nom: w,
            h_min: h,
            h_max: h,
            h_nom: h,
            cost: 0.0,
        });
    }

    // Cap candidates per cell to keep worst-case complexity bounded even on
    // tabs with many panes.
    const MAX_PER_CELL: usize = 16;

    for len in 2..=n {
        for l in 0..=n - len {
            let mut by_shape: std::collections::BTreeMap<(u32, u32), Cell> = std::collections::BTreeMap::new();
            // Iterate left_len from 1 upward so ties favour right-leaning
            // trees, which create panes in natural left-to-right / top-to-bottom order.
            for left_len in 1..len {
                let right_len = len - left_len;
                let lefts = &dp[l][left_len - 1];
                let rights = &dp[l + left_len][right_len - 1];
                for a in lefts {
                    for b in rights {
                        for candidate in [combine_vertical(a, b), combine_horizontal(a, b)] {
                            // Bucket dimensions by ~2 cells so near-identical shapes
                            // compete directly by cost.
                            let key = (
                                (candidate.w_nom / 2.0).round() as u32,
                                (candidate.h_nom / 2.0).round() as u32,
                            );
                            match by_shape.get(&key) {
                                Some(cur) if candidate.cost >= cur.cost - 1e-9 => {}
                                _ => {
                                    by_shape.insert(key, candidate);
                                }
                            }
                        }
                    }
                }
            }
            let mut cells: Vec<Cell> = by_shape.into_values().collect();
            cells.sort_by(|a, b| a.cost.total_cmp(&b.cost));
            cells.truncate(MAX_PER_CELL);
            dp[l][len - 1] = cells;
        }
    }

    dp[0][n - 1]
        .iter()
        .min_by(|a, b| a.cost.total_cmp(&b.cost))
        .map(|c| c.node.clone())
}

/// Gap between two closed intervals `[a_min, a_max]` and `[b_min, b_max]`, 0 if they overlap.
fn interval_gap(a_min: f64, a_max: f64, b_min: f64, b_max: f64) -> f64 {
    if a_max < b_min {
        b_min - a_max
    } else if b_max < a_min {
        a_min - b_max
    } else {
        0.0
    }
}

/// Merges two matched intervals: their intersection if they overlap, else their hull.
fn merge_matched(a_min: f64, a_max: f64, b_min: f64, b_max: f64) -> (f64, f64) {
    let lo = a_min.max(b_min);
    let hi = a_max.min(b_max);
    if lo <= hi {
        (lo, hi)
    } else {
        (a_min.min(b_min), a_max.max(b_max))
    }
}

/// Side-by-side split (vertical divider): heights must match, widths add.
fn combine_vertical(a: &Cell, b: &Cell) -> Cell {
    let gap = interval_gap(a.h_min, a.h_max, b.h_min, b.h_max);
    // Allow 1-row rounding jitter between matching heights at very small cost;
    // penalize real height mismatches heavily.
    let mismatch = if gap <= 1.0 { gap * 0.5 } else { gap * 10.0 };
    let nom_diff = (a.h_nom - b.h_nom).abs() * 0.01;
    let cost = a.cost + b.cost + mismatch + nom_diff;

    let (h_min, h_max) = merge_matched(a.h_min, a.h_max, b.h_min, b.h_max);
    let h_nom = 0.5 * (h_min + h_max);
    // iTerm2's 1px vertical divider consumes 0 or 1 character column.
    let w_min = a.w_min + b.w_min;
    let w_max = a.w_max + b.w_max + 1.0;
    let w_nom = a.w_nom + b.w_nom + 0.5;
    let bias = (a.w_nom / (a.w_nom + b.w_nom)).clamp(0.05, 0.95);

    Cell {
        node: SplitNode::Split {
            vertical: true,
            bias: (bias * 1000.0).round() / 1000.0,
            first: Box::new(a.node.clone()),
            second: Box::new(b.node.clone()),
        },
        w_min,
        w_max,
        w_nom,
        h_min,
        h_max,
        h_nom,
        cost,
    }
}

/// Top-and-bottom split (horizontal divider): widths must match, heights add.
fn combine_horizontal(a: &Cell, b: &Cell) -> Cell {
    let gap = interval_gap(a.w_min, a.w_max, b.w_min, b.w_max);
    let mismatch = if gap <= 1.0 { gap * 0.5 } else { gap * 10.0 };
    let nom_diff = (a.w_nom - b.w_nom).abs() * 0.01;
    let cost = a.cost + b.cost + mismatch + nom_diff;

    let (w_min, w_max) = merge_matched(a.w_min, a.w_max, b.w_min, b.w_max);
    let w_nom = 0.5 * (w_min + w_max);
    // A horizontal divider consumes 1 row without per-pane title bars, or 2..=3
    // rows with per-pane title bars.
    let h_min = a.h_min + b.h_min + 1.0;
    let h_max = a.h_max + b.h_max + 3.0;
    let h_nom = a.h_nom + b.h_nom + 2.0;
    let bias = (a.h_nom / (a.h_nom + b.h_nom)).clamp(0.05, 0.95);

    Cell {
        node: SplitNode::Split {
            vertical: false,
            bias: (bias * 1000.0).round() / 1000.0,
            first: Box::new(a.node.clone()),
            second: Box::new(b.node.clone()),
        },
        w_min,
        w_max,
        w_nom,
        h_min,
        h_max,
        h_nom,
        cost,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r<'a>(id: &'a str, cols: u32, rows: u32) -> PaneRect<'a> {
        PaneRect { id, cols, rows }
    }

    #[test]
    fn single_pane() {
        let tree = infer(&[r("a", 120, 40)]).unwrap();
        assert_eq!(tree, SplitNode::Leaf { session_id: "a".into() });
        assert_eq!(tree.summary(), "single");
    }

    #[test]
    fn two_side_by_side_and_two_stacked() {
        let v = infer(&[r("a", 90, 44), r("b", 91, 44)]).unwrap();
        assert_eq!(v.summary(), "2v");
        let SplitNode::Split { vertical, bias, .. } = v else {
            panic!("expected split");
        };
        assert!(vertical);
        assert!((bias - 0.5).abs() < 0.02, "bias={bias}");

        let h = infer(&[r("a", 180, 30), r("b", 180, 12)]).unwrap();
        assert_eq!(h.summary(), "2h");
        let SplitNode::Split { vertical, bias, .. } = h else {
            panic!("expected split");
        };
        assert!(!vertical);
        assert!((bias - 30.0 / 42.0).abs() < 0.02, "bias={bias}");
    }

    #[test]
    fn three_columns_with_stacked_right_column() {
        // Real iTerm2 dimensions from a 3-column tab where col 3 has 3 stacked panes.
        let panes = [
            r("p0", 59, 44),
            r("p1", 60, 44),
            r("p2", 60, 13),
            r("p3", 60, 13),
            r("p4", 60, 13),
        ];
        let tree = infer(&panes).unwrap();
        assert_eq!(tree.summary(), "splits");
        // Root must be vertical: p0 on left, (p1 | (p2/p3/p4)) on right.
        let SplitNode::Split {
            vertical: true,
            first,
            second,
            ..
        } = &tree
        else {
            panic!("expected vertical root: {tree:#?}");
        };
        assert_eq!(
            **first,
            SplitNode::Leaf {
                session_id: "p0".into()
            }
        );
        let SplitNode::Split {
            vertical: true,
            first: mid,
            second: col3,
            ..
        } = second.as_ref()
        else {
            panic!("expected vertical second: {second:#?}");
        };
        assert_eq!(
            **mid,
            SplitNode::Leaf {
                session_id: "p1".into()
            }
        );
        assert_eq!(col3.summary(), "3h");
    }

    #[test]
    fn four_stacked_in_third_column() {
        let panes = [
            r("p0", 59, 44),
            r("p1", 59, 44),
            r("p2", 60, 9),
            r("p3", 60, 10),
            r("p4", 60, 10),
            r("p5", 60, 9),
        ];
        let tree = infer(&panes).unwrap();
        let SplitNode::Split {
            vertical: true, second, ..
        } = &tree
        else {
            panic!("expected vertical root: {tree:#?}");
        };
        let SplitNode::Split {
            vertical: true,
            second: col3,
            ..
        } = second.as_ref()
        else {
            panic!("expected vertical second: {second:#?}");
        };
        assert_eq!(col3.summary(), "4h");
    }

    #[test]
    fn unequal_columns_with_two_stacked_right() {
        let panes = [r("p0", 55, 44), r("p1", 63, 44), r("p2", 60, 20), r("p3", 60, 21)];
        let tree = infer(&panes).unwrap();
        let SplitNode::Split {
            vertical: true,
            bias,
            second,
            ..
        } = &tree
        else {
            panic!("expected vertical root: {tree:#?}");
        };
        assert!((*bias - 55.0 / (55.0 + 63.0 + 60.0 + 1.0)).abs() < 0.03, "bias={bias}");
        let SplitNode::Split {
            vertical: true,
            second: col3,
            ..
        } = second.as_ref()
        else {
            panic!("expected vertical second: {second:#?}");
        };
        assert_eq!(col3.summary(), "2h");
    }

    #[test]
    fn top_pane_over_two_bottom_panes() {
        let panes = [r("top", 181, 21), r("bl", 90, 20), r("br", 91, 20)];
        let tree = infer(&panes).unwrap();
        let SplitNode::Split {
            vertical: false,
            first,
            second,
            ..
        } = &tree
        else {
            panic!("expected horizontal root: {tree:#?}");
        };
        assert_eq!(
            **first,
            SplitNode::Leaf {
                session_id: "top".into()
            }
        );
        assert_eq!(second.summary(), "2v");
    }

    #[test]
    fn two_by_two_grid() {
        let panes = [r("tl", 80, 21), r("bl", 80, 20), r("tr", 100, 21), r("br", 100, 20)];
        let tree = infer(&panes).unwrap();
        let SplitNode::Split {
            vertical: true,
            first,
            second,
            ..
        } = &tree
        else {
            panic!("expected vertical root: {tree:#?}");
        };
        assert_eq!(first.summary(), "2h");
        assert_eq!(second.summary(), "2h");
    }
}
