//! Pointer input shared by the headless UI tests.

use egui::{Context, Event, FullOutput, PointerButton, Pos2, RawInput};
use rt_app::app::RtApp;

/// Move to `pt`, press, release and draw once more. Returns the last frame.
pub fn click_at(ctx: &Context, input: &RawInput, app: &mut RtApp, pt: Pos2) -> FullOutput {
    let moved = || Event::PointerMoved(pt);
    let button = |pressed| Event::PointerButton {
        pos: pt,
        button: PointerButton::Primary,
        pressed,
        modifiers: Default::default(),
    };
    let mut out = FullOutput::default();
    for events in [
        vec![moved()],
        vec![moved(), button(true)],
        vec![moved(), button(false)],
        vec![moved()],
    ] {
        let mut input = input.clone();
        input.events = events;
        out = ctx.run_ui(input, |ui| app.draw_frame(ui));
        out.textures_delta.clear();
    }
    out
}
