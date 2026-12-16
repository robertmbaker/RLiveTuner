use egui::{Color32, Rect, Response, Sense, Stroke, Ui, pos2, vec2};

use crate::theme;

pub(crate) fn paint_ticks(
    ui: &Ui,
    response: &Response,
    rect: Rect,
    markers: &[(f64, &str, Color32)],
    from: f64,
    to: f64,
) {
    let pointer = response.hover_pos();
    let mut nearby = Vec::new();
    for &(time, label, color) in markers {
        if time < from || time > to {
            continue;
        }
        let frac = (time - from) / (to - from).max(1e-9);
        let x = egui::lerp(rect.left() + 2.0..=rect.right() - 2.0, frac as f32);
        ui.painter().line_segment(
            [pos2(x, rect.top() + 1.0), pos2(x, rect.bottom() - 1.0)],
            Stroke::new(2.0, color),
        );
        if pointer.is_some_and(|p| (x - p.x).abs() <= 5.0) {
            nearby.push(format!("{time:.3}s · {label}"));
        }
    }
    if !nearby.is_empty() {
        response.clone().on_hover_text_at_pointer(nearby.join("\n"));
    }
}

pub(crate) fn strip(ui: &mut Ui, markers: &[(f64, &str, Color32)], from: f64, to: f64) {
    let count = markers
        .iter()
        .filter(|(time, _, _)| (from..=to).contains(time))
        .count();
    if count == 0 {
        return;
    }
    ui.horizontal(|ui| {
        ui.label(format!("Markers: {count}"));
        let (rect, response) =
            ui.allocate_exact_size(vec2(ui.available_width().max(4.0), 16.0), Sense::hover());
        ui.painter().rect_filled(rect, 2.0, theme::BG);
        paint_ticks(ui, &response, rect, markers, from, to);
    });
}
