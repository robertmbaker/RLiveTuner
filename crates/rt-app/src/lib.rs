//! RLiveTuner — AI-first Subaru SSM logging / live-tuning suite.
//! See SPEC.md at the workspace root.

pub mod app;
mod dynamic_push_v2_ui;
mod gauge_ui;
#[cfg(test)]
mod gauge_ui_e2e;
#[cfg(test)]
mod log_compare_e2e;
mod log_compare_ui;
mod marker_timeline;
pub mod patch_cli;
#[cfg(test)]
mod push_ui_e2e;
#[cfg(test)]
mod rom_compare_e2e;
pub mod session;
mod telemetry_graph;
#[cfg(test)]
mod telemetry_ui_e2e;
pub mod theme;
mod window_placement;
