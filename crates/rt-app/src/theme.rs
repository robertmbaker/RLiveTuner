//! VSCode Dark+ palette (SPEC.md §8).

use egui::{Color32, Stroke, Visuals};

pub const BG: Color32 = Color32::from_rgb(0x1E, 0x1E, 0x1E);
pub const SIDE: Color32 = Color32::from_rgb(0x25, 0x25, 0x26);
pub const TABS: Color32 = Color32::from_rgb(0x33, 0x33, 0x33);
pub const ACCENT: Color32 = Color32::from_rgb(0x00, 0x7A, 0xCC);
pub const FG: Color32 = Color32::from_rgb(0xCC, 0xCC, 0xCC);
pub const MUTED: Color32 = Color32::from_rgb(0x8A, 0x8A, 0x8A);
pub const GOOD: Color32 = Color32::from_rgb(0x4E, 0xC9, 0xB0);
pub const WARN: Color32 = Color32::from_rgb(0xD7, 0xBA, 0x7D);
pub const BAD: Color32 = Color32::from_rgb(0xF4, 0x87, 0x75);

pub fn apply(ctx: &egui::Context) {
    let mut v = Visuals::dark();
    v.panel_fill = SIDE;
    v.window_fill = BG;
    v.faint_bg_color = Color32::from_rgb(0x2D, 0x2D, 0x30);
    v.extreme_bg_color = Color32::from_rgb(0x1E, 0x1E, 0x1E);
    v.override_text_color = Some(FG);
    v.hyperlink_color = Color32::from_rgb(0x37, 0x94, 0xDD);
    v.selection.bg_fill = Color32::from_rgb(0x09, 0x47, 0x70);
    v.selection.stroke = Stroke::new(1.0, ACCENT);
    v.widgets.noninteractive.bg_fill = SIDE;
    v.widgets.noninteractive.fg_stroke.color = FG;
    v.widgets.inactive.bg_fill = Color32::from_rgb(0x3C, 0x3C, 0x3C);
    v.widgets.hovered.bg_fill = Color32::from_rgb(0x3F, 0x3F, 0x46);
    v.widgets.active.bg_fill = ACCENT;
    ctx.set_visuals(v);

    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.spacing.item_spacing = egui::vec2(6.0, 4.0);
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    ctx.set_style_of(egui::Theme::Dark, style);
}
