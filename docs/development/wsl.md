# Developing from WSL2

The HUD has to be a native Windows process: a Linux build inside WSL (WSLg)
cannot draw a transparent always-on-top overlay over the Windows desktop.
Everything else can stay in WSL, including the repo, `just ci`, Beads, and
Claude Code. That makes WSL a Linux dev box that happens to share the screen,
so the [native Windows tooling setup](windows.md#one-time-setup) isn't needed. No code changes
are needed for this setup. The one hard requirement is networking.

## Networking: NAT plus the tailnet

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

## Getting a Windows build of the HUD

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
  toolchain from [One-time setup](windows.md#one-time-setup).

## Running it from WSL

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

The [one-instance](windows.md#one-instance-per-user) and
[always-pass-arguments](windows.md#always-pass-arguments-to-a-dev-build) rules still
apply. Stop the installed HUD before starting a dev build, and always pass
arguments.

## Gates in WSL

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

## Offline scene, owner card and widget PNGs in WSL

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
