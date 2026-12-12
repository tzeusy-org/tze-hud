# Claude Code session state and optional portal mirror

Report session state through the paired stdio adapter. Workspace `env` options
are independent. `TZE_HUD_MIRROR=1` shows main tool events and final replies
in a portal. See also the [five-hour usage gauge](claude-code-usage.md).

Set `TZE_HUD_TODO_PROGRESS=1` for a roster prefix like `3/7`. For ordered
updates remove `"async": true` from PostToolUse. Each successful main TodoWrite
reports only completed and total counts. Empty lists, /clear and exit erase
them. Other tools, failures and subagents leave them alone. The hook is silent.

Use an interactive Claude Code host on Linux or WSL2 with Python 3.10+.
The HUD may run on Windows. Claude Code 2.1.330 was verified against the
[official hooks reference](https://code.claude.com/docs/en/hooks) and in an
isolated scripted session using the project and user-scope stdio launchers.
Prompt-bound events require the documented `prompt_id`.

## Enable this block

Start the paired adapter in the same Claude session. Merge these settings
without overwriting other entries. Trust the workspace explicitly and use
absolute paths with separate `command` and `args` for direct execution.
Keep the SessionStart matcher as shown. Avoid `asyncRewake`, decisions and model
calls. Only synchronous main-session PostToolBatch returns HUD answers as
`additionalContext` (see Reply delivery). Older blocks need the Notification
entry for permission, input and idle signals.

<!-- example: partial -->
```json
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/absolute/path/to/python3",
            "args": [
              "/absolute/path/to/tze-hud/.claude/skills/hud-projection/scripts/portal_hook.py"
            ],
            "timeout": 2
          }
        ],
        "matcher": "^(startup|resume|clear)$"
      }
    ],
    "UserPromptSubmit": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/absolute/path/to/python3",
            "args": [
              "/absolute/path/to/tze-hud/.claude/skills/hud-projection/scripts/portal_hook.py"
            ],
            "timeout": 2
          }
        ]
      }
    ],
    "PreToolUse": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/absolute/path/to/python3",
            "args": [
              "/absolute/path/to/tze-hud/.claude/skills/hud-projection/scripts/portal_hook.py"
            ],
            "timeout": 2,
            "async": true
          }
        ],
        "matcher": "*"
      }
    ],
    "PostToolUse": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/absolute/path/to/python3",
            "args": [
              "/absolute/path/to/tze-hud/.claude/skills/hud-projection/scripts/portal_hook.py"
            ],
            "timeout": 2,
            "async": true
          }
        ],
        "matcher": "*"
      }
    ],
    "PostToolUseFailure": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/absolute/path/to/python3",
            "args": [
              "/absolute/path/to/tze-hud/.claude/skills/hud-projection/scripts/portal_hook.py"
            ],
            "timeout": 2,
            "async": true
          }
        ],
        "matcher": "*"
      }
    ],
    "PostToolBatch": [{
      "hooks": [{
        "type": "command",
        "command": "/absolute/path/to/python3",
        "args": ["-I", "-S", "/absolute/path/to/tze-hud/.claude/skills/hud-projection/scripts/reply_hook.py"],
        "timeout": 2
      }]
    }],
    "Notification": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/absolute/path/to/python3",
            "args": [
              "/absolute/path/to/tze-hud/.claude/skills/hud-projection/scripts/portal_hook.py"
            ],
            "timeout": 2,
            "async": true
          }
        ],
        "matcher": "^(permission_prompt|idle_prompt|elicitation_dialog)$"
      }
    ],
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/absolute/path/to/python3",
            "args": [
              "/absolute/path/to/tze-hud/.claude/skills/hud-projection/scripts/portal_hook.py"
            ],
            "timeout": 2,
            "async": true
          }
        ]
      }
    ],
    "SessionEnd": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/absolute/path/to/python3",
            "args": [
              "/absolute/path/to/tze-hud/.claude/skills/hud-projection/scripts/portal_hook.py"
            ],
            "timeout": 2
          }
        ]
      }
    ]
  }
}
```

## Events and privacy

| Event | Adapter behavior |
|---|---|
| UserPromptSubmit, or a tool event in an open prompt | Report working |
| Main PreToolUse AskUserQuestion | Report blocked with reason question |
| Notification permission_prompt or elicitation_dialog | Report blocked with reason permission or input and remember the asker |
| Main completion of AskUserQuestion, or a later tool call from the remembered permission/input asker | Resume working |
| Main Stop or Notification idle_prompt | Report done |
| SessionEnd and SessionStart during /clear | Clear the old mirrored portal and keep the MCP scope |
| SessionEnd on exit, EOF, or a clean shutdown signal | Release the MCP scope and its owned content |

The mirroring hook accepts up to 64 KiB of JSON on stdin and emits one
normalized packet of at most 16 KiB. The PostToolBatch reply entry reads stdin
to EOF without parsing it, refuses any payload containing `"agent_id"`, and
copies nothing from it. It drops raw tool inputs and results, command
descriptions, cwd, transcript names, and notification message text. Known
tool names become fixed labels. The optional mirror displays main-session
tool events and the final reply. It removes escape and control characters from
final replies, rejects recognized credential forms and truncates at an
8 KiB UTF-8 boundary. Keep secret final replies out of sessions with the
mirror enabled.

## Transport and ordering

The hook and adapter find the socket by their immediate Claude parent PID.
The path is `$XDG_RUNTIME_DIR/tze-hud/claude-<pid>.sock` when the runtime
directory belongs to the user, with `~/.cache/tze-hud/run` as the fallback.
The adapter checks ownership and private modes. Both ends verify that the
peer has the same Unix UID. State and mirror events use one nonblocking
connect and send, then exit silently. The main-session PostToolBatch hook asks
once for owner replies and waits at most 15 ms. Only the adapter worker uses
the paired credential for a HUD request. The design uses one adapter per
session and leaves idle connections alone: the reply lane reads only during an
active main turn.

The adapter keeps prompt boundaries, activity and mirror ordering in memory.
It drops late tool events for closed prompts and replaces a running tool
stage only with a terminal stage. It coalesces queued updates on a bounded
HTTP lane beside the four model-call slots, the independent card lane and the
reply lane.
The mirror renews
a finite `hud_hold(ttl_ms=600000)` after a successful publish when the last
acknowledged hold is at least 60 seconds old. A failed delivery can leave an
already accepted request visible until its hold expires or the scope ends.

## Hook cards

Hook consumers can call
`portal_hook.request_card(kind, title, body, actions, timeout_ms=..., ttl_ms=..., reject_clipped=False)`
from the same Claude session. Use `question`, `permission`, or `nudge` and one
to four action labels. The call has a one-second acceptance window, including
the first card's sibling initialization, and returns a dictionary with `end`.
Leave `ttl_ms` out to use the HUD's configured answer window.
An `answer` includes the zero-based action `index`. Other outcomes are
`dismissed`, `expired`, `cancelled`, `superseded`, `clipped`, and `error`.
Setting `reject_clipped=True` skips waiter admission, supersedes any prior
waiter of that kind, queues an immediate keyed clear, and returns `clipped`
whenever `hud_publish` reports any clipped field. A caller that
disconnects before an answer requests one keyed clear. The adapter also
attempts a keyed clear for an unconfirmed question or nudge publication.
The caller owns its terminal fallback and timeout. Hook cards fall back
to the terminal until the adapter holds a session scope.

The adapter publishes under a sibling scope with the primary session's
caption and reads only the sibling's input while a card is live. Model
polling stays on the primary scope. A new card of the same kind supersedes its
waiter. Under option D, a late human × or keyed clear may cancel the
replacement. Only its own callback nonce can answer it. If the notification
zone remains held past a deadline, the wait extends to the zone's reported
expiry plus 250 ms. This includes a held or frozen card and may keep a waiter
pending behind another live kind until the zone empties or the caller times
out. Once the zone empties, the adapter checks for an already accepted press
before reporting expiry. Cancelled questions fall through to the terminal and cancelled nudges
stay silent.

## Reply delivery

Verified on Claude Code 2.1.332: the synchronous main-session `PostToolBatch`
hook (`reply_hook.py` under `python3 -I -S`) delivers pending portal replies,
typed card answers, card presses (`(pressed)`) and human × dismisses
(`(dismissed)`) inline (up to 2 KiB / 8 items per batch; replies over 2 KiB
arrive once as a 512-byte preview and stay in `hud_input`; displaced receipts
stay in `hud_input`). Confirmed items are ACKed by the adapter; subagents,
unscoped sessions and idle sessions get nothing. `SKILL.md:66` ("A silent
portal degrades after 30 s") stays true outside an armed reply-lane wait.

## Roster instructions

Set `TZE_HUD_ROSTER_REPLY=1` for both the paired stdio adapter and the
PostToolBatch hook, with main presence enabled. The roster hook checks the
session and prompt IDs locally against the adapter's expected pair. Missing,
duplicate or mismatched IDs decline delivery. After the first main reply hook,
hover an active session, press **Reply**, type one line (512 UTF-8 bytes)
and press **Send**. Esc cancels. **Queued** means the next eligible hook
can collect the line. Waiting pauses delivery. End of turn, /clear and
disconnect discard it. Sending never wakes a session.

## Verification and remaining acceptance

Production-path tests cover silent delivery, runtime path and peer checks,
ordering, isolated scopes, model capacity, cleanup and re-initialization.
The live Claude Code PID check compares the adapter with SessionStart, main
PreToolUse, subagent PreToolUse and a permission Notification in both launcher
forms. The overhead gate times 200 invocations per event on the hook host,
with p95 below 50 ms and a recorded maximum. Paired owner visualization still
requires the separate mirrored portal acceptance.

## Permission prompts (opt-in)

Any paired Linux/WSL2 Claude Code session can opt in to answering single-line
permission prompts from a HUD card (`TZE_HUD_MIRROR=1` not required). This hook
holds two narrow owner-signed exceptions to the default rules above: it emits
`PermissionRequest` decision JSON (`hud-x38zn.2`) and reads
`tool_input` solely for a bounded summary (`signoff-2026-12-07-permission-prompt-trust = A`);
default presence hooks stay silent and drop `tool_input`. Verified on Claude
Code `2.1.333` (Linux): stdin omits `tool_use_id`, stdout `hookSpecificOutput.decision`
accepts `allow`/`deny`, empty stdout + exit `0` keeps the terminal prompt open,
`timeout` is in seconds (`SIGTERM`), and `statusMessage` is accepted.

<!-- example: partial -->
```json
{
  "hooks": {
    "PermissionRequest": [{
      "hooks": [{
        "type": "command",
        "command": "/absolute/path/to/python3",
        "args": ["/absolute/path/to/tze-hud/.claude/skills/hud-projection/scripts/permission_hook.py"],
        "timeout": 120,
        "statusMessage": "Waiting for HUD permission decision..."
      }]
    }]
  }
}
```

Cards offer one-shot `Allow`/`Deny` only (no persistent allow rules) and fail
closed to the terminal on any error, `×`, timeout, or unsafe input. Before IPC,
`permission_hook.py` rejects credentials anywhere in `tool_input` (strings, dict
`k=v`, URL userinfo, `Authorization: Basic`), `Bash` `dangerouslyDisableSandbox`,
multiline/ANSI/control/BiDi characters (no stripping), nested non-scalar MCP
args, or text over `title <= 64`/`body <= 160`. It omits `ttl_ms` (inheriting
the HUD `60 s` answer window, `+5 s` press grace, lock-freeze), sets
`reject_clipped=True` to clear clipped cards, caps wall time via `--max-wait-s`
or `TZE_HUD_PERMISSION_MAX_WAIT_S` (default `105 s`, `5..330 s`; keep `<= timeout - 15`),
and traps `SIGTERM`/`SIGINT` to clear live cards. Remove `PermissionRequest` to disable.

## AskUserQuestion choice cards (opt-in)

The same paired Linux/WSL2 session can collect Claude Code's single-select
answers on the HUD. Start the [paired stdio adapter](#enable-this-block) and
append this separate synchronous entry to your `PreToolUse` list. This
owner-approved entry (`hud-bz9bv.3`) returns a
[Claude Code tool answer](https://code.claude.com/docs/en/hooks#tools-that-require-user-interaction)
only after all the selections arrive. It uses the session's sibling card lane
with the adapter's existing permissions and does not require the portal mirror.

<!-- example: partial -->
```json
{
  "hooks": {
    "PreToolUse": [{
      "matcher": "AskUserQuestion",
      "hooks": [{
        "type": "command",
        "command": "/absolute/path/to/python3",
        "args": ["/absolute/path/to/tze-hud/.claude/skills/hud-projection/scripts/hud_ask.py"],
        "timeout": 1260,
        "statusMessage": "Answer on the HUD, or wait for the terminal prompt"
      }]
    }]
  }
}
```

Single-line questions appear in order with up to four buttons. Descriptions, previews
and free-text answers are available in the terminal. A multi-select,
unsupported, or malformed question sends the whole call to the terminal.
If a card is clipped, dismissed by ×, superseded, or unavailable, the
terminal asks all the questions again, including any already answered on
the HUD. Another session's cards remain independent.

The hook gives each card one second for admission. Its local deadline is
the HUD-reported answer window plus five seconds for a press in progress,
measured from the start of the request. This wall-clock cap also applies
when the HUD freezes or defers a card while you're away. Hidden notifications
can consume the same window with only the hidden-content pill visible.
Remove just the `AskUserQuestion` entry to disable this hook.

## One-tap idle nudges (opt-in)

Append this separate `Notification` entry alongside the existing
[session state hooks](#enable-this-block). The session's paired stdio adapter
uses the existing Stop hook to match the idle notice to the last completed
main prompt. Portal mirroring is optional. Claude Code 2.1.340 was verified to
wake the same interactive session when a genuine `idle_prompt` hook with
`asyncRewake` exits 2. The nudge hook uses that path under the owner-approved
exception (`hud-o4ixb.2`).

<!-- example: partial -->
```json
{
  "hooks": {
    "Notification": [{
      "matcher": "idle_prompt",
      "hooks": [{
        "type": "command",
        "command": "/absolute/path/to/python3",
        "args": ["/absolute/path/to/tze-hud/.claude/skills/hud-projection/scripts/hud_nudge.py"],
        "asyncRewake": true,
        "timeout": 630
      }]
    }]
  }
}
```

Claude sends this notice roughly a minute after it finishes, while you
haven't typed and no background agent is running. The card title combines
a short session fingerprint and the project label, so sessions in the same
checkout have distinct titles. The card body can show up to 120 characters
of the safe first line of the reply. Its snippet stays in memory. Admission has a
one-second budget and the card gets a ten-minute lifetime. A press sends
the selected instruction as a system reminder to that session. The card
takes no additional model work, and the selected instruction wakes Claude
to continue.

| Button | Instruction |
|---|---|
| Keep going | Continue with the next step of your plan. |
| Verify | Run the project's checks and fix what fails. |
| Wrap up | Summarize what changed and what is left, then stop. |
| Open a PR | Commit your work on a new branch, open a pull request, then run `hud_pr.py hold <number>`. Do not merge. |

To customize the buttons, create `~/.config/tze-hud/nudges.toml` as an
owner-owned regular file with mode `0600`. Each `[[nudges]]` row has a
`label` (up to 16 characters) and an `instruction` string. Supply one to
four unique labels in display order. Python 3.11+ can load this file with
the standard library. Python 3.10 can load it with `tomli` installed. An
unsafe or malformed file produces a content-free diagnostic and no card.
An absent file uses the built-in choices.

Prompt submission, a new main tool call, or session exit cancels the nudge
before a press is delivered. Dismissal, expiry, replacement, and failed
delivery also leave Claude idle. Under option D, a queued × or delayed clear
may cancel the next nudge with the same key. An old callback cannot select
its instruction. A prompt and an already delivered press may both reach Claude.
This hook is for main interactive sessions. Claude tears down the
background hook when a print-mode session exits. Remove this
`idle_prompt` entry to disable nudges.

## Disable

Remove these hook entries to stop session state updates, or remove
`TZE_HUD_MIRROR` from the workspace settings to keep state updates with the
portal mirror disabled. The adapter tears down its private socket and
ends its scope on exit.

## Held pull requests

`hud_pr.py` runs on the Linux or WSL agent host with Python 3.10+, an authenticated
`gh`, and a paired HUD. From this checkout:

```sh
python3 .claude/skills/hud-projection/scripts/hud_pr.py hold 123
python3 .claude/skills/hud-projection/scripts/hud_pr.py list
python3 .claude/skills/hud-projection/scripts/hud_pr.py release 123
```

`hold` adds `owner-merge` and starts one detached watcher. Pass
`--review-url https://example.com/review/123` to use a specific HTTPS review
page. Run `hold` again to change the next card's Review link or re-arm an
exited watcher. When multiple HUDs are paired, set `HUD_HOST` to select one.
Without a selected pairing, `hold` still labels the PR and reports
`no HUD pairing: no card`. The fleet and agent sessions skip labelled PRs.

When a held PR targeting `main` passes its required checks, the watcher can
show a ten-minute card captioned `PR #123`. Review opens the page and keeps
the card. Merge re-checks the label and asks GitHub to enqueue the exact
commit shown by the card. A push can make that request fail, and the watcher
reports the failure before watching the current head. Later, ×, and expiry
bring the card back after an hour if the same head is still green and held.

`list` shows open held PRs and their local status, including the UTC return
time after Later. A watcher stops on merge, closure, release, successful
queueing, or after 24 hours. A queue outcome stays up for up to 15 seconds
within that window. `release` removes the label and stops the local watcher,
which releases its card's HUD session. A hard-killed watcher's card
expires by its TTL. State and logs are private files under
`${XDG_STATE_HOME:-~/.local/state}/tze-hud/hud_pr/`.
