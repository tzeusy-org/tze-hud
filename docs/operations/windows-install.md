# Installing tze_hud on Windows

Release builds produce `tze_hud.exe` (`x86_64-pc-windows-msvc`, `--release`
fat LTO, static CRT, one file) via the on-demand
[`.github/workflows/release-windows.yml`](../../.github/workflows/release-windows.yml)
workflow (see [tooling specification](../engineering/tooling-spec.md)):

- **`dev`**: a rolling prerelease cut on demand when the owner dispatches
  `release-windows.yml` on `main` and approves the `windows-release` GitHub
  Environment gate (`dev` can lag `main` between cuts).
- **`v*`**: a tagged release published on `v*` tag push (or manual dispatch on
  a `v*` tag) after passing the `windows-release` Environment approval gate.

Each release publishes four assets: `tze_hud.exe`, `tze_hud.exe.sha256`,
`tze_hud.exe.minisig`, and `tze_hud.pdb` (symbols for WPA, PIX, and crash dumps).

## Download and verify

Download `tze_hud.exe` from the release page in a browser, or with the GitHub
CLI:

```powershell
gh release download dev -R tzeusy-org/tze-hud -p "tze_hud.exe*"
minisign -Vm tze_hud.exe -P RWT+2czm8ULoGBvEgF9tEMX5PKg48JW5rU/MP3NqTr8v6Q85hN236gjs
```

The public key is also committed at `app/tze_hud_app/minisign.pub`. The
signing key lives exclusively in `MINISIGN_SECRET_KEY` inside the owner-approved
`windows-release` GitHub Environment (restricted to `main` and `v*`, with no
repository-level secret fallback). The isolated `release` job refuses to publish
without it and verifies every signature and trusted comment against the
committed public key.

## Install

Double-click `tze_hud.exe` (or run it with no arguments). The exe is not
Authenticode-signed, so Windows SmartScreen may show "Windows protected your
PC": click **More info**, then **Run anyway**. (The minisign check above is
the integrity check.) From outside the
install dir it installs for the current user, no admin rights:

- copies itself to `%LOCALAPPDATA%\Programs\tze_hud\tze_hud.exe` (a previous
  copy is parked as `tze_hud.old.exe` for cleanup on the next ordinary start),
- writes `%APPDATA%\tze_hud\config.toml` from the built-in default if absent
  (an existing config is never overwritten);
- registers `HKCU\...\Run\tze_hud` (autostart at logon, overlay mode) and
  `HKCU\...\App Paths\tze_hud.exe`;
- relaunches the installed copy detached and exits.

Double-clicking the installed exe (or running it with no arguments from any
working directory) starts overlay mode with `%APPDATA%\tze_hud\config.toml`,
using the same arguments as autostart. Its installed config and overlay mode
take precedence over `TZE_HUD_CONFIG`, a working-directory `tze_hud.toml`, and
`TZE_HUD_WINDOW_MODE`. Restart and update retain those effective arguments.
An unreadable or invalid installed config still fails startup.

Running a newer download the same way upgrades in place: the running instance
is asked to quit, then the new one starts. Any command-line argument runs the
exe where it is instead; `--install` forces the install. One instance runs per
user: a second bare launch (or the autostart command) logs "already running"
and exits 0, while a second launch with any other arguments (benchmark, CI)
prints an error and exits 2. `--handoff` waits up to 35 s for the previous one
to exit instead. Install and uninstall stop the running instance through a
named event that only the windowed runtime listens on; if it has not exited
within 15 s, install fails without replacing anything.
A Windows mutex API error also refuses startup and install replacement; a
handoff child fails its bind gate and shuts down without opening service ports.

`tze_hud.exe --uninstall` removes both registry entries, stops the running
instance, and deletes the install dir once it has exited. It keeps
`%APPDATA%\tze_hud` (config, `agents.toml`). Add `--purge` to delete that and
`%LOCALAPPDATA%\tze_hud` (logs) too. Nothing outside `tze_hud`-named
directories and the two registry entries is touched.

## Pair an agent

After pairing, a native Windows or macOS client can try the
[direct HTTP setup and session check](native-mcp.md) without the Python adapter.

With no agents paired, the HUD shows a 6-digit code and its Tailscale address
(the IPv4 one when the machine has both) on a card. The Tailscale address is one in `100.64.0.0/10` or `fd7a:115c:a1e0::/48` on
an interface named `Tailscale*`; such an address on any other adapter (ISP or
other-VPN carrier-grade NAT) is ignored. Give the code to the agent, which trades it for its key:

```sh
curl -s http://<tailscale-ip>:9090/pair -d '{"agent":"claude","code":"482913"}'
```

or, from this repo, which saves the PSK to `~/.config/tze-hud/<host>.psk`
(mode 0600, never printed) for the other skill scripts:

```sh
python3 .claude/skills/user-test/scripts/hud_pair.py --host <tailscale-ip[:port]> --code 482913 --agent claude --admin
```

The Python helper also writes a private nonsecret `<host>.endpoint.json` record
containing schema2, the actual pairing HTTP origin/port `/mcp`, the stored
key's SHA-256, and the separately advertised gRPC socket or `null`. MCP retains
the request origin rather than trusting an advertised reply hostname. The shared
Python gRPC resolver refuses a known unavailable listener instead of assuming
port 50051; re-pair after it binds or select a known endpoint with `--target`.
Schema1/key-only pairs keep their legacy default until re-paired. A null gRPC
socket does not prevent MCP pairing or stdio use.
If metadata storage fails after the key is written, pairing reports failure;
re-pair to repair the partial state. In a fresh Linux/WSL Claude session the
project stdio MCP entry selects one paired host without `HUD_HOST`; multiple
hosts require explicit selection. Old key-only pairs default to 9090, so a lost
old custom port needs explicit `HUD_HOST` or re-pairing. Bad/stale metadata is
refused. This does not change the Windows HUD or ordinary admin clients, which
still select `HUD_HOST` explicitly. Live fresh-session authenticated discovery
of all five tools remains required; code/fake fixtures do not establish it.

The reply carries the PSK (once), the MCP URL, and the gRPC address. The HUD
stores only the PSK's SHA-256 in `%APPDATA%\tze_hud\agents.toml`. Add
`"admin": true` to the request to let that agent use `/admin/*`. To pair another
agent, or re-pair one (which rotates its key), run `tze_hud.exe --pair` or press
Ctrl+Shift+F10 (the pairing chord; no need to focus the HUD). A code works once and expires after 5
minutes; five wrong codes replace it, and repeated failures pause pairing for
60 seconds. After the pause, reopen pairing explicitly with the chord or `--pair`.

If Tailscale binds successfully after the startup or `--pair` card appears,
the open card updates its preferred MCP address while keeping the same code
and its original expiry. Failed binds leave it alone; interface removal and
gRPC-only changes do not refresh this card.

The card states a fixed 5-minute validity rather than a countdown, and it
clears when the code expires. The code is on screen, so an agent holding an
`admin` PSK can read it with `GET /admin/screenshot`; grant `admin` sparingly.

`app/tze_hud_app/config/production.toml` is the reference (and default) config.

## Remote agents

The HUD listens on loopback and on each Tailscale address of the machine
(`100.64.0.0/10`, `fd7a:115c:a1e0::/48`), on the MCP/pairing port (9090) and the
gRPC port (50051). It never binds a wildcard address. Agents on other tailnet
machines reach it only while Network › Remote agents is on (the default;
`[runtime] remote_agents = false` saves it off) and Windows Firewall lets
inbound TCP to those ports in. Remote agents off closes the tailnet listeners
and connections at once, so a tailnet client gets connection refused while
loopback agents keep working; it changes no firewall rule. Tailscale's own
`Tailscale-In` rule admits every program on the tailnet, so `--disallow-remote`
alone does not stop tailnet agents when that rule exists: switch Remote agents
off instead.
Both transports keep following Windows address-change notifications after startup,
including a second Tailscale address family appearing later. Failed Tailscale
binds (including after restart/update handoff) retry every 10 seconds for the
first five minutes of listener management, then every 60 seconds, only while
an address is still local and unbound. There is no steady-state polling timer.
Status advertises successful MCP binds; pairing selects each transport's
successful listeners independently (`grpc` is `null` when disabled or not yet
bound). Deferred startup advertises no listener until its port binds.

The HUD reads the firewall policy (no admin needed) when the pairing card opens
and when `/admin/status` is requested, never per frame, and reports
`tailnet_inbound`:

| State | Meaning |
|---|---|
| `allowed` | an enabled inbound allow rule covers `tze_hud.exe` or its ports for the tailnet (`rule` names the first in port order), or the firewall is off or defaults to allow for the active profile (`rule: null`); rules scoped to a UWP package or a Windows service never count |
| `blocked` | an enabled inbound block rule matches (`reason: block_rule`, `rule` names it), or no allow rule exists and the default inbound action is Block (`no_allow_rule`) |
| `unknown` | the policy could not be read (`error`), for example a third-party firewall |
| `not_applicable` | Remote agents is off, this PC has no Tailscale address, or not Windows |

When `blocked`, the pairing card adds the same `--allow-remote` hint as
`/admin/status`. The diagnostic is a policy classification, not a connection
probe; a running HUD may show its cached answer for up to five seconds.

From the executable you intend remote agents to reach, run:

```powershell
& "$env:LOCALAPPDATA\Programs\tze_hud\tze_hud.exe" --allow-remote
# Undo the complete change before uninstalling or removing this executable:
& "$env:LOCALAPPDATA\Programs\tze_hud\tze_hud.exe" --disallow-remote
```

Use the explicit dev executable path for an in-place build. The helper always
targets the invoked executable, even if another HUD is installed. It exits
before starting the HUD or reading `agents.toml`. Ordinary startup and installation
do not request elevation or change firewall policy. These commands are Windows
only and cannot be combined with install, pairing, handoff, or other startup actions.

Approve one UAC prompt when needed; an already elevated terminal needs none.
Cancelling changes nothing. The parent waits for the child's actual exit and
prints its validated result. If another administrator supplies the UAC credentials,
the target, ports and original owner's rule environment remain those of the
invoking process. A failed identity/token check refuses the change.

`--allow-remote` resolves ports from `--mcp-port` / `--grpc-port`, then the invoking
process's `TZE_HUD_MCP_PORT` / `TZE_HUD_GRPC_PORT`, then 9090 / 50051. Port zero
disables that listener; both zero is refused. `--allow-remote` does not read
`[runtime].mcp_port` / `grpc_port` from `config.toml` (an explicit `--config` is
validated only and does not select a different executable or port), so pass
`--mcp-port` / `--grpc-port` or environment variables matching the HUD's running
ports when customized in the Control Panel or config file (the Control Panel's
**Allow through Windows Firewall** action uses the running ports automatically).
Undo uses its protected journal and needs neither the original config nor port
overrides.

The helper creates one enabled inbound TCP rule, `tze_hud (tailnet)`, for that
exact executable, the resolved nonzero ports, both `100.64.0.0/10` and
`fd7a:115c:a1e0::/48`, and all profiles, with edge traversal disabled. It also
backs up and removes every inbound BLOCK for that same executable, including
disabled rules and rules for other ports/protocols/profiles. It reports those
removed scopes. BLOCK wins over ALLOW, so adding an ALLOW alone cannot fix that
case. Removing a broad BLOCK can uncover a pre-existing broader ALLOW; the helper's
new rule is tailnet-only, but it does not certify all other policy as LAN-isolated.
Generic, other-program, outbound, Group Policy and third-party rules are not changed.

Repeated allows update only the helper-owned rule and retain the first undo baseline.
`--disallow-remote` restores every saved BLOCK's full exposed properties and original
name, then removes the helper's ALLOW and undo journal. Existing rules sharing a
BLOCK's display name are preserved. Opaque Windows rule identifiers may change.
Unsupported or incompletely readable attributes (including package rules that
Windows cannot re-add) fail before any policy write. A foreign `tze_hud (tailnet)`
name, edited helper rule, unsafe ACL/reparse path, conflicting external edit, or
busy transaction fails without overwriting that state. Self-serialization does
not make the Windows policy collection atomic against other administrators.

Undo data is under `%ProgramData%\tze_hud\firewall`, protected against unprivileged
writes and keyed by the canonical executable. It is only authority for this helper's
undo and interrupted-transaction retry, not a policy export/import facility. An
interrupted attempt is compensated before retry; failed compensation keeps the
journal and returns a nonzero result. Keep the executable and journal and retry
the same explicit command after addressing the reported conflict. If the executable
is gone or the journal is corrupt, an administrator must recover the recorded policy;
removing just the ALLOW cannot restore removed BLOCKs. Undo successfully **before**
uninstalling, reverting the feature, or deleting/replacing its target path. Reverting
source code does not undo machine policy. No automatic startup/install/uninstall action
consumes the journal.

The helper creates `%ProgramData%\tze_hud` and its `firewall` subdirectory with its
own protected ACL (Administrators owner; SYSTEM and Administrators full control;
Users read) and refuses any path whose owner or ACL differs, naming that path. It
never repairs a foreign ACL, for example a `%ProgramData%\tze_hud` created by a
non-elevated process. As an administrator, rename the named directory aside (which
keeps any journal in it) and rerun the command; the helper recreates it.

A manual PowerShell equivalent for the new ALLOW only is:

```powershell
New-NetFirewallRule -Name "tze_hud (tailnet)" -DisplayName "tze_hud (tailnet)" -Direction Inbound -Action Allow -Enabled True -Profile Any -Program "$env:LOCALAPPDATA\Programs\tze_hud\tze_hud.exe" -Protocol TCP -LocalPort 9090,50051 -RemoteAddress 100.64.0.0/10,fd7a:115c:a1e0::/48 -EdgeTraversalPolicy Block
```

Adjust the exact executable and ports. This manual rule has no helper ownership
marker or undo journal, so the helper treats its name as foreign. It does not override
BLOCK rules or provide full undo: retain administrator-owned backups before any manual
BLOCK removal. Prefer the explicit helper for the reversible operation. Loopback binds
and per-user installation remain unchanged.

## Logs and operator endpoints

The overlay has no console, so tracing also goes to `tze_hud.log`. Installed
Windows execution uses `%LOCALAPPDATA%\tze_hud\logs`; in-place execution uses
`logs` beside its selected config, whether explicit or auto-resolved. Relative
config paths resolve from the launch directory. A nonempty `TZE_HUD_LOG_DIR`
overrides either location. Without a selected config, the platform fallback is
`%LOCALAPPDATA%\tze_hud\logs` on Windows, else `<temp>/tze_hud/logs` (also used
when `LOCALAPPDATA` is unavailable).

The file rotates to `tze_hud.log.1` at 10 MB. File level is `info`; set
`TZE_HUD_FILE_LOG` to change it. Diagnostics, including panics, go to
`hud-diag.log` in that same directory unless nonempty `TZE_HUD_DIAG_LOG` selects
a diagnostic file only. Empty path overrides use the normal fallback. Admin
log tails and the control panel's Open logs use the same selected directory.
Remote-firewall one-shot helpers initialize neither ordinary logging nor panic
diagnostics.

An agent whose `allow` includes `admin` (`*` does not grant it) can read, on
the MCP port with its PSK as the bearer:

| Request | Response |
|---|---|
| `GET /admin/status` | JSON: `version`, `sha`, `channel`, `pid`, `uptime_s`, `binds`, `remote_agents` (Network › Remote agents; when `false`, `binds` lists only loopback and `tailnet_inbound` is `not_applicable`), `tailnet_inbound` (`state`: `allowed`, `blocked`, `unknown` or `not_applicable`; when `blocked`, also `reason` (`block_rule` or `no_allow_rule`), `rule` (the blocking rule's name, or `null`) and `fix`; `allowed` carries `rule` (the first admitting rule in port order, or `null` when the firewall does not filter); `unknown` carries `error`; rules scoped to a UWP package or a Windows service never count; cached for 5 s), `agents` (`id`, `admin`), `safe_mode`, `safe_mode_hotkey` (`chord`, `registered`, `error`; `null` when no hotkey is active (non-Windows, or no network runtime); `registered: null` means registration is still pending; `registered: false` means another program owns the chord and there is no human override, also shown in the startup banner and logged at error level), `frames_presented`, `cpu_pct_2s` (sampled over 2 s, so the call takes about 2 s), `cpu_pct_avg` (percent of one core), `last_update` (null until an update outcome is recorded), `last_restart` (`null`, or `{ok, pid, error}` for the last restart that did not hand over), `config_reload` (`null`, or `{ok, error?, at_ms}` for the last `[design_tokens]` edit to the config file that changed the tokens or was refused; such edits apply without a restart) |
| `GET /admin/logs?tail=N` | `text/plain`, the last N lines (default 100, max 2000) across the rotation |
| `GET /admin/screenshot` | `image/png` of the HUD's own frame at the window size (what the compositor draws, not an OS capture); rendered once per request, so idle cost is unchanged. One at a time (429), 503 if the compositor does not answer within 3 s |
| `POST /admin/restart` | 202 `{"restarting":true}`, then the HUD relaunches itself (see below). POST only; the request body is ignored. 429 `BUSY` while one is in progress |
| `POST /admin/update` | `{"channel":"dev"}`, `"stable"` (latest release) or a tag such as `"v1.2.3"`. Downloads, verifies and installs a signed release (see Update below). 200 `{"up_to_date":true}`, 202 `{"updating":true,"sha":...}`, 400 `UPDATE_FAILED` for a bad body or channel, 409 `NOT_INSTALLED`, 429 `BUSY`, 502 `UPDATE_FAILED`, 503 `UNAVAILABLE` |

The same calls are wrapped by `python3 .claude/skills/user-test/scripts/hud_admin.py`
(`status`, `logs --tail N`, `screenshot -o FILE`, `update --channel dev`,
`restart`).

`status` also reports bounded `holdings` by actual owner and per-startup
`warnings`; see the [metadata schema and expiry rules](../api.md). These fields
exclude published content, widget parameters, credentials and raw paths/errors.
The existing `doctor` command includes at most eight complete holding rows
(owner, full address, kind, phase, remaining expiry/basis and count) and four
safe startup warnings after authenticated status succeeds. It trims whole rows
against an actual 3072-byte JSON result-envelope limit and reports omitted
records/owners/events. Null counts mean unknown, and portal `activity` expiry
is activity-dependent. Legacy HUDs, unavailable producers, pending fonts and
malformed metadata are explicitly qualified. Later firewall/build/release
failures keep both that metadata and their original first-failure diagnosis;
401/403 disclose none. Doctor retains its five-second probe deadlines and
owned-child cleanup and makes no runtime or machine changes.

Without a valid PSK the answer is 401; with one lacking `admin`, 403
`{"code":"NOT_ADMIN","hint":...}`.

For read-only agent-host diagnosis, run `hud_admin.py doctor` with `HUD_HOST`
or `--host <host:port>`. It checks DNS, TCP, authenticated status, the reported
tailnet inbound policy and the running build **commit** against the resolved
rolling `dev` release tag, in that order. It emits only a first-failure
classification and owner action. `blocked`, `unknown`, `not_applicable`, an
unknown build, unavailable release metadata and a commit mismatch fail;
`target_commitish: main` or an executable SHA-256 is not commit provenance.
An independent parent enforces each network layer's five-second deadline,
including blocked C resolver/HTTP calls in its owned local probe child. The
parent signals only that helper's pidfd, escalates TERM to KILL and reaps it;
termination waits add at most 0.4 seconds, and an unconfirmed exit reports
`cleanup_failed`. This agent-host command requires Linux/WSL pidfd and
parent-death support; other hosts fail with `deadline_unavailable`. No
automatic pairing, privilege change, repair, restart or update occurs. A
401/403 remains an owner pairing problem, not permission to gain admin.

With explicit authorization for **mutating** live publications,
`python3 scripts/ci/windows_smoke.py --url http://<host>:9090/mcp` reuses the
network smoke checks through the selected private pairing. Use an idle
dedicated paired agent with no concurrent or pending publications. The
driver refuses existing holdings/portals and clears only tracked test
surfaces; clears are agent-and-surface scoped, so concurrent use of that same
pairing is unsupported. It never spawns or kills a borrowed HUD or rewrites
its configuration. It requires only the widgets it publishes to (the owned
route still requires the exact packaged list), captures each tested zone on the
display `/admin/status` `displays[].zones` assigns it to, and a failure prints
the smoke's own assertion message without echoing pending input or raw operator
response bodies. Pending input is left unacknowledged for its original consumer.
Owned startup/config/WARP, pair reopening/wrong-code,
executable restart/health, local quiescent-efficiency emission, resident
POC/orphan reclamation and theme/fixture captures are individually
`UNEXECUTED owner-only` in URL mode, and stay in the owned CI `--exe` route. A source fixture
or CI pass does not establish the original owner-host live acceptance.

### Operator error codes

`/pair` and `/admin/*` errors are JSON `{"code","hint"}`; the `hint` says what
to do.

| Code | HTTP | Meaning |
|---|---|---|
| `UNAUTHENTICATED` | 401 | no valid PSK bearer on an `/admin/*` call |
| `NOT_ADMIN` | 403 | the agent's `allow` in `agents.toml` lacks `admin` (`*` does not grant it) |
| `PAIRING_CLOSED` | 403 | no open code: press Ctrl+Shift+F10 or run `tze_hud.exe --pair`, then retry |
| `PAIR_CODE_INVALID` | 403 | wrong code; read the current one off the HUD |
| `BAD_REQUEST` | 400 | `/pair` body is not `{"agent","code"[,"admin"]}` JSON, or the agent id is not 1-32 characters of `a-z`, `0-9`, `-` |
| `NOT_INSTALLED` | 409 | `/admin/update` on a copy that is not the installed one |
| `UPDATE_FAILED` | 400, 502 | invalid request (400) or failed staging (502). Check `last_update` for asynchronous swap and handoff failures |
| `BUSY` | 429 | a screenshot, restart or update is already running |
| `UNAVAILABLE` | 503 | no display, compositor silent for 3 s, capture failed, restart or update could not start, or `/pair` could not save `agents.toml` (a new code is shown) |
| `TOO_LARGE` | 422 | the frame exceeds the screenshot size limit |
| `NO_SUCH_DISPLAY` | 404 | `/admin/screenshot?display=<i>` names no display in `/admin/status`, or one whose overlay closed since (indexes shift on hot-plug; re-read status) |

## Update

The installed Windows `dev` HUD checks public GitHub release metadata at
startup and six hours after each check finishes. A replacement waits for
handoff. Other channels, unpacked copies and custom release sources skip
these checks. The system curl contacts `api.github.com` directly without
credentials. GitHub sees the running commit SHA when comparing versions.
The requests include no local identifiers or HUD content. Each check uses
at most four requests, 128 KiB per response and 20 seconds overall.

After two consecutive checks confirm a newer build, **System → Install
update** and the tray tooltip show **Dev update available**. Each check
requires the published `dev` release and tag to agree on a descendant of
the running commit, with both the executable and signature uploaded.
The target may advance between checks. A failed, ambiguous or non-newer
result clears the notice and starts the count over. Restarting also resets
the count. Silence tells you nothing about whether the HUD is current.

Background checks never download or install a build. To install, confirm
**Install update** or request the signed update through the admin API.

`POST /admin/update` is pull-only: the HUD fetches `tze_hud.exe` and
`tze_hud.exe.minisig` for the channel from
`https://github.com/tzeusy-org/tze-hud/releases` with the system `curl.exe`
(`TZE_HUD_RELEASES_URL` overrides the base, for testing). Nothing in the request
picks a URL, path or argument. It only works on the installed copy
(`%LOCALAPPDATA%\Programs\tze_hud\tze_hud.exe`); anything else gets
`NOT_INSTALLED`.

Before any file is replaced, the exe is checked against the minisign public key
compiled into the running HUD (`app/tze_hud_app/minisign.pub`), and the signed
trusted comment `tze_hud <ref> <sha>` must name the requested channel (`dev`
for `dev`, the tag for a tag, any `v*` tag for `stable`). A tampered exe,
another key, or a build signed for another channel is refused. A release whose
sha is the running sha answers `up_to_date`. The release workflow signs
`tze_hud <channel> <sha>`, so dev builds say `dev`, not `main`.

A verified exe is staged beside the installed one, the running exe is renamed
to `tze_hud.old.exe`, the new one takes its name, and the restart handoff below
runs against it with `--updated-from <old sha>`. If the new build does not
report ready within 30 s, it is killed, the failed exe is renamed aside to
`tze_hud.failed.exe` (a locked exe may resist deletion), `tze_hud.exe` is
put back, and the old HUD keeps running. An ordinary startup cleans up parked
files only after taking the instance mutex and finding `tze_hud.exe` in place.
A handoff child leaves the parent's rollback copy alone. If the put-back fails,
`last_update.error` and the toast say to reinstall. The HTTP response remains
`202` because it acknowledges the start of the background job.
Update and restart share one in-flight flag. While either runs, the other
answers 429 `BUSY`. The new HUD toasts `Updated to dev-<sha7>`. A failure
with the previous executable in place toasts
`Update failed; still on dev-<sha7>`. Once the installed replacement serves
`/admin/status`, its `last_update` is `{"ok":true,"sha":"<running build SHA>","error":null}`.
The SHA identifies the running build. A failed attempt records `ok: false`
with a null SHA. Both `last_update.error` and **System → Install update** name
the failed step and suggest a recovery action. A failure replaces any earlier
installation message, including when rollback finishes after the request.
The direct POST error stays generic.

A compatible plain restart retains the latest failure even with agents paused.
A successful installed update replaces it with the running build's receipt.
Success receipts clear on the next plain restart. A cold launch or a restart
without compatible failure transfer starts with `last_update: null`. No update
history file is written. [Check the outcome](#verify-an-update-and-recover)
before retrying. Downloads are capped (256 MiB, 120 s per file, 5 redirects)
and curl runs with `-q`, so no
`.curlrc` can add options.

Accepted limits: `TZE_HUD_RELEASES_URL` may be plain `http` (it exists for
testing); safety then rests on the signature alone. Any validly signed build
of the same channel is accepted, including an older one, so there is no
downgrade or replay protection. The window between verifying the staged exe
and renaming it into place is open to another process running as the same
user, who could already replace the installed exe directly.

### Verify an update and recover

**Keep the running HUD open while diagnosing a failure.** Record the current
`pid` and build `sha` from `GET /admin/status` before requesting an update.
Check a successful install before restarting, while its receipt is available.

| Update response | What to check next |
|---|---|
| `200 up_to_date` | The verified build already matches. No replacement ran. A previous `last_update` can still be present. |
| `202 updating` | Save the returned `sha`. Allow for a brief disconnect, then check status with the same pairing. Confirm a new `pid`, the requested build in both `sha` and `last_update.sha`, and `last_update.ok: true`. Compare build commits, not the executable checksum. |
| `502 UPDATE_FAILED` | Check the current process and its log for a download or verification failure. |
| Other refusal | Follow the [operator error](#logs-and-operator-endpoints) for this request. A bad request, an uninstalled copy, a busy updater or a worker that could not start can leave the previous outcome unchanged. |

If the old process still answers after `202`, the handoff may still be running.
Match the latest **update failed** event in `tze_hud.log` to the attempt by
time. Use **Open log folder** in the control panel or the authenticated
`GET /admin/logs?tail=200` endpoint. Check the event's `cause` locally.
Share only the failing step and build IDs.

| Logged cause | Recovery |
|---|---|
| `Fetch` | Check connectivity and availability of both release files, then retry. |
| `Signature` or `Channel` | Stop. Confirm the executable and signature belong to the same [verified release](#download-and-verify) and the requested channel. Never run a rejected download. |
| `Io` | Check the named file operation, available space and write access to the install directory. Leave parked executables in place. |
| `Handoff` | The updater put the previous executable back. Check the replacement's startup log. If it reports a configuration error, back up the active config and correct the indicated line or unsupported key before retrying. Reinstalling preserves an existing config. |
| `RestoreFailed` | The old process may still be serving even though its executable could not be restored. Save work first. Leave the parked files alone. [Verify a fresh download](#download-and-verify), then [install it from outside the install directory](#install). Check the running build and pairing afterward. |

If neither process answers, use [the read-only doctor](#logs-and-operator-endpoints)
and the local log to distinguish a connection problem from startup failure.
A manual install can end live sessions. It does not produce a self-update
receipt.

## Restart and handoff

`POST /admin/restart` starts the same exe with the same arguments plus an
internal `--handoff 127.0.0.1:<port>:<nonce>`; nothing from the request is
used. The old instance keeps serving while the new one starts its window and
GPU. After its first frame, a replacement that supports live transfer waits
up to 10 seconds for the configured dock's display bounds before reporting
`READY` over loopback. This lets it restore rows even when monitor discovery
finishes after the first frame. If the layout never arrives, takeover fails
and the old instance stays up. Compatible builds then transfer [live MCP sessions](../api.md#mcp-tools)
through a private pipe. The snapshot is limited to 16 MiB. If the limit is
exceeded or the child cannot confirm restoration within the receipt window
(up to 2 s within the 30 s startup budget), the old HUD stays up. A failed
update also rolls the executable back. Older builds can still hand over
without transferring sessions. The first upgrade from an older HUD therefore
starts fresh.

After success the old instance shuts down cleanly (exit 0), releasing its ports and the
single-instance mutex, normally within half a second. Once its threads have
stopped, the old instance gives window, GPU and process teardown 5 s, then
terminates itself (exit 1, logged as "process teardown exceeded") so a stuck
driver cannot hold the mutex. The new instance then takes the mutex (waiting up to
35 s) and binds the gRPC and MCP ports (retrying up to 10 s). Poll
`GET /admin/status` until `pid` changes; the same PSK keeps working. The
overlay is briefly doubled and the ports are briefly unreachable during the
handover.

If the new instance exits or has not reported ready within 30 s, it is killed
and the old instance keeps running untouched; `/admin/status` shows
`last_restart` `{ok:false, error}`. Other local connections to the one-shot
handoff port (wrong nonce, junk) are ignored. The nonce is 16 random bytes.

The old instance exits after successful handoff, before the new one has
bound the ports (the two cannot hold the same
port). If the new instance then fails to bind within 10 s, it logs the error
and exits, and no instance is running until the next autostart or a manual
launch. The listening sockets are created non-inheritable so the child cannot
keep the old instance's port alive.
