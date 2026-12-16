use egui::{Context, Pos2, Rect, Vec2, ViewportCommand};

// eframe reports monitor size but not the origin. Windows monitor coordinates
// are physical pixels and may be negative on a multi-display desktop.
#[cfg(windows)]
fn work_area(ctx: &Context, outer: Rect) -> Option<Rect> {
    use windows_sys::Win32::{
        Foundation::RECT,
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect},
    };
    let scale = ctx.pixels_per_point();
    let rect = RECT {
        left: (outer.left() * scale).round() as i32,
        right: (outer.right() * scale).round() as i32,
        top: (outer.top() * scale).round() as i32,
        bottom: (outer.bottom() * scale).round() as i32,
    };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: both structs live through these synchronous calls; cbSize
    // specifies the exact allocation provided to GetMonitorInfoW.
    unsafe {
        let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() || GetMonitorInfoW(monitor, &mut info) == 0 {
            return None;
        }
    }
    let r = info.rcWork;
    Some(Rect::from_min_max(
        Pos2::new(r.left as f32, r.top as f32) / scale,
        Pos2::new(r.right as f32, r.bottom as f32) / scale,
    ))
}

#[cfg(not(windows))]
fn work_area(ctx: &Context, _: Rect) -> Option<Rect> {
    ctx.input(|i| {
        i.viewport()
            .monitor_size
            .map(|size| Rect::from_min_size(Pos2::ZERO, size))
    })
}

fn centered(work: Rect, size: Vec2) -> Pos2 {
    (work.center() - size * 0.5).max(work.min)
}

// InnerSize excludes the title bar and borders. Reserve those as well as
// the taskbar so even a tall scrolling grid can be centered on screen.
fn inner_limit(ctx: &Context, outer: Rect, work: Rect) -> Vec2 {
    let chrome = ctx
        .input(|i| i.viewport().inner_rect)
        .map_or(Vec2::ZERO, |inner| {
            (outer.size() - inner.size()).max(Vec2::ZERO)
        });
    (work.size() - chrome).max(Vec2::splat(1.0))
}

pub(crate) fn available_inner(ctx: &Context) -> Vec2 {
    if let Some(outer) = ctx.input(|i| i.viewport().outer_rect)
        && let Some(work) = work_area(ctx, outer)
    {
        return inner_limit(ctx, outer, work);
    }
    ctx.input(|i| i.viewport().monitor_size)
        .unwrap_or(egui::vec2(1920., 1080.))
}

pub(crate) fn initial_position(ctx: &Context, size: Vec2) -> Option<Pos2> {
    let outer = ctx.input(|i| i.viewport().outer_rect)?;
    Some(centered(work_area(ctx, outer)?, size))
}

/// Center the decorated window as its initial geometry settles. Never
/// reposition on ordinary repaints or snap a manually moved window back.
#[derive(Default)]
pub(crate) struct Placement {
    last_size: Option<Vec2>,
    stable_frames: u8,
}

impl Placement {
    pub(crate) fn on_open(&mut self, ctx: &Context) {
        if self.stable_frames >= 3 {
            return;
        }
        if ctx.input(|i| {
            let v = i.viewport();
            v.maximized == Some(true) || v.fullscreen == Some(true) || v.minimized == Some(true)
        }) {
            self.stable_frames = 3;
            return;
        }
        let Some(outer) = ctx.input(|i| i.viewport().outer_rect) else {
            return;
        };
        if !outer.is_positive() {
            return;
        }
        if self.last_size == Some(outer.size()) {
            self.stable_frames += 1;
        } else if let Some(work) = work_area(ctx, outer) {
            if !work.is_positive() {
                return;
            }
            if ctx.viewport_id() == egui::ViewportId::ROOT
                && (outer.width() > work.width() || outer.height() > work.height())
                && let Some(inner) = ctx.input(|i| i.viewport().inner_rect)
            {
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(
                    inner.size().min(inner_limit(ctx, outer, work)),
                ));
            }
            self.last_size = Some(outer.size());
            self.stable_frames = 0;
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(centered(work, outer.size())));
        }
        ctx.request_repaint();
    }
}

#[test]
fn center_uses_offset_work_area_and_keeps_oversized_title_bar_visible() {
    let work = Rect::from_min_max(egui::pos2(-1920., -120.), egui::pos2(0., 920.));
    assert_eq!(
        centered(work, egui::vec2(800., 600.)),
        egui::pos2(-1360., 100.)
    );
    assert_eq!(centered(work, egui::vec2(2000., 1200.)), work.min);
}
