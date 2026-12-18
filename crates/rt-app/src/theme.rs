//! VSCode Dark+ palette (SPEC.md §8).

use egui::{Button, Color32, RichText, Stroke, Ui, Visuals};

pub const BG: Color32 = Color32::from_rgb(0x1E, 0x1E, 0x1E);
pub const SIDE: Color32 = Color32::from_rgb(0x25, 0x25, 0x26);
pub const TABS: Color32 = Color32::from_rgb(0x33, 0x33, 0x33);
pub const ACCENT: Color32 = Color32::from_rgb(0x00, 0x7A, 0xCC);
pub const FG: Color32 = Color32::from_rgb(0xCC, 0xCC, 0xCC);
pub const MUTED: Color32 = Color32::from_rgb(0x8A, 0x8A, 0x8A);
pub const GOOD: Color32 = Color32::from_rgb(0x4E, 0xC9, 0xB0);
pub const WARN: Color32 = Color32::from_rgb(0xD7, 0xBA, 0x7D);
pub const BAD: Color32 = Color32::from_rgb(0xF4, 0x87, 0x75);

pub const BUTTON: Color32 = Color32::from_rgb(0x3C, 0x3C, 0x3C);
/// How a logged channel reaches the app (Logger tab).
pub const POLL: Color32 = Color32::from_rgb(0xA9, 0xC1, 0xD6);
pub const PUSH_20: Color32 = Color32::from_rgb(0x5F, 0xD6, 0xBD);
pub const PUSH_100: Color32 = Color32::from_rgb(0xFF, 0xB2, 0x6B);

/// The main action of a view.
pub fn primary_button(text: &str) -> Button<'_> {
    Button::new(RichText::new(text).color(Color32::WHITE)).fill(Color32::from_rgb(0x0B, 0x5C, 0x95))
}

/// The darker area beside a side list.
pub fn main_area(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let frame = egui::Frame::new()
        .fill(BG)
        .inner_margin(egui::Margin::symmetric(12, 8));
    egui::CentralPanel::default().frame(frame).show(ui, add);
}

/// A text field with a visible outline.
pub fn text_field(ui: &mut Ui, edit: egui::TextEdit<'_>) -> egui::Response {
    ui.scope(|ui| {
        ui.visuals_mut().widgets.inactive.bg_stroke =
            Stroke::new(1.0, Color32::from_rgb(0x5A, 0x5A, 0x5A));
        ui.add(edit.background_color(Color32::from_rgb(0x14, 0x14, 0x14)))
    })
    .inner
}

/// One view switch inside a tab, underlined while open. True when clicked.
pub fn view_tab(ui: &mut Ui, open: bool, text: &str) -> bool {
    let ink = if open { Color32::WHITE } else { MUTED };
    let response = ui.add(Button::new(RichText::new(text).color(ink)).frame(false));
    if open {
        ui.painter().hline(
            response.rect.x_range(),
            response.rect.bottom() + 2.0,
            Stroke::new(2.0, Color32::from_rgb(0x37, 0x94, 0xDD)),
        );
    }
    response.clicked()
}

/// A menu that stays open while its fields are used.
pub fn sticky_menu(ui: &mut Ui, text: &str, add: impl FnOnce(&mut Ui)) {
    use egui::containers::menu::{MenuButton, MenuConfig};
    let config = MenuConfig::new().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
    MenuButton::new(text).config(config).ui(ui, add);
}

/// Delete that needs a second click. `armed` holds the id being confirmed.
pub fn confirm_delete(ui: &mut Ui, armed: &mut Option<String>, id: &str, label: &str) -> bool {
    let sure = armed.as_deref() == Some(id);
    let text = if sure { "Click again to delete" } else { label };
    if !ui.button(RichText::new(text).color(BAD)).clicked() {
        return false;
    }
    *armed = (!sure).then(|| id.to_owned());
    sure
}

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
    v.widgets.inactive.bg_fill = BUTTON;
    v.widgets.hovered.bg_fill = Color32::from_rgb(0x3F, 0x3F, 0x46);
    v.widgets.active.bg_fill = ACCENT;
    ctx.set_visuals(v);

    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.spacing.item_spacing = egui::vec2(6.0, 4.0);
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    ctx.set_style_of(egui::Theme::Dark, style);
}
