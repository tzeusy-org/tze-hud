//! External behavior suites, retained at their original source paths.

#[macro_use]
#[path = "../common/mod.rs"]
mod common;

#[path = "../gauge_binding_rendering.rs"]
mod gauge_binding_rendering;

#[path = "../gpu_canary.rs"]
mod gpu_canary;

#[path = "../vector_and_replay.rs"]
mod vector_and_replay;

#[path = "../widget_raster_count.rs"]
mod widget_raster_count;

#[path = "../widget_transition.rs"]
mod widget_transition;

#[path = "../widget_v2_gpu.rs"]
mod widget_v2_gpu;

#[path = "../zone_rendering.rs"]
mod zone_rendering;
