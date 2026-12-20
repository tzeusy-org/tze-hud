//! Git inputs for build scripts embedding the checkout's revision.

use std::path::Path;
use std::process::Command;

pub(crate) fn git(args: &[&str]) -> Option<String> {
    // A build from a Git hook must still describe the physical checkout.
    Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
}

/// Resolve paths through Git. In linked worktrees HEAD is private while
/// branch refs live in the common Git directory. A missing path tells Cargo
/// to run the build script on every invocation.
pub(crate) fn watch(path: &str) -> bool {
    let Some(path) = git(&["rev-parse", "--git-path", path]) else {
        return false;
    };
    if !Path::new(&path).exists() {
        return false;
    }
    println!("cargo::rerun-if-changed={path}");
    true
}

pub(crate) fn watch_head() -> String {
    watch("HEAD");
    if watch("reftable") {
        // A linked checkout has a private table for HEAD (also detached)
        // and reads branch updates from its repository's shared table.
        if let Some(common) = git(&["rev-parse", "--git-common-dir"]) {
            let table = Path::new(&common).join("reftable");
            if table.is_dir() {
                println!("cargo::rerun-if-changed={}", table.display());
            }
        }
    } else if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"])
        && !watch(&branch)
    {
        // A commit on a packed branch can create its first loose ref
        // without touching packed-refs or the symbolic HEAD.
        watch("packed-refs");
        watch("refs");
    }
    git(&["rev-parse", "--verify", "HEAD"]).unwrap_or_else(|| "unknown".to_owned())
}
