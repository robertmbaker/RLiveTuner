//! Cell-grid operations applied over a selected rectangle of a map.
//!
//! Pure math on engineering values: the caller decodes raw cells to eng
//! values, applies [`apply`], then re-encodes through the table's
//! `to_byte` conversion. NaN cells (undecodable) are skipped, never
//! written as garbage.

/// Inclusive cell rectangle (normalized with `norm`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
}

impl Rect {
    pub fn norm(a: (usize, usize), b: (usize, usize)) -> Rect {
        Rect {
            x0: a.1.min(b.1),
            y0: a.0.min(b.0),
            x1: a.1.max(b.1),
            y1: a.0.max(b.0),
        }
    }
    pub fn clamp(self, sx: usize, sy: usize) -> Rect {
        Rect {
            x0: self.x0.min(sx.saturating_sub(1)),
            y0: self.y0.min(sy.saturating_sub(1)),
            x1: self.x1.min(sx.saturating_sub(1)),
            y1: self.y1.min(sy.saturating_sub(1)),
        }
    }
    pub fn cells(self) -> usize {
        (self.x1 - self.x0 + 1) * (self.y1 - self.y0 + 1)
    }
}

/// The value operations the editor toolbar exposes. (Increment/decrement
/// raw and revert act on raw bytes and are handled by the caller.)
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Op {
    /// replace each selected cell with `arg`
    Set,
    /// add `arg` to each selected cell
    Add,
    /// multiply each selected cell by `arg`
    Multiply,
    /// fill selected cells by linear interpolation between the nearest
    /// outside-neighbour values on each row
    InterpH,
    /// same along columns
    InterpV,
    /// fill selected cells in 2D: single cell -> mean of the finite
    /// orthogonal neighbours; area selection -> bilinear from the four
    /// outside corner neighbours of the box (edges clamp)
    Interp2D,
}

/// Compute new engineering values for every cell in `r`.
/// Returns (row-major cell index, new value) pairs. Cells whose result
/// is not finite (NaN neighbors, full-row interpolation with no
/// boundary) are omitted.
pub fn apply(op: Op, arg: f64, eng: &[f64], sx: usize, sy: usize, r: Rect) -> Vec<(usize, f64)> {
    let r = r.clamp(sx, sy);
    let at = |x: usize, y: usize| -> f64 { eng[y * sx + x] };
    let mut out = Vec::with_capacity(r.cells());
    match op {
        Op::Set | Op::Add | Op::Multiply => {
            for y in r.y0..=r.y1 {
                for x in r.x0..=r.x1 {
                    let v = match op {
                        Op::Set => arg,
                        Op::Add => at(x, y) + arg,
                        _ => at(x, y) * arg,
                    };
                    if v.is_finite() {
                        out.push((y * sx + x, v));
                    }
                }
            }
        }
        Op::InterpH => {
            for y in r.y0..=r.y1 {
                let lx = if r.x0 > 0 { Some(r.x0 - 1) } else { None };
                let rx = if r.x1 + 1 < sx { Some(r.x1 + 1) } else { None };
                let (lv, rv) = (lx.map(|i| at(i, y)), rx.map(|i| at(i, y)));
                for x in r.x0..=r.x1 {
                    let v = match (lv, rv) {
                        (Some(l), Some(rg)) => {
                            let t = (x - lx.unwrap()) as f64 / (rx.unwrap() - lx.unwrap()) as f64;
                            l + (rg - l) * t
                        }
                        (Some(l), None) | (None, Some(l)) => l,
                        _ => f64::NAN, // whole row selected: nothing to interpolate from
                    };
                    if v.is_finite() {
                        out.push((y * sx + x, v));
                    }
                }
            }
        }
        Op::InterpV => {
            for x in r.x0..=r.x1 {
                let ty = if r.y0 > 0 { Some(r.y0 - 1) } else { None };
                let by = if r.y1 + 1 < sy { Some(r.y1 + 1) } else { None };
                let (tv, bv) = (ty.map(|i| at(x, i)), by.map(|i| at(x, i)));
                for y in r.y0..=r.y1 {
                    let v = match (tv, bv) {
                        (Some(a), Some(b)) => {
                            let w = (y - ty.unwrap()) as f64 / (by.unwrap() - ty.unwrap()) as f64;
                            a + (b - a) * w
                        }
                        (Some(t), None) | (None, Some(t)) => t,
                        _ => f64::NAN,
                    };
                    if v.is_finite() {
                        out.push((y * sx + x, v));
                    }
                }
            }
        }
        Op::Interp2D => {
            if r.cells() == 1 {
                // single cell: mean of the finite orthogonal neighbours
                // (the classic hole-fill; corners would miss a clean
                // ring of neighbours and pull toward the diagonals)
                let (x, y) = (r.x0, r.y0);
                let ns = [
                    if x > 0 { Some(at(x - 1, y)) } else { None },
                    if x + 1 < sx { Some(at(x + 1, y)) } else { None },
                    if y > 0 { Some(at(x, y - 1)) } else { None },
                    if y + 1 < sy { Some(at(x, y + 1)) } else { None },
                ];
                let vals: Vec<f64> = ns.into_iter().flatten().filter(|v| v.is_finite()).collect();
                if !vals.is_empty() {
                    out.push((y * sx + x, vals.iter().sum::<f64>() / vals.len() as f64));
                }
            } else {
                // area selection: bilinear from the four clamped outside
                // corner neighbours of the selection box
                let lx = if r.x0 > 0 { r.x0 - 1 } else { r.x0 };
                let rx = if r.x1 + 1 < sx { r.x1 + 1 } else { r.x1 };
                let ty = if r.y0 > 0 { r.y0 - 1 } else { r.y0 };
                let by = if r.y1 + 1 < sy { r.y1 + 1 } else { r.y1 };
                let (tl, tr, bl, br) = (at(lx, ty), at(rx, ty), at(lx, by), at(rx, by));
                let wx = |x: usize| -> f64 {
                    if rx == lx {
                        0.5
                    } else {
                        (x - lx) as f64 / (rx - lx) as f64
                    }
                };
                let wy = |y: usize| -> f64 {
                    if by == ty {
                        0.5
                    } else {
                        (y - ty) as f64 / (by - ty) as f64
                    }
                };
                for y in r.y0..=r.y1 {
                    for x in r.x0..=r.x1 {
                        let (fx, fy) = (wx(x), wy(y));
                        let top = tl + (tr - tl) * fx;
                        let bot = bl + (br - bl) * fx;
                        let v = top + (bot - top) * fy;
                        if v.is_finite() {
                            out.push((y * sx + x, v));
                        }
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g<const N: usize>(v: [f64; N]) -> Vec<f64> {
        v.to_vec()
    }

    #[test]
    fn set_add_multiply() {
        let e = g([1.0, 2.0, 3.0, 4.0]);
        let r = Rect {
            x0: 0,
            y0: 0,
            x1: 1,
            y1: 0,
        };
        assert_eq!(apply(Op::Set, 9.0, &e, 2, 2, r), vec![(0, 9.0), (1, 9.0)]);
        assert_eq!(apply(Op::Add, 0.5, &e, 2, 2, r), vec![(0, 1.5), (1, 2.5)]);
        assert_eq!(
            apply(Op::Multiply, 2.0, &e, 2, 2, r),
            vec![(0, 2.0), (1, 4.0)]
        );
    }

    #[test]
    fn interp_single_cell_mid_neighbours() {
        // 1x1 selection between known horizontal neighbours 0 and 10:
        // the cell itself sits between them -> midpoint
        let e = g([0.0, f64::NAN, 10.0]);
        let out = apply(
            Op::InterpH,
            0.0,
            &e,
            3,
            1,
            Rect {
                x0: 1,
                y0: 0,
                x1: 1,
                y1: 0,
            },
        );
        assert_eq!(out, vec![(1, 5.0)]);
    }

    #[test]
    fn interp_h_fills_span() {
        // row: 0 _ _ _ 12 ; select the 3 middle cells
        let e = g([0.0, f64::NAN, f64::NAN, f64::NAN, 12.0]);
        let out = apply(
            Op::InterpH,
            0.0,
            &e,
            5,
            1,
            Rect {
                x0: 1,
                y0: 0,
                x1: 3,
                y1: 0,
            },
        );
        assert_eq!(out, vec![(1, 3.0), (2, 6.0), (3, 9.0)]);
    }

    #[test]
    fn interp_v_fills_span() {
        // 4x1 column: 0 _ _ 6
        let e = g([0.0, f64::NAN, f64::NAN, 6.0]);
        let out = apply(
            Op::InterpV,
            0.0,
            &e,
            1,
            4,
            Rect {
                x0: 0,
                y0: 1,
                x1: 0,
                y1: 2,
            },
        );
        assert_eq!(out, vec![(1, 2.0), (2, 4.0)]);
    }

    #[test]
    fn interp_one_side_only_extrapolates_constant() {
        // selection touches the left edge: only a right neighbour exists
        let e = g([f64::NAN, f64::NAN, 8.0]);
        let out = apply(
            Op::InterpH,
            0.0,
            &e,
            3,
            1,
            Rect {
                x0: 0,
                y0: 0,
                x1: 1,
                y1: 0,
            },
        );
        assert_eq!(out, vec![(0, 8.0), (1, 8.0)]);
    }

    #[test]
    fn interp_whole_row_skipped() {
        let e = g([1.0, 2.0, 3.0]);
        let out = apply(
            Op::InterpH,
            0.0,
            &e,
            3,
            1,
            Rect {
                x0: 0,
                y0: 0,
                x1: 2,
                y1: 0,
            },
        );
        assert!(out.is_empty(), "no boundary to interpolate from");
    }

    #[test]
    fn interp2d_bilinear_from_corners() {
        // 3x3, select the center cell: corners are the 4 direct neighbors
        // 0 10 0 / 10 c 10 / 0 10 0  -> center = 10
        let e = g([0.0, 10.0, 0.0, 10.0, f64::NAN, 10.0, 0.0, 10.0, 0.0]);
        let out = apply(
            Op::Interp2D,
            0.0,
            &e,
            3,
            3,
            Rect {
                x0: 1,
                y0: 1,
                x1: 1,
                y1: 1,
            },
        );
        assert_eq!(out, vec![(4, 10.0)]);
    }

    #[test]
    fn interp2d_rect_gradient() {
        // 4x4: left column 0, right column 12; fill the two center columns of row 0
        let mut e = vec![0.0; 16];
        for y in 0..4 {
            e[y * 4 + 0] = 0.0;
            e[y * 4 + 3] = 12.0;
        }
        e[0 * 4 + 1] = f64::NAN;
        e[0 * 4 + 2] = f64::NAN;
        let out = apply(
            Op::Interp2D,
            0.0,
            &e,
            4,
            4,
            Rect {
                x0: 1,
                y0: 0,
                x1: 2,
                y1: 0,
            },
        );
        // wy = 0.5 (ty==by==0, single selected row) and corners top==bottom
        // so values interpolate linearly between x=0 (0) and x=3 (12)
        let got: Vec<f64> = out.iter().map(|(_, v)| *v).collect();
        assert!(
            (got[0] - 4.0).abs() < 1e-9 && (got[1] - 8.0).abs() < 1e-9,
            "{got:?}"
        );
    }

    #[test]
    fn rect_norm_and_clamp() {
        let r = Rect::norm((3, 5), (1, 2));
        assert_eq!(
            r,
            Rect {
                x0: 2,
                y0: 1,
                x1: 5,
                y1: 3
            }
        );
        assert_eq!(
            r.clamp(3, 2),
            Rect {
                x0: 2,
                y0: 1,
                x1: 2,
                y1: 1
            }
        );
    }
}
