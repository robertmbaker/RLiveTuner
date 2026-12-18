//! Read-only orthographic view of the current map snapshot.
use super::map_grid_ui::{Grid, heat_tint};
use super::theme;
use egui::{Align2, Color32, FontId, Mesh, Pos2, Sense, Stroke, Ui, vec2};

pub(super) struct View {
    pub enabled: bool,
    yaw: f32,
    pitch: f32,
    zoom: f32,
}

impl Default for View {
    fn default() -> Self {
        Self {
            enabled: false,
            yaw: -0.65,
            pitch: 0.56,
            zoom: 1.0,
        }
    }
}

fn tick(labels: &[String], i: usize) -> String {
    labels
        .get(i)
        .filter(|s| !s.is_empty() && *s != "—")
        .cloned()
        .unwrap_or_else(|| format!("#{i}"))
}

fn level(value: f64, min: f64, max: f64) -> f32 {
    if min == max {
        return 0.5;
    }
    let span = max - min;
    if span.is_finite() {
        ((value - min) / span) as f32
    } else {
        ((value * 0.5 - min * 0.5) / (max * 0.5 - min * 0.5)) as f32
    }
}

impl View {
    pub fn controls(&mut self, ui: &mut Ui, g: &Grid) {
        ui.horizontal_wrapped(|ui| {
            if ui.button("Reset view").clicked() {
                *self = Self {
                    enabled: true,
                    ..Self::default()
                };
            }
            ui.label(format!("{:.0}%", self.zoom * 100.0));
            ui.colored_label(
                theme::MUTED,
                "Drag to rotate · Scroll to zoom · Hover a point to inspect",
            );
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(format!(
                "X  {}   {} → {}",
                g.x_label,
                tick(&g.x_txt, 0),
                tick(&g.x_txt, g.sizex - 1)
            ));
            ui.separator();
            ui.label(format!(
                "Y  {}   {} → {}",
                g.y_label,
                tick(&g.y_txt, 0),
                tick(&g.y_txt, g.sizey - 1)
            ));
            if g.heat_min.is_finite() {
                ui.separator();
                let label = |value| {
                    let index = g.cell_eng.iter().position(|&v| v == value).unwrap();
                    &g.cell_txt[index]
                };
                ui.label(label(g.heat_min));
                let (r, _) = ui.allocate_exact_size(vec2(76., 10.), Sense::hover());
                for i in 0..76 {
                    let x = r.left() + i as f32;
                    ui.painter().line_segment(
                        [egui::pos2(x, r.top()), egui::pos2(x, r.bottom())],
                        Stroke::new(
                            1.,
                            heat_tint(if g.heat_min == g.heat_max {
                                0.5
                            } else {
                                i as f64 / 75.
                            }),
                        ),
                    );
                }
                ui.label(format!("{} {}", label(g.heat_max), g.units));
            }
        });
    }

    pub fn draw(&mut self, ui: &mut Ui, g: &Grid) {
        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::drag());
        let p = ui.painter_at(rect);
        p.rect_filled(rect, 4., theme::BG);
        if !g.heat_min.is_finite() {
            p.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "No finite values to plot",
                FontId::default(),
                theme::FG,
            );
            return;
        }
        let drag = response.drag_delta();
        self.yaw += drag.x * 0.01;
        self.pitch = (self.pitch + drag.y * 0.01).clamp(0.08, 1.54);
        if response.hovered() {
            let factor = ui.input(|i| (i.smooth_scroll_delta().y * 0.003).exp() * i.zoom_delta());
            self.zoom = (self.zoom * factor).clamp(0.4, 4.);
        }
        let (s, c) = self.yaw.sin_cos();
        let (sin, cos) = self.pitch.sin_cos();
        let extent = s.abs() + c.abs();
        let scale = ((rect.width() - 60.) / extent)
            .min((rect.height() - 50.) / (extent * sin + 0.6 * cos))
            .max(1.)
            * self.zoom;
        let project = |x: f32, y: f32, z: f32| {
            let (x, y) = (x - 0.5, y - 0.5);
            rect.center()
                + scale * vec2(c * x - s * y, (s * x + c * y) * sin - (z - 0.5) * 0.6 * cos)
        };
        let (w, h) = (g.sizex, g.sizey);
        let base = |x: usize, y: usize, z| {
            project(x as f32 / (w - 1) as f32, y as f32 / (h - 1) as f32, z)
        };
        let origin = base(0, 0, 0.);
        let x_end = base(w - 1, 0, 0.);
        let y_end = base(0, h - 1, 0.);
        for end in [x_end, y_end, base(0, 0, 1.)] {
            p.line_segment([origin, end], Stroke::new(1.5, theme::FG));
        }
        let points: Vec<Option<(Pos2, Color32)>> = g
            .cell_eng
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                v.is_finite().then(|| {
                    let z = level(v, g.heat_min, g.heat_max);
                    (base(i % w, i / w, z), heat_tint(z as f64))
                })
            })
            .collect();
        let pointer = response.hover_pos();
        let mut nearest = None;
        let mut distance = 12.0_f32.powi(2);
        // Traverse both horizontal axes far to near. With an orthographic
        // camera each ray crosses the grid in this order regardless of Z.
        let ordered = |i: usize, n: usize, dir: f32| if dir >= 0. { i } else { n - 1 - i };
        for row in 0..h {
            let y = ordered(row, h, c);
            for col in 0..w {
                let x = ordered(col, w, s);
                let i = y * w + x;
                if row > 0 && col > 0 {
                    let prev_x = ordered(col - 1, w, s);
                    let prev_y = ordered(row - 1, h, c);
                    let ids = [prev_y * w + prev_x, prev_y * w + x, i, y * w + prev_x];
                    let mut mesh = Mesh::default();
                    for id in ids {
                        if let Some((pos, color)) = points[id] {
                            mesh.colored_vertex(pos, color);
                        }
                    }
                    if mesh.vertices.len() >= 3 {
                        // Keep the same diagonal in table coordinates as the camera rotates.
                        if mesh.vertices.len() == 3 {
                            mesh.add_triangle(0, 1, 2);
                        } else if (s >= 0.) == (c >= 0.) {
                            mesh.add_triangle(0, 1, 2);
                            mesh.add_triangle(0, 2, 3);
                        } else {
                            mesh.add_triangle(0, 1, 3);
                            mesh.add_triangle(1, 2, 3);
                        }
                        p.add(mesh);
                    }
                    for k in 0..4 {
                        if let (Some((a, _)), Some((b, _))) =
                            (points[ids[k]], points[ids[(k + 1) % 4]])
                        {
                            p.line_segment([a, b], Stroke::new(1., Color32::from_black_alpha(135)));
                        }
                    }
                }
                if let Some((pos, color)) = points[i] {
                    p.circle_filled(pos, 2., color);
                    if let Some(mouse) = pointer {
                        let d = mouse.distance_sq(pos);
                        if d <= distance {
                            distance = d;
                            nearest = Some((i, pos));
                        }
                    }
                }
            }
        }
        for (end, label) in [(x_end, "X"), (y_end, "Y")] {
            let pos = end + (end - origin).normalized() * 14.;
            p.text(
                pos,
                Align2::CENTER_CENTER,
                label,
                FontId::proportional(15.),
                Color32::WHITE,
            );
        }
        if let Some((i, pos)) = nearest {
            p.circle_stroke(pos, 5., Stroke::new(3., Color32::BLACK));
            p.circle_stroke(pos, 5., Stroke::new(1.5, Color32::WHITE));
            response.on_hover_ui(|ui| {
                ui.strong(format!("{} {}", g.cell_txt[i], g.units));
                ui.label(format!("{}  {}", g.x_label, tick(&g.x_txt, i % w)));
                ui.label(format!("{}  {}", g.y_label, tick(&g.y_txt, i / w)));
            });
        }
    }
}
