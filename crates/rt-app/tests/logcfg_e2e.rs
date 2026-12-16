//! Headless e2e tests for the OpenPort 2.0 SD LogCfg generator tab in RtApp.

use egui::{Context, PointerButton, RawInput, Rect, Shape};
use rt_app::app::RtApp;
use rt_app::session::Session;
use rt_core::loggerdef::LoggerDef;

const MINI_DEFS: &str = r#"<logger>
  <protocols>
    <protocol id="SSM">
      <parameters>
        <parameter id="P8" name="Engine Speed">
          <address length="2">0x00000E</address>
          <conversions>
            <conversion units="rpm" expr="x/4" format="0"/>
          </conversions>
        </parameter>
        <parameter id="P2" name="Coolant Temperature">
          <address>0x000008</address>
          <conversions>
            <conversion units="F" expr="32+9*(x-40)/5" format="0"/>
            <conversion units="C" expr="x-40" format="0"/>
          </conversions>
        </parameter>
      </parameters>
      <switches>
        <switch id="S20" name="Clutch Switch" byte="0x000121" bit="7"/>
      </switches>
      <ecuparams>
        <ecuparam id="E2" name="Engine Load (Direct)*">
          <ecu id="52125A5007">
            <address length="4">0xFF6578</address>
          </ecu>
          <conversions>
            <conversion units="g/rev" expr="x" storagetype="float" format="0.00"/>
          </conversions>
        </ecuparam>
      </ecuparams>
    </protocol>
  </protocols>
</logger>"#;

fn find_text(out: &egui::FullOutput, needle: &str) -> Option<Rect> {
    for cs in &out.shapes {
        if let Shape::Text(ts) = &cs.shape {
            let txt = ts.galley.text();
            if txt == needle || txt.contains(needle) {
                return Some(Rect::from_min_size(ts.pos, ts.galley.rect.size()));
            }
        }
    }
    None
}

fn click_at(ctx: &Context, base: &RawInput, app: &mut RtApp, pt: egui::Pos2) -> egui::FullOutput {
    let mut out = egui::FullOutput::default();
    for evs in [
        vec![egui::Event::PointerMoved(pt)],
        vec![
            egui::Event::PointerMoved(pt),
            egui::Event::PointerButton {
                pos: pt,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
        ],
        vec![
            egui::Event::PointerMoved(pt),
            egui::Event::PointerButton {
                pos: pt,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ],
        vec![],
    ] {
        let mut inp = base.clone();
        inp.events = evs;
        out = ctx.run_ui(inp, |ui| app.draw_frame(ui));
        out.textures_delta.clear();
    }
    out
}

#[test]
fn sd_logcfg_tab_renders_and_generates_logcfg_on_param_click() {
    let def = LoggerDef::load_from_bytes("logger_STD_EN_v290.xml", MINI_DEFS.as_bytes()).unwrap();
    let session = Session::start(30, Some(def));
    let mut app = RtApp::new(session, "mock".into(), "logcfg".into(), "");

    let ctx = Context::default();
    let input = RawInput {
        screen_rect: Some(Rect::from_min_max(
            egui::Pos2::ZERO,
            egui::pos2(1360.0, 890.0),
        )),
        ..Default::default()
    };

    let mut out0 = ctx.run_ui(input.clone(), |ui| app.draw_frame(ui));
    out0.textures_delta.clear();
    assert!(
        find_text(&out0, "SD LogCfg").is_some(),
        "SD LogCfg tab button missing"
    );
    assert!(
        find_text(&out0, "logcfg.txt preview").is_some(),
        "preview heading missing"
    );
    let p8 = find_text(&out0, "P8 · Engine Speed").expect("P8 parameter row visible");

    // Click P8 checkbox row -> preview must include Engine_Speed(rpm)
    let _out1 = click_at(&ctx, &input, &mut app, p8.center());
    let preview = app.logcfg_preview_text();
    assert!(
        preview.contains("type = ssmcan"),
        "expected ssmcan protocol in preview:\n{preview}"
    );
    assert!(
        preview.contains("paramname = Engine_Speed(rpm)"),
        "expected Engine_Speed(rpm) in preview after clicking P8:\n{preview}"
    );
    assert!(
        preview.contains("paramid = 0xE"),
        "expected paramid = 0xE in preview:\n{preview}"
    );
    assert!(
        preview.contains("scalingrpn = x,4,/"),
        "expected RPN scaling in preview:\n{preview}"
    );
    assert!(
        preview.contains("conditionrpn = defogger_trigger,1,=="),
        "expected defogger trigger in preview:\n{preview}"
    );
}
