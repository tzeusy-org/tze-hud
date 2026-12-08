# Developing on Windows

How to work on tze_hud from a Windows machine, usually the same machine that
runs the HUD. Windows is the only deployment target, so the runtime builds and
runs natively. What needs care is the tooling around it: `just`, the shell
scripts, Beads, and some Linux-only test lanes. For installing a released
binary rather than building one, see
[`../operations/windows-install.md`](../operations/windows-install.md).

There are two ways to work on this machine:

- **Native.** Edit and build on Windows. Most of this doc covers that.
- **WSL2.** Keep the repo and agents in Linux, and run only the HUD as a
  Windows process. See [Developing from WSL2](#developing-from-wsl2).

[Linux CI](../../.github/workflows/ci.yml) supplies the required merge checks,
including Clippy for the `windows-gnu` target. The informational
[Windows workflow](../../.github/workflows/windows.yml) builds the exe, runs
runtime library and app parser tests, and exercises boot, install and uninstall.
It skips docs-only PR/main updates and does not run on merge groups. Its test
subset does not establish that the full workspace suite passes on Windows.
See [architecture](../architecture.md) for component ownership and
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
recipes, including `test`, use their declared `#!/usr/bin/env bash` interpreter.
The recipes also use POSIX utilities and `python3`. Run `just` from Git Bash,
or from PowerShell with Git's `usr\bin` on `PATH` so `sh`, `bash`, `env` and
`cygpath` are available. In plain PowerShell without that, shell recipes fail.
`just test` requires exactly `cargo-nextest` 0.9.114 and uses the same arguments
as Linux CI: `cargo nextest run --workspace --all-targets --exclude integration --features tze_hud_runtime/dev-mode`.

| Recipe | On Windows |
|---|---|
| `check`, `fmt`, `clippy`, `dev-mode-guard`, `dead-code` | Work. On Windows, clippy checks the `cfg(windows)` code, so leave the `cfg(not(windows))` code to Linux CI |
| `test`, `test-integration`, `production-boot`, `canonical-app-boot`, `token-footprint` | Run on WARP through `HEADLESS_FORCE_SOFTWARE=1`. The llvmpipe pin (`VK_ICD_FILENAMES`) applies only when the Linux ICD file exists, so it does nothing here. Windows CI runs a runtime/app subset, not these full recipes; investigate Windows failures alongside Linux CI. Running them with a hardware GPU present has not been tested (see the note below) |
| `test-gpu` | Always fails: it requires the Linux Mesa llvmpipe ICD. Leave it to CI |
| `clippy-windows-gnu` | Prints `SKIPPED` unless the `x86_64-pc-windows-gnu` Rust target is installed. This lint recipe uses portable Rust and does not require MinGW. On an MSVC host, plain `clippy` already covers the same Windows code paths |
| `cargo-deny`, `deps-unused` | Need `cargo install --locked cargo-deny cargo-machete` |
| `idle-efficiency-checker`, `test-python` | Work once `python3` is fixed |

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
in those packages; other CPU cases retain normal global parallelism. For a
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

## Developing from WSL2

The HUD has to be a native Windows process: a Linux build inside WSL (WSLg)
cannot draw a transparent always-on-top overlay over the Windows desktop.
Everything else can stay in WSL, including the repo, `just ci`, Beads, and
Claude Code. That makes WSL a Linux dev box that happens to share the screen,
so the rest of this doc's Windows tooling setup isn't needed. No code changes
are needed for this setup. The one hard requirement is networking.

### Networking: NAT plus the tailnet

The HUD listens only on `127.0.0.1` and the host's Tailscale addresses
(`crates/tze_hud_runtime/src/net_addrs.rs`). There is no bind-all switch, and
none should be added. So an agent in WSL reaches the HUD one of two ways:
over Windows loopback (mirrored mode), or over the tailnet.

Use the tailnet. Run Tailscale inside WSL as its own node (`sudo tailscale up`),
keep WSL on its default NAT networking, and point agents at the Windows host's
Tailscale name or IP (the HUD shows it on the pairing card):

- `HUD_HOST=<windows-tailscale-name>` for the skill scripts, and
  `curl -s http://<windows-tailscale-ip>:9090/pair -d '{"agent":"claude","code":"<code>"}'`
  to pair by hand.
- Inbound tailnet traffic crosses Windows Firewall. Run the intended dev executable
  with `--allow-remote` (and the same listen-port overrides as startup), then use
  that executable's `--disallow-remote` to restore its changes before removing it.
  See [Remote agents](../operations/windows-install.md#remote-agents) for UAC,
  same-program BLOCK cleanup, full undo and policy limits. Ordinary startup does
  not modify firewall policy.

Mirrored mode (`networkingMode=mirrored`) looks like the simpler option, but it
failed on the reference machine (WSL 3.0.1.0, observed 2026-10-04):

- Loopback to Windows listeners started after WSL booted hangs. Windows
  shows `SYN_RECEIVED`, while WSL stays in `SYN-SENT`. This matches
  [microsoft/WSL#40343](https://github.com/microsoft/WSL/issues/40343).
  VS Code's forwarded ports kept working; the cause of the difference is
  unknown.
- Mirrored mode also copies the Windows Tailscale addresses onto WSL's `eth0`.
  Linux then treats them as local, so the tailnet route to the HUD is
  unreachable too.
- VS Code on Windows can hold common localhost ports (9090, 3307) for its port
  forwarding, which in mirrored mode WSL shares. If the HUD logs
  `failed to bind MCP HTTP server`, pass `--mcp-port <free port>`.

### Getting a Windows build of the HUD

Choose one of these:

- **Cross-compile in WSL.** This is the fastest loop:

  ```sh
  just bootstrap        # scripts/dev-bootstrap.sh: mingw-w64, the Rust target, .venv, ...
  just build-windows    # add `-j 8` if the link runs out of memory
  ```

  - The output is `target/x86_64-pc-windows-gnu/release/tze_hud.exe`.
  - On 2026-10-04, a Linux build imported only Windows system DLLs and
    embedded the DPI manifest (`windres` comes from mingw-w64).
  - On 2026-10-05, it ran on Windows as an overlay. It paired from WSL over
    the tailnet and rendered zones and widgets published over MCP.
  - It is the GNU flavor, not the MSVC build CI ships, so confirm anything
    toolchain-sensitive against a CI build.
- **Use CI's build.** `gh release download dev -R tzeusy-org/tze-hud -p "tze_hud.exe*"`
  gets the rolling build of `main`. For a PR, download the `tze_hud-windows-msvc`
  artifact from its `windows` workflow run.
- **Build natively** on the Windows side, with a separate checkout and the
  toolchain from [One-time setup](#one-time-setup).

### Running it from WSL

WSL interop can start `.exe` files directly. A process started that way runs
as your Windows user, in your desktop session, and gets a real overlay
(confirmed 2026-10-05). If the window comes up grey and opaque, start it from
a Windows terminal instead.

For the first launch, put the exe and its config in a Windows development
directory and start it with explicit arguments. Widget bundles are built in;
pair agents beside the intended config. Running from the Linux filesystem
would put `agents.toml` over an untested `\\wsl.localhost\...` path. Paths
passed to the exe must be Windows paths (`wslpath -w` converts a WSL path).

After that first launch, update the running development HUD with one command:

```sh
just dev-run 'C:\Users\<you>\tze_hud-dev' hud-host.example:9090
```

This requires local WSL Windows interop (`powershell.exe` and `wslpath`) and a
paired **admin** agent for that HUD. The existing private pairing store supplies
the key; never put it on the command line. An omitted host uses the sole paired
endpoint. Remote agent hosts without local Windows process access fail closed.

Before building, the client checks `/admin/status`, the local Windows listener,
and native process creation/image identities. It always refuses the per-user
installed production executable, even if its channel says `ci`. Otherwise the
running HUD must be `ci` or inside the selected canonical dev directory.
Unresolved aliases, reparse points, PID changes and inaccessible metadata are
refused. The directory identifies the existing process; it is never sent as a
relaunch argument.

The command runs `just build-windows`, stages the verified PE beside that image,
parks the old exe, then sends one empty `POST /admin/restart`. Config, pairing,
firewall rules and unrelated backups stay intact. Its own lock/receipt makes
the swap single-flight. A definitive pre-admission failure restores the old
pathname; an uncertain restart or 45-second observation timeout retains the
backup and journal for inspection. Do not blindly retry or delete another
updater's `.old` file. There is no `taskkill`, install or elevation fallback.
The lock (`.tze_hud-dev-run.lock`, holding the journal) and the receipt
(`.tze_hud-dev-run.json`) sit beside the exe. After a retained-lock failure,
compare `tze_hud.exe` and `tze_hud.old.exe` with the journal, fix them by hand,
then delete the lock to allow the next run.

Output includes `sha`, `channel`, `cpu_pct_2s`, executable hash and new process
identity. A dirty rebuild at the same HEAD prints `sha_changed: false`; it does
not prove a new commit reached the overlay. The required owner-host acceptance
run must record a genuinely new SHA and retained pairing/config on the real
overlay. Offline fixtures and Linux CI cannot supply that live proof.

The [one-instance](#one-instance-per-user) and
[always-pass-arguments](#always-pass-arguments-to-a-dev-build) rules still
apply. Stop the installed HUD before starting a dev build, and always pass
arguments.

### Gates in WSL

`just ci` runs as it does on any Linux host. Run `just bootstrap` first, and
again whenever a dependency is added. It is idempotent, and it installs or
reports everything the gates need. That includes `mesa-vulkan-drivers` and
`libvulkan1`, so GPU recipes pin llvmpipe instead of the WSL GPU driver,
`mingw-w64` for actual Windows cross-linking (GNU Clippy uses portable Rust), required pinned
`cargo-nextest` 0.9.114 for `just test`, and the Python venv for `just test-python`. Without passwordless sudo, it prints the
`apt-get install` line to run, and `just bootstrap --check` reports without
installing. It also checks WSL interop, networking mode, and Tailscale. New
dependencies go in its manifest at the top of `scripts/dev-bootstrap.sh`, and
Python packages go in `scripts/requirements-dev.txt`, which CI also uses.

Keep the checkout on the WSL filesystem (`~/...`), not
`/mnt/c`, because cargo and git over the Windows mount are many times slower.

### Offline scene, owner card and widget PNGs in WSL

`just render-scene` applies a user-test JSON batch to an isolated scene through
the normal typed MCP handlers, then uses the compositor's **windowed frame
build/capture** seam. It creates no HUD window, listener, paired credential or
desktop screenshot. The GPU recipe requires Mesa llvmpipe; adapter failures
are errors. The default 1920×1080 layout uses the canonical production scene.

```bash
mkdir -p test_results/render-scene
just render-scene --fixture .claude/skills/user-test/scripts/all-zones-test.json \
  --theme tonal-glass --output test_results/render-scene/zones.png \
  > test_results/render-scene/zones.json
just render-widget --widget assets/widget_bundles/status-indicator \
  --params '{"status":"online","label":"Butler"}' \
  --width 252 --height 96 --output test_results/render-scene/widget.png \
  > test_results/render-scene/widget.json
```

For owner-only system chrome, `--system-card examples/render_artifacts/fixtures/pairing-card.json`
(or `pairing-card-warning.json` / `system-toast.json`) uses the same production
startup and windowed GPU capture, directly setting the compositor model without
starting pairing or publishing through an agent surface. The JSON contains
`kind` (`pairing` or `toast`), `title`, `lines` and optional `host`, `hint` and
`controls` (`[{"id": "code"|"mcp"|"close", "hovered", "pressed", "copied"}]`);
pairing lines are code, MCP URL, validity and then an actual firewall warning. Use only
synthetic codes and example addresses/hosts. This is offline authoring evidence,
not owner acceptance.

Both recipes forward arguments to the single `render-scene` binary. Widget
mode validates the bundle and typed parameters, then uses the existing retained
`WidgetRenderPlan` primitive/resvg CPU rasterizer. `--theme` selects `tonal-glass`,
`classic` or `blueprint`; `--tokens FILE` reads a flat `[design_tokens]` TOML
table, with an explicit `--theme` taking precedence over its selector. Positive
`--width`/`--height` are bounded to 8192 per axis and 16M pixels total.
GPU fixture mode additionally requires both dimensions to fit the selected
adapter's texture capability, requested on the headless device alongside the
other downlevel limits. A capable llvmpipe adapter supports 3840×2160 capture;
unsupported dimensions fail before frame construction/capture with the actual
per-axis limit and a request to reduce them. The manifest records the requested
device's `max_texture_dimension_2d`. CPU widget mode keeps the bounds above and
requires no GPU.

Scene and owner-card modes also accept `--config FILE` to capture a local owner configuration,
including widget `initial_params`, through production scene startup. It validates
the file (at most 1MiB), resolves bundle paths and fonts relative to its directory,
and starts no configured listeners or agents. Without this flag the embedded
production config is used. Config design tokens are retained unless `--tokens`
replaces that table; `--theme` then overrides its theme selector. The manifest
records the source config hash as well as the resolved-token hash. Use a temporary
copy for owner-style variants; the command does not change installed HUD settings.

The batch accepts ordered zone/content or widget/params publishes, clears and
holds. TTL, merge keys and supported delayed zone publication go through their
existing owners; errors in response bodies fail the command. Scene mode builds
an initial real frame before waiting for the checkpoint. `--capture-at-ms` is
0 to 5000ms after the ordered messages: the default 250ms settles the named
matrix fixtures' immediate entrance transitions (at most 200ms), while an
explicit `--capture-at-ms 0` captures the initial frame. Delayed publications
still become active when due and may be entering at the chosen checkpoint;
this is not a promise that arbitrary delays or streaming content have settled.
CPU widget mode defaults to 0ms. The status fixture
`status-indicator-status-matrix-test.json` updates `main-status` four
times: one final image shows **offline in the owner-configured style**, not all four updates.
Use separate checkpoint fixtures/images to make intermediate-state claims.

The PNG is straight-alpha sRGB RGBA: GPU sRGB framebuffer bytes are decoded,
unpremultiplied in linear RGB and re-encoded; tiny-skia widget bytes are
unpremultiplied in their byte domain. Zero alpha becomes transparent black.
Output publication is atomic and refuses an existing destination. The JSON
manifest on stdout records hashes, dimensions, checkpoint, adapter and elapsed
scope. Its checkout HEAD is observed at invocation, while its compiled-example
source hash identifies embedded source; the surrounding build receipt binds
the complete tested source and executable. Separate initial compilation from
warm **full-command wall time**, which must be under 10 seconds per matrix cell.

The authoring matrix is three themes × `all-zones-test.json`,
`notification-full-gamut.json`, `subtitle-multiline.json` and the exact status
fixture above. Deliver all twelve WSL-produced PNGs and their manifests through
PR-linked CI artifacts with byte-for-byte upload/download verification; local
paths or separately regenerated CI images do not establish that attachment.
These are informational authoring images, not required pixel goldens or owner
visual sign-off: Mesa/WARP antialiasing, fonts and desktop/DPI remain distinct.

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
the explicit target and guard enabled through canonical gates and ordinary
pre-push checks; a different frozen source requires a coordinator-selected fresh
epoch. This source-provenance policy neither grants a build lease nor establishes
native Windows execution. It does not solve the separate deletion/retention
investigation below.

Active-build cache preservation is a cleanup recommendation, not an implemented
control: preserve owned build roots and evidence until gate terminals are consumed;
record the active lease, cache epoch, canonical root identity and owning PID/start
time. Cleanup selectors should exclude active roots and their ancestors, refuse
live or unknown ownership, and never use mtime or a closed bead alone as eligibility.
On 2026-10-09 in WSL, the repository `target/` and HOME-managed cache were verified
at 04:16 UTC and absent by 04:19:38 UTC: 121 protected artifacts were missing, while
3,281 retained their SHA/device/inode identities. The cause remains unestablished;
user scheduling evidence was unavailable. A replacement under HOME
`.local/share/tze-hud-agent-tools/` narrows conventional cache-cleanup overlap but
does not establish prevention. Before remediation, an operator must identify the
actual cleanup policy/selector and available redacted deletion audit for that
interval, then validate its existing dry-run selection against bounded live,
unproven and released fixtures without touching active caches. Mitigation
validation remains pending.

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

### Hosted overlay gesture check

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
