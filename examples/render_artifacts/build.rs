//! Record the source the render-scene binary was compiled from, so its
//! manifest can tell a fresh build from a stale binary in a shared target.

#[path = "../../tools/cargo_revision.rs"]
mod cargo_revision;

/// Everything the rendered pixels compile from: the crates, the files they
/// embed (themes, widget bundles, fonts), dependency versions, and this
/// example. Relative to this package.
const SOURCES: &[&str] = &[
    "../../crates",
    "../../assets",
    "../../app/tze_hud_app/config/production.toml",
    "../../tools/cargo_revision.rs",
    "../../Cargo.toml",
    "../../Cargo.lock",
    ".",
];

fn main() {
    // Any rendering source change re-runs this script (cargo scans these
    // directories recursively), as do commits and checkouts. Paths come from
    // git so linked worktrees, whose `.git` is a file, are tracked too.
    for path in SOURCES {
        println!("cargo::rerun-if-changed={path}");
    }
    cargo_revision::watch("index");
    let head = cargo_revision::watch_head();
    // Uncommitted edits to the rendering sources at build time.
    let mut status = vec!["status", "--porcelain", "--"];
    status.extend(SOURCES);
    let dirty = cargo_revision::git(&status)
        .map_or("unknown", |s| if s.is_empty() { "false" } else { "true" });
    println!("cargo::rustc-env=RENDER_SCENE_BUILD_HEAD={head}");
    println!("cargo::rustc-env=RENDER_SCENE_BUILD_DIRTY={dirty}");
}
