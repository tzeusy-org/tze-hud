//! Advisory public metadata only. The updater independently verifies every install.
use serde_json::Value;
use std::time::Duration;
use tokio::sync::watch;

const INTERVAL: Duration = Duration::from_secs(6 * 3600);
const RELEASE: &str = "releases/tags/dev";

#[cfg(windows)]
pub(super) fn start(
    rt: &tokio::runtime::Handle,
    gate: Option<tze_hud_runtime::operator::handoff::BindGate>,
) {
    use tze_hud_runtime::operator::{
        status::DEV_LAG,
        update::{DEFAULT_RELEASES_URL, UpdateConfig},
    };
    let running = env!("TZE_HUD_GIT_SHA_FULL");
    let config = UpdateConfig::from_env();
    if config.base_url != DEFAULT_RELEASES_URL || !valid_sha(running) {
        return;
    }
    let curl = config.curl;
    rt.spawn(async move {
        if let Some(gate) = gate
            && !gate.wait().await
        {
            return;
        }
        monitor(&DEV_LAG, || newer(running, |path| get(&curl, path))).await;
    });
}

async fn monitor<F: Future<Output = Option<bool>>>(
    signal: &watch::Sender<bool>,
    mut sample: impl FnMut() -> F,
) {
    let mut previous = false;
    loop {
        let ahead = tokio::time::timeout(Duration::from_secs(20), sample())
            .await
            .ok()
            .flatten()
            .unwrap_or(false);
        let lag = previous && ahead;
        if *signal.borrow() != lag {
            signal.send_replace(lag);
        }
        previous = ahead;
        // Measure from completion. Suspend or slow requests cannot cause catch-up bursts.
        tokio::time::sleep(INTERVAL).await;
    }
}

#[cfg(windows)]
async fn get(curl: &std::path::Path, path: String) -> Option<Value> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    const MAX: usize = 128 * 1024;
    let mut child = tokio::process::Command::new(curl)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .args([
            "-q",
            "-fs",
            "--noproxy",
            "*",
            "--proto",
            "=https",
            "--max-time",
            "5",
            "--user-agent",
            "tze-hud-dev",
            "--max-filesize",
        ])
        .arg(MAX.to_string())
        .arg(format!(
            "https://api.github.com/repos/tzeusy-org/tze-hud/{path}"
        ))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut body = Vec::new();
    child
        .stdout
        .take()?
        .take(MAX as u64 + 1)
        .read_to_end(&mut body)
        .await
        .ok()?;
    if body.len() > MAX || !child.wait().await.ok()?.success() {
        return None;
    }
    serde_json::from_slice(&body).ok()
}

fn valid_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[derive(PartialEq)]
struct Release {
    id: u64,
    target: String,
    assets: [u64; 2],
}

fn release(data: Value) -> Option<Release> {
    let target = data["target_commitish"].as_str()?;
    if !valid_sha(target)
        || data["draft"] != false
        || data["tag_name"] != "dev"
        || data["published_at"].as_str()?.is_empty()
    {
        return None;
    }
    let asset = |name: &str| {
        let mut matches = data["assets"]
            .as_array()?
            .iter()
            .filter(|a| a["name"] == name);
        let a = matches.next()?;
        if matches.next().is_some() || a["state"] != "uploaded" || a["size"].as_u64()? == 0 {
            return None;
        }
        a["id"].as_u64().filter(|id| *id != 0)
    };
    let assets = [asset("tze_hud.exe")?, asset("tze_hud.exe.minisig")?];
    (assets[0] != assets[1]).then_some(Release {
        id: data["id"].as_u64().filter(|id| *id != 0)?,
        target: target.into(),
        assets,
    })
}

async fn newer<F: Future<Output = Option<Value>>>(
    running: &str,
    mut get: impl FnMut(String) -> F,
) -> Option<bool> {
    let first = release(get(RELEASE.into()).await?)?;
    if first.target == running {
        return Some(false);
    }
    // windows.yml recreates the lightweight tag and release on each publish.
    let tag = get("git/ref/tags/dev".into()).await?;
    if tag["object"]["type"] != "commit" || tag["object"]["sha"] != first.target {
        return None;
    }
    // Skip page one's potentially large file diff. Only ancestry matters.
    let cmp = get(format!(
        "compare/{running}...{}?per_page=1&page=2",
        first.target
    ))
    .await?;
    if cmp["status"] != "ahead"
        || cmp["base_commit"]["sha"] != running
        || cmp["merge_base_commit"]["sha"] != running
        || cmp["behind_by"] != 0
        || cmp["ahead_by"].as_u64()? == 0
    {
        return Some(false);
    }
    (first == release(get(RELEASE.into()).await?)?).then_some(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn responses(target: &str) -> [Value; 4] {
        let published = json!({"id":1,"tag_name":"dev","draft":false,"published_at":"2026-12-14","target_commitish":target,
            "assets":[{"name":"tze_hud.exe","id":2,"size":100,"state":"uploaded"},
                      {"name":"tze_hud.exe.minisig","id":3,"size":20,"state":"uploaded"}]});
        let tag = json!({"object":{"type":"commit","sha":target}});
        let compare = json!({"status":"ahead","ahead_by":2,"behind_by":0,
            "base_commit":{"sha":BASE},"merge_base_commit":{"sha":BASE}});
        [published.clone(), tag, compare, published]
    }

    async fn check(data: [Value; 4]) -> Option<bool> {
        let mut replies = data.into_iter();
        newer(BASE, |_| std::future::ready(replies.next())).await
    }

    #[tokio::test]
    async fn requires_a_consistent_published_descendant() {
        let data = responses(&"b".repeat(40));
        assert_eq!(check(data.clone()).await, Some(true));
        assert_eq!(check(responses(BASE)).await, Some(false));
        for (index, path, value) in [
            (0, "/assets/1/id", json!(2)),
            (0, "/draft", json!(true)),
            (0, "/assets/1/state", json!("new")),
            (0, "/target_commitish", json!("main")),
            (1, "/object/sha", json!(BASE)),
            (2, "/status", json!("behind")),
            (2, "/status", json!("diverged")),
            (2, "/merge_base_commit/sha", Value::Null),
            (3, "/id", json!(4)),
            (3, "/assets/0/id", json!(5)),
        ] {
            let mut invalid = data.clone();
            *invalid[index].pointer_mut(path).unwrap() = value;
            assert_ne!(check(invalid).await, Some(true), "{path}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn rolling_targets_timeout_and_no_catch_up() {
        let signal = watch::Sender::new(false);
        let count = std::cell::Cell::new(0);
        let worker = monitor(&signal, || {
            let next = ['b', 'c', '?', 'd', 'e', 'a'][count.get()];
            count.set(count.get() + 1);
            async move {
                if next == '?' {
                    std::future::pending::<()>().await;
                }
                check(responses(&next.to_string().repeat(40))).await
            }
        });
        tokio::pin!(worker);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for (seconds, samples, expected) in [
            (0, 1, false),
            (21599, 1, false),
            (1, 2, true),
            (86400, 3, true),
            (19, 3, true),
            (1, 3, false),
            (21599, 3, false),
            (1, 4, false),
            (21600, 5, true),
            (21600, 6, false),
        ] {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            assert!(worker.as_mut().poll(&mut cx).is_pending());
            assert_eq!((count.get(), *signal.borrow()), (samples, expected));
        }
    }
}
