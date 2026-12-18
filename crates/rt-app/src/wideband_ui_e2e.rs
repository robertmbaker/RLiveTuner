use super::{RtApp, Session};
#[test]
fn logger_has_external_wideband_controls_without_opening_a_port() {
    let s = Session::start(30, None);
    let mut app = RtApp::new(s.clone(), "mock".into(), "logger".into(), "");
    app.logger_setup = true;
    let ctx = egui::Context::default();
    let mut found = false;
    for _ in 0..3 {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1362., 890.),
                )),
                ..Default::default()
            },
            |ui| app.draw_frame(ui),
        );
        found=out.shapes.iter().any(|x|matches!(&x.shape,egui::Shape::Text(t) if t.galley.text().contains("External wideband")));
        out.textures_delta.clear();
    }
    assert!(found);
    assert!(s.worker.wideband.current().is_none());
}
