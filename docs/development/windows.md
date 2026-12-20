# Developing on Windows

Build and run the overlay natively on Windows. For Linux-hosted development
see [WSL2](wsl.md). For a released binary see [Windows installation](../operations/windows-install.md).

The local hermetic gate ([`tools/gate`](../../tools/gate), run via `just gate` and
`just land`) supplies the authoritative merge checks, including Clippy for the
`windows-gnu` target. Native Windows builds (`cargo build --bin tze_hud`), boot
smoke, and install smoke run on Windows hosts as depth-lane checks.
See [architecture](../architecture.md) for component ownership,
[engineering principles](../engineering/principles.md) for the landing workflow, and
[scope](../scope.md) for the current project boundaries.

## One-time setup

Install these and make sure each one is on `PATH`:

| Tool | Why | Notes |
|---|---|---|
| Visual Studio Build Tools, "Desktop development with C++" | MSVC linker, plus `rc.exe` from the Windows SDK | `app/tze_hud_app/build.rs` embeds the DPI manifest with `embed-resource`, which needs the SDK resource compiler |
| rustup | Toolchain | `rust-toolchain.toml` pins 1.88 with rustfmt and clippy. The default host triple must be `x86_64-pc-windows-msvc` |
| Git for Windows | Git, plus `sh`, `bash`, `env` and `cygpath` for `just` recipes and git hooks | See [Git settings](#git-settings); Bash shebang recipes use their declared interpreter |
| `just` | `just ci` and other recipes | `winget install Casey.Just` |
| `cargo-nextest` 0.9.114 | Required by `just test` | `cargo install --locked --version 0.9.114 cargo-nextest`; verify `cargo nextest --version` |
| Python 3 | `scripts/ci/*.py`, skill scripts | See [`python3`](#python3) |
| `gh` | PRs, releases | |
| Tailscale | Reaching the Beads Dolt server | See [Beads](#beads) |
| `bd` | Issue tracking | |

Protocol generation uses Cargo's pinned `protoc-bin-vendored =3.2.0` (protoc
31.1), selecting the native build-host binary explicitly. It does not use a
system `protoc` or `PROTOC` override. Linux-to-Windows cross-builds select the
Linux tool; native Windows builds select the bundled executable. Unsupported
hosts fail without falling back.

### Git settings

Set these before cloning, or the clone will contain broken files:

```powershell
git config --global core.autocrlf false   # shell scripts with CRLF fail under sh ("$'\r': command not found")
git config --global core.longpaths true   # deep .worktrees\...\target\... paths pass 260 chars
```

The repo has no `.gitattributes`, so line endings depend entirely on
`core.autocrlf`.

`.codex/skills` is a symlink to `../.claude/skills`, and it is the only tracked
symlink. Git checks it out as a symlink only when Windows Developer Mode is on
and `core.symlinks=true` is set. Otherwise it becomes a one-line text file.
That only matters to Codex, and `.claude/skills` is the canonical tree. Don't
commit a change that turns it into a regular file.

Also enable Win32 long paths, which needs admin:

```powershell
New-ItemProperty -Path HKLM:\SYSTEM\CurrentControlSet\Control\FileSystem -Name LongPathsEnabled -Value 1 -PropertyType DWORD -Force
```

### `python3`

The `justfile` and several scripts call `python3`. The python.org installer
provides `python` and `py`, but not `python3`. On a clean machine, `python3`
resolves to the Microsoft Store "App execution alias" stub, which opens the
Store or exits without doing anything. Fix it one of these ways:

- Turn off the `python3.exe` alias (Settings → Apps → Advanced app settings →
  App execution aliases), then make a real `python3` available. For example,
  copy `python.exe` to `python3.exe` in the install directory.
- Or install Python with `winget install Python.Python.3.12`, then check that
  `python3 --version` prints a version.

For `just test-python`, run `pip install -r scripts/requirements-dev.txt`.

### Build speed

Windows Defender real-time scanning slows `cargo` builds a lot. Put the
checkout, or at least `target\` and `%USERPROFILE%\.cargo`, on a Dev Drive.
Alternatively, add Defender exclusions for those paths.

## Building and running the HUD

```powershell
cargo build --profile release-dev -p tze_hud_app --bin tze_hud
```

Non-docs PR/main builds and manual Windows builds use `release-dev`: optimized
code with thin LTO and 16 codegen units. Version tags keep `--release` with
full LTO and one codegen unit; `perf-budget.yml` also keeps `--release`.
The Linux timing assertions in `perf-budget.yml` keep the default test profile.
`.cargo/config.toml` links the CRT statically for `x86_64-pc-windows-msvc`,
so the exe needs no VC++ redistributable. A debug build
(`cargo build -p tze_hud_app --bin tze_hud`) is fine for iteration.

### Always pass arguments to a dev build

A bare launch, with no arguments and from outside the install directory,
installs the exe for the current user. It then registers autostart and
relaunches the installed copy (see
[`windows-install.md`](../operations/windows-install.md#install)). Running a
freshly built `target\release-dev\tze_hud.exe` with no arguments therefore replaces
your installed HUD with the dev build. Any argument at all makes it run in
place instead:

```powershell
.\target\release-dev\tze_hud.exe --config app\tze_hud_app\config\production.toml --window-mode overlay
.\target\release-dev\tze_hud.exe --print-attach-info   # MCP URL + client config, no window
```

Launching `%LOCALAPPDATA%\Programs\tze_hud\tze_hud.exe` with no arguments
uses `%APPDATA%\tze_hud\config.toml` and overlay mode, just like autostart,
regardless of the working directory. Restart and update retain those effective
arguments. Explicit arguments keep the normal CLI/environment defaults;
use `--window-mode fullscreen` when you want fullscreen.

### One instance per user

Only one HUD runs per Windows user, enforced by the named mutex
`Local\tze_hud` (`crates/tze_hud_runtime/src/operator/install.rs`). If the
installed copy is already running (it autostarts at logon), a dev build
started with arguments prints "already running" and exits 2. Stop the
installed one first:

- `Stop-Process -Name tze_hud`, which works for any instance.
- Or `tze_hud.exe --uninstall`, which also removes autostart and keeps
  `%APPDATA%\tze_hud`.

### Config and agents

If there is no `--config`, the config is resolved in this order:
`TZE_HUD_CONFIG`, then `.\tze_hud.toml`, then
`%APPDATA%\tze_hud\config.toml`. The gauge, progress-bar, and
status-indicator widget bundles are built into the exe, so a config file is
the only other file it needs. `TZE_HUD_DEV_ALLOW_INSECURE_STARTUP=1` allows a
debug run with no config.

Agents are paired into `agents.toml` beside the resolved config, which holds
only PSK SHA-256 digests. With the repo config, that file is
`app\tze_hud_app\config\agents.toml`. Git does not ignore it, so add it
to `.git/info/exclude` to keep it from being committed. To pair an agent:

- With no agents paired, the HUD shows a code. Otherwise press the pairing chord
  (Ctrl+Shift+F10, works without focusing the HUD), or run `tze_hud.exe --pair`.
- The agent trades the code for its PSK with `POST /pair`. See
  [Pair an agent](../operations/windows-install.md#pair-an-agent).

Follow the [Windows-first Quickstart](../QUICKSTART.md) for the install,
pairing, MCP connection and real session-portal path. `--print-attach-info`
prints redacted discovery information without launching another window.

### Runtime behavior specific to Windows

- **Interactive desktop only.** Launch the HUD from a terminal in your own
  desktop session. A process started by a service or a remote shell cannot
  reach the desktop GPU, and it draws a grey opaque window instead of a
  transparent overlay. The installed HUD autostarts at logon through the
  `HKCU` Run key (see [windows-install.md](../operations/windows-install.md)),
  which is an interactive session.
- **Ctrl+C does not stop it.** `tze_hud.exe` is a GUI-subsystem binary. It
  attaches to the parent console for output, then ignores console Ctrl+C
  (`app/tze_hud_app/src/main.rs`). Stop it with `Stop-Process -Name tze_hud`.
  In fullscreen mode, closing the window also works.
- **Logs** go to `%LOCALAPPDATA%\tze_hud\logs\tze_hud.log` (override with
  `TZE_HUD_LOG_DIR`), because the overlay has no console of its own. Panics go
  to `hud-diag.log` in the same directory. An agent with `admin` can also read
  them with `GET /admin/logs`.
- **GPU backend.** The windowed runtime asks for D3D12 or Vulkan.
  `HEADLESS_FORCE_SOFTWARE=1` makes headless adapters fall back to WARP, the
  Windows counterpart of llvmpipe.
- **Global safe-mode hotkey.** It is registered with `RegisterHotKey`. The
  default is Ctrl+Shift+F12, and `[runtime].safe_mode_hotkey` changes it. If
  another program owns the chord, `/admin/status` reports
  `registered: false`. Ctrl+Shift+Esc is unusable because Windows reserves it
  for Task Manager.
- **Every monitor is overlaid.** Overlay mode opens one transparent,
  click-through window per connected monitor at its native resolution, all
  showing the same scene. Zones stay on the primary monitor unless the config
  places them on another monitor by its display key. Copy the key from
  `/admin/status` `displays[].key` (`hud_admin.py status`) or from the
  `display <key> = DISPLAY7 3840x2160 @ (0,0) primary` lines the log writes
  whenever the monitor layout is published:

  ```toml
  [displays."DEL41A2-7XK2N13"]
  zones = ["notification-area"]
  ```

  The key is the monitor's EDID manufacturer, product code and serial, so it
  survives Windows renumbering `DISPLAYn` on replug or reboot. Two monitors
  with the same model and serial (or the same model with blank serials) both
  get an `@<connector>` suffix from their device instance id, e.g.
  `GSM5B7F@DISPLAY/GSM5B7F/5&1A2B3C&0&UID4352`; always quote the key. A
  monitor with no readable EDID identity is keyed by its OS name and the log
  warns. A key that matches no connected monitor leaves its zones on the
  primary, never on another monitor: the log warns once per layout change with
  the configured key and every connected key, and `/admin/status`
  `unplaced_zones` lists the zones (`not_connected`). So does a zone on
  a monitor whose overlay surface failed 3 times in a row (reason
  `overlay_failed`; unplug and replug, or restart, to retry). A monitor that is
  asleep or occluded is retried on a backoff (100 ms doubling to 2 s), so it
  does not keep the HUD rendering.
  Tiles, portals and widgets stay on the primary. Plugging, unplugging or
  rescaling a monitor opens or closes its window; no restart needed (editing
  `[displays]` in the config file needs a restart, while the control panel's
  Layout card applies zone-to-monitor changes live). The overlays are not resizable or
  maximizable, so Windows cannot re-maximize them; if it still moves or
  resizes one during the change, each one, the primary included, is pinned
  back to its monitor's bounds afterwards (at most 5 times per 10 s if Windows keeps
  fighting it, logged as a warning). Explicit `--width`/`--height` gives a
  single window on the primary. Screenshot one monitor with
  `hud_admin.py screenshot --display N` (or `--all`).

  Auto-sized overlays keep native physical dimensions across DPI changes; the
  scale factor does not multiply those dimensions again. The production sizing
  plan matches the event's registered window ID to that window's monitor. An
  unknown ID leaves winit's size writer unchanged, even if a primary monitor
  record exists; registration and the existing surface catch-up/refit sequence
  reconcile creation-time drift. Already matched geometry requests no refit;
  minimized no-activate restore remains separate from the five-per-ten-second
  geometry budget. The `hud-670ds` unit proof covers DPI 1.0/1.5/2.0 and unequal
  native rectangles through those production plans. It does not prove actual
  `WM_DPICHANGED` delivery, OS acceptance of each request or owner mixed-DPI and
  sleep/wake outcomes. Logical `ui.scale`, stable display-key acceptance and
  those physical-owner checks retain their separate scope.
- **Global chords.** Ctrl+Shift+F12 pauses agents and opens the control panel,
  Ctrl+Shift+F11 opens it with agents running, Ctrl+Shift+F10 shows a pairing
  code. They work without focusing the HUD; see `docs/api.md`.
- **Frame pacing** raises the timer resolution to 1 ms
  (`timeBeginPeriod`) only while the next compositor deadline is under 50 ms
  (animations and transitions at the panel's 30+ fps settings) and releases it
  when the HUD goes idle. Expect it in
  `powercfg /energy` reports during animation, not while idle.
- **Config changes need a restart.** Restart the process, or use
  `POST /admin/restart` (see
  [Restart and handoff](../operations/windows-install.md#restart-and-handoff)).

### Publishing to your local HUD

The skill scripts are Python and take the MCP URL as input, so they run
unchanged against `http://127.0.0.1:9090/mcp`:

- `th-hud-publish` and `user-test` use the shared publisher:
  `python .claude/skills/th-hud-publish/scripts/publish.py --url http://127.0.0.1:9090/mcp ...`
- `hud-projection`: set `HUD_MCP_URL=http://127.0.0.1:9090/mcp` and the agent PSK.

## Running the gates

Ordinary linewise `just` recipes use `sh`, including on Windows. Bash shebang
recipes use their declared `#!/usr/bin/env bash` interpreter.
The recipes also use POSIX utilities and `python3`. Run `just` from Git Bash,
or from PowerShell with Git's `usr\bin` on `PATH` so `sh`, `bash`, `env` and
`cygpath` are available. In plain PowerShell without that, shell recipes fail.
`just test` requires exactly `cargo-nextest` 0.9.114. The runner compiles a
private binary manifest for each selected Rust suite, with runtime dev mode and
headless benchmarks in the full workspace build. For Rust-only work use
`just test --rust-only` or select a package with `-p`. The full Python suite
includes Linux process and filesystem tests. Linux worker and GPU locks
are inactive on Windows. Give simultaneous checkouts separate Cargo targets
and schedule GPU runs individually.

| Recipe | On Windows |
|---|---|
| `check`, `fmt`, `clippy`, `dev-mode-guard`, `dead-code` | Work. On Windows, clippy checks the `cfg(windows)` code, so leave the `cfg(not(windows))` code to Linux CI |
| `test`, `test-integration`, `production-boot`, `canonical-app-boot`, `token-footprint` | Run on WARP through `HEADLESS_FORCE_SOFTWARE=1`. The llvmpipe pin (`VK_ICD_FILENAMES`) applies only when the Linux ICD file exists, so it does nothing here. Windows CI runs a runtime/app subset, not these full recipes; investigate Windows failures alongside Linux CI. Running them with a hardware GPU present has not been tested (see the note below) |
| `test-gpu` | Always fails: it requires the Linux Mesa llvmpipe ICD. Leave it to CI |
| `clippy-windows-gnu` | Prints `SKIPPED` unless the `x86_64-pc-windows-gnu` Rust target is installed. This lint recipe uses portable Rust and does not require MinGW. On an MSVC host, plain `clippy` already covers the same Windows code paths |
| `cargo-deny`, `deps-unused` | Need `cargo install --locked cargo-deny cargo-machete` |
| `idle-efficiency-checker` | Requires a working `python3` |
| `test-python` | Includes Linux-only fixtures. Select portable cases with `just test --suite python-scripts-ci <filter>` |

The hardware-GPU note: on Linux, concurrent device creation with a hardware
Vulkan ICD (NVIDIA) has hung tests, which is why the recipes pin llvmpipe
there. With `HEADLESS_FORCE_SOFTWARE=1`, headless construction tries primary
backends first and initializes GL only if none provides a software adapter.
Primary backends include Vulkan, so on Windows the NVIDIA Vulkan driver may
still be loaded alongside WARP. Hardware headless selection uses all backends.

The Linux investigation in hud-vlvu6 traced 81.6s and 101.8s waits inside Mesa
EGL's Wayland display initialization, before adapter selection. Deferring GL
avoids that window-server startup when a primary software adapter is available.
The earlier 120s texture-budget timeout was untraced; its cause remains unproved.

Nextest's `gpu` group limits
constructor-reaching test processes to one, conservatively including CPU cases
in mixed modules. Other CPU cases retain normal global parallelism. For a
separate diagnostic Nextest command, global concurrency is `--test-threads=1`,
without libtest's `--` separator. Retained focused libtest
commands use `cargo test -p <crate> -- --test-threads=1`. Record the exact
command/features/adapter and result; this diagnostic is not a substitute for
the normal parallel merge gate or proof that the full Windows suite passes.

All workspace targets, tests included, compiled for Windows as of 2026-10-04.
This was checked with
`cargo check --workspace --all-targets --target x86_64-pc-windows-gnu` from
Linux. That compile-only observation does not establish full-suite execution on Windows; the current Windows workflow exercises the subset below. Tests marked
`#[cfg(unix)]` don't run on Windows. Linux CI covers them.

For the non-tag Windows CI build and smoke (`windows.yml`), run the commands
below. CI also runs the full runtime library and the app parser tests in
`release-dev`, with a fresh `LOCALAPPDATA` directory under `RUNNER_TEMP`
scoped to that test step. Version tags retain the remote helper subset and
parser tests with `--release` and artifacts under `target/release`. Stop your installed HUD first. The install smoke test points
`LOCALAPPDATA` and `APPDATA` at temp dirs, but it writes and then deletes the
real `HKCU\...\Run\tze_hud` autostart value. Afterwards, reinstall your HUD
(bare launch, or `--install`) to get autostart back.

```powershell
cargo build --profile release-dev --locked -p tze_hud_app --bin tze_hud
cargo build --profile release-dev --locked -p poc_demo --bin poc_demo
python scripts/ci/windows_smoke.py --exe target/release-dev/tze_hud.exe --config app/tze_hud_app/config/production.toml
python scripts/ci/windows_install_smoke.py --exe target/release-dev/tze_hud.exe
```

The boot smoke accepts `--diagnostics <directory>`. CI uploads that directory as
`windows-smoke-diagnostics` even when the first check fails. `delay.json` records
the original delayed-content result, source/run provenance and precise capture
bounds; PNGs preserve the successful screenshot responses already requested by
the check. Invalid/unavailable responses remain metadata only. Files are written
after the original witness and cleanup, without another publication, capture,
wait or retry. These are offscreen renders on request, not proof of autonomous
on-screen presentation.

For activation/fade evidence, set `TZE_HUD_LOG_JSON=1` and include
`tze_hud_mcp_phases=debug,tze_hud_delay_diagnostic=debug` in `TZE_HUD_LOG`.
The directly owned delayed-subtitle witness uses a bounded condition wait for
its one accepted publication's existing fade before its one original late PNG,
as approved by hud-q26ya FORM C (canonical O2). The new wait expires no later
than two seconds after the latest-due bound and sooner if needed to preserve
the original screenshot allowance before TTL expiry; it adds no publication,
capture or retry. The unchanged 200-pixel assertion now proves settled-after-due
presence, while the original early PNG still proves absence before due. Missing,
stale or ambiguous identity/readiness evidence fails the check. `runtime-timing.json`
retains only numeric request/span/batch/publication correlation, application,
existing animation-check readiness, screenshot build boundaries and actual text
opacity samples. Completion may be observed at an existing idle-gate check
without another ordinary frame. The client UTC anchor in `delay.json` records
one bracketed observation; it is not extrapolated with `perf_counter`. The enqueue
trace carries the exact runtime wall sample used to construct due; integer
producer-wall arithmetic validates delay and TTL. Client monotonic time bounds
the wait and screenshot allowance, and the renderer's monotonic clock governs
fade completion. A timestamp alone does not identify a publication. Public capture still returns composited current
alpha and adds no production wake or idle poll. Tracing can perturb timing.
The borrowed `--url` probe retains its legacy near-due sequence and cannot claim
this owned O2 proof. Retain each first result and that limit; a later pass does not explain an earlier
undercount or establish autonomous or owner-visible presentation.

The informational `Quiescent with content` step uses a directly owned fullscreen
HUD process. Measurement startup narrows its existing allowed affinity to two
CPUs before runtime/window/compositor initialization and fails closed if that
cannot be observed; ordinary launches do not change affinity. The script requires
an observed two-CPU WARP artifact and actual HUD exit0, with bounded owned-PID
cleanup. It keeps the five-second settle after first present and sixty-second
observation. `continue-on-error` permits the job to continue after a failed step;
job success does not qualify an invalid artifact. The canonical performance
workflow separately runs the constrained WARP **overlay** harness at
`scripts/ci/windows/run-quiescent-efficiency.ps1` with `/affinity 3`.
The native step retains the original HUD PID, completed wait and cleanup records,
plus the observed CPU mask/count, window mode and software-renderer identity.
The early admission receipt records the runtime's own PID and exact mask/count
before initialization. Windows measurements synchronously write it beside the
emit JSON with extension `admission.log`; a directory/write failure stops startup
before runtime initialization. Stderr remains a secondary channel, retained even
beyond the native log tail, but GUI launch redirection can leave that stream empty.
Canonical overlay retains the sidecar in its existing artifact directory and
prints only its bounded numeric receipt after successful validation. It separately
logs the synchronous launcher's PID and propagated HUD exit code after waiting;
the launcher PID is not the HUD PID.

Run only one canonical invocation per owned `OutputDir`. The harness removes only
its exact prior JSON and receipt before launch and rejects removal failures, stale
modification times or a missing/malformed receipt. An early clean close without a
new measurement JSON fails the existing artifact check. Exact-source Windows proof
must retain fresh output-directory/run provenance, raw JSON/checker results,
runtime self PID and launch completion. Static contract tests and provider job
success do not establish those observations or owner physical acceptance.

## Beads

`.beads/config.yaml` selects the team's Dolt server (for example,
`beads-host.example:3307`). Obtain the actual endpoint through private
configuration and connect to the tailnet. The Beads git
hooks are shell scripts, and Git for Windows runs them through its bundled
`sh`. The ~4–5 minute `bd import` stall on `git pull --rebase` described in
`AGENTS.md` applies on Windows too.

## Worktrees and agent sessions

Shared local Cargo targets require the opt-in
[source-binding policy](source-freshness.md) for every cooperating writer. Keep
the same guarded target through pre-push. Use a fresh coordinator-selected
target for another checkout. The guard grants no lease or proof of Windows execution.

Active-build cache preservation is a cleanup recommendation, not an implemented
control: preserve owned build roots and evidence until gate terminals are consumed;
record the active lease, cache epoch, canonical root identity and owning PID/start
time. Cleanup selectors should exclude active roots and their ancestors, refuse
live or unknown ownership, and never use mtime or a closed bead alone as eligibility.
In the WSL incident, 121 protected artifacts disappeared and 3,281 retained their original identities.
The cause of the WSL cache loss on 2026-10-09 (04:16–04:19:38 UTC) remains
unknown. Moving the cache under HOME does not prove prevention. Before remediation,
identify the cleanup selector and redacted audit evidence, then dry-run it against
isolated active, unknown and released fixtures without touching live caches.

- `scripts/worktree-add.sh` relocates `target/` to `/data` on the Linux build
  host. On Windows, use plain
  `git worktree add .worktrees/<name> -b <branch>`. Each worktree builds its
  own `target\`, which takes several GB, so keep `.worktrees\` on the same Dev
  Drive.
- Claude Code on native Windows runs its Bash tool through Git Bash. If it
  can't find Git Bash, set `CLAUDE_CODE_GIT_BASH_PATH` to the full path of
  `bash.exe`.
- Machine-specific rules in `~/.claude/CLAUDE.md` on the Linux host, such as
  the `orca` user's Kubernetes and secret-handling rules, don't carry over to
  Windows. Repo rules in `CLAUDE.md` and `AGENTS.md` still apply.
- Use non-interactive `cp`/`mv`/`rm` flags as in `AGENTS.md`. For HUD
  deployment and evidence, use the paired clients and `/admin` routes in
  [Windows installation](../operations/windows-install.md).

## Hosted overlay gesture check

The existing Windows gesture step runs fullscreen WARP first,
then `windows_overlay_gestures.py` runs only scenario 11 in real overlay mode.
It downloads Mesa lavapipe 26.2.6 from the upstream release asset and verifies
its pinned SHA256 before extracting the x64 driver. The runner's preinstalled
Vulkan loader is required; an absent loader fails explicitly. One unique
software-driver registry value exists only around the overlay run and is
removed in `finally`. This handles elevated Windows runners, where the Vulkan
loader ignores `VK_DRIVER_FILES`; it does not run Mesa's deployment scripts.

Scenario 11 observes the actual Vulkan/lavapipe renderer, enters the portal
with relative mouse motion, submits a reply, then clicks outside the portal
into an owned Notepad window and verifies that typing reaches that editor.
Every injection retains the owned-PID and CI guard. Default harness runs stay
fullscreen; explicit overlay usage is:

```powershell
python scripts/ci/windows_overlay_gestures.py --exe target/release-dev/tze_hud.exe --out overlay-evidence
```

The existing `gestures` artifact includes `overlay/timeline.json`, native logs,
status and desktop captures, plus `overlay/setup.json` with setup and total
added occupancy (target: combined gesture step at most four minutes). Native
failures remain failures in these artifacts. The hosted `GESTURES_REQUIRED`
list is empty. The overlay sweep runs `tray`, `go-to-session`, `overlay-pointer`,
`tray-answer`, `overlay-shell` and `overlay-topmost-drift` in that order, all
informational. `overlay-topmost-drift` pushes the overlay under an owned Notepad
and restores its topmost style bit without moving it, then expects the next
`/admin/status` probe to report the drift and the overlay to return above
Notepad. Tray lost its required
status after its foreground check timed out before the first chord. Each
scenario needs ten consecutive main passes before it can become required.
[Actual-main tray failure](https://github.com/tzeusy-org/tze-hud/actions/runs/45875969078)

The `tray-answer` scenario uses a real tray left click with a question waiting,
then Esc and a keystroke that must reach Notepad. An icon in overflow limits
the proof. This checks hosted software-rendered mechanics. Owner GPU, DWM
transparency, multiple monitors and DPI acceptance remain separate.

On the disposable GitHub-hosted runner, the fullscreen step attempts to
suppress Edge onboarding through a browser policy and restores the previous
value afterward. The link scenarios still hand their URLs to the Windows
default browser. [Edge first-run policy](https://learn.microsoft.com/en-us/deployedge/microsoft-edge-policies/hidefirstrunexperience)

Each link click checks the physical cursor and records the HWND and PID under
it and in the foreground immediately before SendInput. These samples describe
the windows observed before injection. The HUD's launch count and feedback are
the link activation evidence.

A manual `windows` dispatch can opt into `mouse_receipt_diagnostics` (default
false). It runs the same full fullscreen sequence and guards, while the existing
file logger uses `info,tze_hud_runtime::windowed=debug` in unique owned scratch
outside the uploaded artifact tree. `gestures/mouse-receipts.json` and the matching timeline field record
checkout/build identity, executable hash, owned PIDs, clock anchors, capture
health and inspected source log hashes/counts. Only validated mouse timestamps,
state, button, secondary and cursor fields are retained in `mouse-receipts.jsonl`,
bounded to 10,000 records. Raw INFO, panic diagnostics, oversized files and
unrecognized lines are excluded; the owned scratch is removed after inspection
once all owned processes exit. Truncation or unrecognized mouse records are partial evidence.
Capture errors remain evidence limitations and never change gesture verdicts.
Self-restarts inherit the log directory; lines have no PID, so attribution after
replacement uses the recorded stable PID intervals (after the predecessor exits
until the next restart begins). Transition lines and any rotation are explicitly
partial.

`main thread: mouse input` proves the existing Winit callback ran before native
chrome admission; it does not prove a hit or accepted action. Missing records
remain inconclusive, including when identity, file capture or retained history
is incomplete. Boot-time hashing and post-exit inspection run outside input
deadlines; synchronous DEBUG formatting and writes can perturb scheduling.

An original scenario failure is preserved if its failure screenshot also
fails (`diagnostic_error`). Desktop captures check GDI results and release
their owned DCs and bitmap on error.

Offline `render-scene --fixture FILE --drag-hover-at X,Y` renders a move-pill
hover at a display-relative point through the actual frame snapshot and runtime
hover mirror. It injects no OS input, starts no listener and changes no owner
settings. The manifest records the point and whether it resolved to a draggable
element. Use real gesture checks separately to establish input behavior.

## Windows executable icon

Explorer reads the monitor and speech bubble from the executable itself.
The live tray uses a separate stateful glyph in `assets/tray.svg`.

To refresh the artwork in `app/tze_hud_app`, edit `tze_hud.svg` and export
`tze_hud.ico` with transparent 32-bit images at 16, 20, 24, 32, 40, 48, 64,
96, 128 and 256 pixels. Commit both files. The Windows resource compiler
embeds the ICO alongside the DPI manifest through `tze_hud.rc`.
