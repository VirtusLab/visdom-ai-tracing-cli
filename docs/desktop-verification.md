# Verifying the desktop surface by hand

`visdom` can open Claude Desktop instead of the terminal agent (`surface = "desktop"`). What the
app does with hooks, settings and its environment is the vendor's and can change between releases,
so these checks are run on a real machine before a release that touches the desktop surface. Each
needs a person at the app's window. Record the run at the bottom.

When looking at an agent process's environment, print variable **names**, or the named variables
below only. The environment holds the developer's sign-in token.

## Checks

1. **How the app starts Claude Code.** Open a Code session on a repository where `visdom init` was
   run, send one prompt, and while it runs find the app's Claude Code process:
   - Linux: `pgrep -af "Claude/claude-code"`; macOS: `pgrep -lf "Claude/claude-code"`.
   - Expected: the arguments contain `--setting-sources=user,project,local`.
   - Record `CLAUDE_CODE_ENTRYPOINT` and `PATH` of that process
     (Linux: `tr '\0' '\n' < /proc/<pid>/environ | grep -E '^(PATH|CLAUDE_CODE_ENTRYPOINT)='`;
     macOS: `ps eww -p <pid> | tr ' ' '\n' | grep -E '^(PATH|CLAUDE_CODE_ENTRYPOINT)='`).
   - Expected: `CLAUDE_CODE_ENTRYPOINT=claude-desktop`. Is the directory holding `visdom` on `PATH`?
   - Do this once with the app started from its icon (quit it fully first), and note that: an app
     started from a terminal has that terminal's `PATH`.
2. **The session is traced.** After the prompt: `.visdom/sessions/<session id>/` exists in the
   repository, and the session appears on the tracing server. Then repeat with the hooks only in
   the project's `.claude/settings.json` (move the user-level `visdom trace` hooks out of
   `~/.claude/settings.json` for the test, and put them back).
3. **Bazaar.** In the session, ask the agent which MCP servers it has. Expected: the bazaar server
   is connected.
4. **macOS and Windows: `claude --desktop`.** In a repository, in a terminal: `claude --desktop`.
   Does it start a new session in that directory, or only bring the app forward? Then
   `claude --desktop --continue`.
5. **Linux: the link.** With the app closed: `xdg-open "claude://code/new?path=<absolute dir>"`.
   Is that folder selected for the new session? Does `xdg-open` return while the app runs?
6. **`visdom` itself.** With `surface = "desktop"`: `visdom` opens the app and ends with one of its
   three closing lines; `visdom --mode gateway --billing subscription` refuses and names
   `--billing project`;
   `visdom doctor --surface desktop` reports the app, the hook path, and whether a desktop session
   was traced.

## Checks for gateway mode (VIS-1396)

The app reaches a gateway through its third-party inference configuration, which `visdom` writes
and a person imports. What follows is the vendor's behaviour and must be seen on a real machine.
Print variable names only, plus the values of `ANTHROPIC_BASE_URL`, `CLAUDE_CODE_ENTRYPOINT` and
`CLAUDE_CODE_USE_*`.

G1. **Import.** `visdom desktop config`, then the steps it prints. Does the app come up in
    third-party mode and list the models? Record the shape of
    `<app data>/Claude-3p/configLibrary/_meta.json` and `<id>.json` (key names only): `visdom`
    reads them to say what the app is configured for, and reports "cannot tell" on a shape it
    does not know.
G2. **The key helper.** Is `visdom gateway-key …` run by the app? With which working directory,
    `HOME`, `PATH` and `CLAUDE_HELPER_CONTEXT`? (A wrapper script that logs names is enough.)
G3. **A Code session.** Do the `visdom trace` hooks fire (`.visdom/sessions/<id>/`)? Which
    variables does the Claude Code process have (names; the three values above), and which
    options? This decides whether a hook can record "this desktop session used the gateway".
G4. **The gateway.** Does a prompt get an answer through the real gateway, including the
    small-model calls? Which model names are asked for? Does the gateway's record show the key's
    owner and project?
G5. **The Chat tab.** Does it answer? (Informative.)
G6. **The link.** With the app in third-party mode: `claude://code/new` opens it?
G7. **Back.** After `visdom desktop reset` and its steps: the Anthropic sign-in works and the
    earlier sessions are there.
G8. **`visdom` itself.** `visdom --surface desktop --mode gateway`: before the import exit 3 and
    "NOT on the AI Gateway yet"; after it exit 0 and "configured for the AI Gateway project";
    in a repository of another project the warning. With the app's key helper made to fail
    (`visdom logout`): exit 1, "was not opened … CANNOT get an AI Gateway key", no app window. `visdom doctor --surface desktop --mode
    gateway`: `desktop.gateway_config` and `desktop.gateway_helper`.

### Not verified (as of the VIS-1396 pull request)

- **G1–G7 have not been run on any platform.** Until G1 is run, the shape `visdom` expects of the
  app's own store is the documented flat keys plus a guess at how `_meta.json` names the applied
  configuration; an unknown shape gives "cannot tell", not a wrong answer.
- **macOS**: reading the managed preferences (`plutil` on
  `/Library/Managed Preferences/[<user>/]com.anthropic.claudefordesktop.plist`), the app data
  directory (`~/Library/Application Support/Claude-3p`), opening by `open claude://code/new`.
- **Windows**: reading the policy keys (`reg query HKLM|HKCU\SOFTWARE\Policies\Claude`), the app
  data directory (`%APPDATA%\Claude-3p`, which a packaged install may redirect),
  `inferenceCredentialHelperWindows`, opening by `cmd /C start "" claude://code/new`.
- Whether a desktop session can be *seen* to have used the gateway: nothing records it yet, so
  `visdom` says "configured", never "went through".

## Runs

### 2026-11-26 — Fedora 42, Claude Desktop 6.28899.6 (unofficial build), bundled Claude Code 2.1.330, terminal Claude Code 2.1.332

Before any product code; checks 1–3 and part of 5.

| Check | Result |
|---|---|
| 1 | `--setting-sources=user,project,local`. `CLAUDE_CODE_ENTRYPOINT=claude-desktop`. `PATH` not representative: the app had been started with `xdg-open` from an agent's shell and inherited its environment, including that shell's session variables. Not yet run from the icon. |
| 2 | Hooks fired (SessionStart, PreToolUse, PostToolUse, Stop; all exit 0); session state written; nothing queued. Not confirmed on the server. Project-only hooks not tested. |
| 3 | Bazaar tools were available in the session. |
| 4 | Not applicable. On Linux `claude --desktop` exits 1: "--desktop isn't available on this platform. It works on macOS and Windows (x64)." Without a terminal it exits 1 on any platform. |
| 5 | The link started the app; `xdg-open` did not return while the app ran. Whether `path` selected the folder was not observed. |
| 6 | Not built yet. |

macOS: not run.

### 2026-11-27 — Fedora 42, Claude Desktop 6.28899.6 (unofficial build), bundled Claude Code 2.1.330, `visdom` built from this branch

Check 6, and the opener's side of 1 and 5. Nobody was at the app's window: no prompt was sent.

| Check | Result |
|---|---|
| 1 | Not rerun from the icon. The app started by `visdom --surface desktop` from inside an agent's shell had no `VISDOM_*`, `TRACEVAULT_*` or `CLAUDE*` variable in its environment (names listed from `/proc/<pid>/environ`), and ran in its own session, not the terminal's. |
| 2, 3 | Not rerun. |
| 5 | `visdom` opens `claude://code/new` with no parameter: the vendor documents `q` and the `ssh_*` parameters for that link and none for a local folder, and none was found in the app. `visdom` returned after 2 s with the app running. |
| 6 | `visdom --surface desktop`: "opened Claude Desktop; sessions there are traced by hooks. Choose this folder in the app: …", exit 0. `--mode gateway`: refused, names VIS-1396, exit 1. `-- --model x`: refused by name, exit 1. `visdom doctor --surface desktop`: app installed, CLI found, `visdom` on the login shell's `PATH`, bundled Claude Code 2.1.330, best effort on Linux; before the open "no desktop session has been traced yet", after it "Claude Desktop was opened at … and no traced session has been seen since". |

Still open: a prompt sent in a session of an app started from its icon, then `visdom doctor
--surface desktop` showing "a desktop session was traced at …" (needs the `visdom` on the app's
`PATH` to be this build). macOS and Windows: not run.
