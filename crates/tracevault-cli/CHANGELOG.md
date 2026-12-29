# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.29.19](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.18...v0.29.19) - 2026-12-29

### Added

- *(login)* reuse the last server URL when --server-url is omitted (VIS-1373)

### Fixed

- *(login)* fall back to an existing login's server and keep it on logout (VIS-1373)

## [0.29.18](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.17...v0.29.18) - 2026-12-22

### Fixed

- *(repo)* do not print the session id when binding it to a repo (VIS-1621)
- *(project)* do not print the session id when resetting its project binding (VIS-1621)
- *(status)* name every stored, unused user-level default; cover session reset (VIS-1621)
- *(attribution)* user-level defaults apply only on a machine marked for them (VIS-1621)

## [0.29.17](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.16...v0.29.17) - 2026-12-17

### Added

- *(auth)* auth token --json says who is logged in (VIS-1594)

### Fixed

- *(auth)* report the email of the session the token is of (VIS-1594)

## [0.29.16](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.15...v0.29.16) - 2026-12-09

### Added

- *(check)* send the pushed ranges with the policy check (VIS-1500)

### Fixed

- *(check)* send no partial changed_paths when a pushed range cannot be diffed (VIS-1500)

### Other

- *(check)* cover the path union of a multi-ref push (VIS-1500)

## [0.29.15](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.14...v0.29.15) - 2026-12-09

### Added

- *(login)* log in to the suite's Control Plane (VIS-1499)

### Fixed

- *(login)* no tracing token or setup without a tracing server
- *(login)* close the remaining paths for a login without tracing
- *(login)* keep a login without tracing away from other servers

## [0.29.14](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.13...v0.29.14) - 2026-12-07

### Fixed

- *(visdom)* `visdom endpoints` finds the named server without a usable login

## [0.29.13](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.12...v0.29.13) - 2026-12-01

### Added

- *(auth)* add the auth token command
- *(auth)* resolve and render the token for other programs
- *(auth)* report the expiry of a handed-out bearer token

### Other

- *(auth)* pin visdom auth token at the process level

## [0.29.12](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.11...v0.29.12) - 2026-12-01

### Added

- warn about a newer visdom in init; tracevault's deprecation is a warning

## [0.29.11](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.10...v0.29.11) - 2026-12-01

### Other

- ship `visdom` 1.4.0 in the release archives and the Homebrew formulae (no change to `tracevault` itself)

## [0.29.10](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.9...v0.29.10) - 2026-11-30

### Added

- sessions not started by visdom are told about Visdom's tools by the session-start hook
- *(visdom)* doctor verifies a desktop setup and shows whether a desktop session was traced

### Fixed

- *(visdom)* desktop checks after review

## [0.29.9](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.8...v0.29.9) - 2026-11-27

### Other

- ship `visdom` 1.2.0 in the release archives and the Homebrew formulae (no change to `tracevault` itself)

## [0.29.8](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.7...v0.29.8) - 2026-11-25

### Fixed

- *(stream)* the unsent rest of a claim is cut in place, an adopted claim belongs to its new queue, flush leaves lines where the sweep looks
- *(stream)* flush sends what transcripts still hold, a 413 keeps its record, claims count against the bound
- *(stream)* adoption takes the queues' locks, an interrupted compaction is finished, a claim being read is not abandoned
- *(stream)* queue writes are ordered with claims, one hook at a time reads the transcript, flush finds a claimed queue
- *(stream)* what is queued is never held only in memory, and hooks do not undo each other
- *(stream)* a transcript line is queued once, and the queue is bounded and read a record at a time

## [0.29.7](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.6...v0.29.7) - 2026-11-24

### Added

- *(visdom)* run as visdom, nothing the CLI says or installs names tracevault (VIS-1297)
- *(visdom)* what visdom init installs calls visdom trace, not tracevault (VIS-1297)
- keep files under .visdom/ and visdom/, still reading the tracevault ones (VIS-1297)
- *(visdom)* init asks what to set up, and sets all of it up for a machine or a workspace (VIS-1297)

### Fixed

- *(visdom)* the earlier GSD registration goes only after the new one is in; tests for the new variables (VIS-1297)
- *(visdom)* only the hooks init installs are ours, and a git hook block ends where its own lines end (VIS-1297)
- a moved file appears whole or not at all, and one that changed meanwhile stays (VIS-1297)
- relocation writes into a newly created file instead of hard-linking, and leaves symbolic links alone (VIS-1297)
- context edits keep .visdom ignored, relocation never replaces a new file, a legacy login that cannot be removed is an error (VIS-1297)
- legacy context is read file by file and never written; legacy sessions are caught up and counted (VIS-1297)
- name the login file where it is (VIS-1297)
- *(stream)* the capture hook still takes the marker visdom 1.0.0 sets (VIS-1297)
- *(visdom)* the gateway marker names the agent that was routed (VIS-1297)

### Other

- require tempfile 3.15, the first release without AIKIDO-2025-10003 (VIS-1297)

## [0.29.6](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.5...v0.29.6) - 2026-11-23

### Added

- *(stream)* the capture hook records nothing for a gateway session (VIS-1297)

### Fixed

- *(visdom)* only an agent visdom routed through the gateway goes uncaptured (VIS-1297)

## [0.29.5](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.4...v0.29.5) - 2026-11-19

### Added

- *(cli)* expose hook detection and optional bazaar URL for visdom (VIS-1297)

### Fixed

- *(visdom)* keep an MCP entry's scope on repair; never apply on EOF; no prompts under --yes (VIS-1297)

### Other

- *(cli)* move tracevault command surface into the library (VIS-1297)

## [0.29.4](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.3...v0.29.4) - 2026-11-13

### Added

- *(stream)* infer the repo per event in project-only sessions (VIS-1258)
- *(project)* directory-scoped project binding via `init --workspace` (VIS-1256)

### Fixed

- *(stream)* read OpenCode's filePath and GSD's path for the touched checkout; test a refused inferred send (VIS-1258)
- *(stream)* infer within the workspace project tier too; check reads the recorded inference (VIS-1258)
- *(stream)* a failed parallel lookup never replaces an inferred repo (VIS-1258)
- *(stream)* keep buffered events' targets, no cwd repo for files outside git, lock session-state writes (VIS-1258)
- *(init)* honour an explicit TRACEVAULT_API_KEY with --server-url; test init --workspace through the binary (VIS-1256)
- *(flush)* read the workspace tier from the hook's origin root, not the anchored session dir (VIS-1256)
- *(init,migrate)* upgrade only exact earlier workspace blocks; keep the name over an invalid project_id (VIS-1256)
- *(init)* guard --server-url against the credential's server, migrate in --global, upgrade the workspace block (VIS-1256)
- *(session)* count anchored sessions in check's fallback and in catch-up (VIS-1257)
- *(session)* match anchored sessions by every worktree they ran in (VIS-1257)
- *(session)* find anchored sessions from the checkout they worked in (VIS-1257)
- *(stream)* anchor a session's dir to where it started (VIS-1257)
- *(stream)* adopt a project-only queue without a window that can lose it; test inline records across a repo switch (VIS-1255)
- *(stream)* buffer refused project-only sends, adopt their queue on repo switch, report project-only recording (VIS-1255)

### Other

- *(stream)* reproduce session-dir split when cwd moves umbrella -> child repo (VIS-1257)

## [0.29.3](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.2...v0.29.3) - 2026-11-05

### Added

- *(amp)* inject agent policies into Amp threads
- *(amp)* fall back to AMP_CURRENT_THREAD_ID for the session id
- *(amp)* tracevault init --agent amp with a bundled Amp capture plugin

### Fixed

- *(amp)* bound agent.start's wait; keep a late policy answer for the next turn
- *(amp)* log a failing tracevault run; test the spawn timeout and dispose deadline
- *(amp)* keep context appended to the prompt; test overlapping events

### Other

- *(amp)* real CLI e2e for an Amp thread's policies and repo switch
- *(amp)* run Node by its absolute path
- *(amp)* the prompt is the value of amp -x, so it comes before --plugin-ready-timeout

## [0.29.2](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.1...v0.29.2) - 2026-10-29

### Added

- *(session-start)* catch-up sweep for unsent cost-state reports
- *(stream)* SessionEnd hook sends Claude Code's final cost-state
- *(telemetry)* Claude Code telemetry on by default, opt-out, and auto-enable on upgrade

### Fixed

- *(catch-up)* leave the session id out of the sweep's error line
- *(catch-up)* count only sessions sent toward the per-run cap
- *(catch-up)* send only under the attribution the session recorded; bound discovery by the deadline
- *(catch-up)* stay inside the SessionStart timeout, bound the scan, keep old sessions' attribution
- *(telemetry)* record a pre-existing helper interval as the user's; clean up after a removed endpoint
- *(telemetry)* opt-out ignores our inherited endpoint, keeps a user's interval; scan every hook file
- *(telemetry)* lock opt-out against the upgrade step, guard default init, refresh worktree hooks

## [0.29.1](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.29.0...v0.29.1) - 2026-10-28

### Added

- *(stream)* send Claude Code subagent transcripts under the parent session
- *(hooks)* bind an unbound session to its checkout's repo automatically

### Fixed

- *(stream)* cap queued-event retries in flight and write subagent offsets atomically
- *(stream)* give up a hook request past its budget plus 2 s and queue it
- *(stream)* final hooks wait for a busy subagent file instead of skipping it
- *(stream)* serialize each subagent file's sweep across concurrent hooks
- *(repo)* keep the reset line unchanged; explain auto-binding on its own line
- *(hooks)* bound auto-binding by the hook budget; let reset/switch win a race
- *(status)* check local repo_id before auth; server target follows subagent override
- *(status)* report what the capture hook actually does (VIS-1047)
- *(cli)* keep unchanged config fields verbatim on save; test context source (VIS-1046)
- *(cli)* keep the existing config when re-running init (VIS-1046)
- *(cli)* redo the hook merge when the file changes underneath; exact ownership prefix (VIS-1044)
- *(cli)* give each hook install its own temp file (VIS-1044)
- *(cli)* keep hook file permissions and symlinks, refuse a null file (VIS-1044)
- *(cli)* keep foreign hooks on every init and converge ours (VIS-1044)
- *(cli)* refuse per-repo init without credentials; exit 1 on init errors (VIS-1045)

### Other

- Merge pull request #73 from VirtusLab/VIS-1078-subagent-transcripts
- *(subagents)* drop internal figures from the module comment
- *(status)* a new workspace-mode session is bound from its checkout's remote
- *(hooks)* session-start answers in time when the lookup or policy fetch stalls
- *(cli)* assert the rendered --help of init, hook commands and context show
- *(cli)* fix stale --help texts for context show, init and hook commands
- *(cli)* keep init re-run tests hermetic; cover env URL hint and untouched files (VIS-1045)

## [0.29.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.28.4...v0.29.0) - 2026-10-26

### Other

- stop splitting sessions across duplicate repo records and dropping large transcript batches ([#63](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/63))
- [**breaking**] relicense the CLI as proprietary ([#61](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/61))

## [0.28.4](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.28.3...v0.28.4) - 2026-10-12

### Added

- *(protocol,cli)* record each session's billing mode (VIS-748) ([#59](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/59))

## [0.28.3](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.28.2...v0.28.3) - 2026-09-23

### Added

- *(project)* declared project attribution, client side (VIS-305) ([#54](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/54))

### Fixed

- *(cli)* project status matches ingest, and a refused project-scoped send is an error (VIS-316) ([#53](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/53))
- *(cli)* warn when a repo-pinned server_url disagrees with the saved login ([#51](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/51))
- *(init)* warn that Codex hooks do not fire until hook trust is granted ([#49](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/49))

## [0.28.2](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.28.1...v0.28.2) - 2026-08-20

### Fixed

- *(status)* report unbound-on-both-axes as an error and show project attribution (VIS-158) ([#45](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/45))

## [0.28.1](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.28.0...v0.28.1) - 2026-08-20

### Fixed

- *(stream)* ingest repo-less sessions against the project endpoint ([#43](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/43))

## [0.28.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.27.0...v0.28.0) - 2026-08-12

### Added

- *(check)* send the pushed file list as changed_paths (VIS-123) ([#41](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/41))

## [0.27.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.26.0...v0.27.0) - 2026-08-06

### Added

- *(cli)* sign in with the Keycloak device flow and self-refresh the token (VIS-40) ([#39](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/39))

## [0.26.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.25.0...v0.26.0) - 2026-07-23

### Other

- Revert "Revert "Single-tenant collapse — CLI (drop orgs) ([#35](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/35))" ([#36](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/36))" ([#37](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/37))

## [0.25.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.24.0...v0.25.0) - 2026-07-22

### Added

- *(cli)* Phase 4B — hook/stream project attribution (part of #306) ([#32](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/32))
- *(cli)* Phase 4A — project binding & resolution (part of #306) ([#31](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/31))
- *(cli)* Phase 2e — remote-aware repo resolution ([#30](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/30))
- *(cli)* OpenCode agent support — init --agent opencode + bundled plugin + fileless inline capture ([#29](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/29))
- *(cli)* GSD (pi) agent support — init --agent gsd + extension + gsd-tagged streaming ([#27](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/27))

### Other

- *(cli)* drop dead multi-project-refusal warning (server no longer 409s on multi-project ingest) ([#34](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/34))
- Revert "Single-tenant collapse — CLI (drop orgs) ([#35](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/35))" ([#36](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/36))
- Single-tenant collapse — CLI (drop orgs) ([#35](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/35))

## [0.24.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.23.3...v0.24.0) - 2026-07-13

### Added

- *(cli)* Codex CLI agent support (init --agent codex + codex-tagged streaming) ([#24](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/24))

## [0.23.3](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.23.2...v0.23.3) - 2026-07-09

### Other

- update Cargo.lock dependencies

## [0.23.1](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.23.0...v0.23.1) - 2026-07-09

### Added

- *(cli)* derive org from credential in repo switch when unset ([#19](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/19))

## [0.23.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.22.0...v0.23.0) - 2026-07-08

### Added

- *(cli)* user-level default repo binding (switch repo before Claude launches) ([#17](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/17))

## [0.22.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.21.0...v0.22.0) - 2026-07-08

### Added

- *(cli)* detached / user-level context ([#14](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/14))
- *(cli)* repo switch --name binds by project name without a checkout ([#13](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/13))

### Fixed

- *(cli)* make tracevault status mode-aware (global install + repo switch binding) ([#16](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/16))

## [0.21.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.20.2...v0.21.0) - 2026-07-07

### Added

- *(cli)* init --global + session hooks (workspace mode, sub-plan C) ([#12](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/12))
- *(cli)* workspace-mode repo commands + stream wiring (sub-plan B) ([#11](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/11))
- *(cli)* workspace-mode repo resolution foundation (sub-plan A) ([#10](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/10))
- *(cli)* user-level context layer (hierarchical context) ([#8](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/8))

## [0.20.2](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.20.1...v0.20.2) - 2026-07-01

### Fixed

- *(cli)* send explicit Content-Length: 0 on bodyless auth POSTs ([#7](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/7))

### Other

- drop the main-repo link from the tracevault-cli crate README ([#6](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/6))

## [0.20.1](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/v0.20.0...v0.20.1) - 2026-06-24

### Other

- rename protocol crate to visdom-ai-tracing-protocol ([#2](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/2))
- bootstrap public CLI repo (tracevault-protocol + tracevault-cli)

## [0.20.0](https://github.com/VirtusLab/visdom-ai-tracing/compare/v0.19.0...v0.20.0) - 2026-06-22

### Fixed

- *(cli)* refuse `init` from a linked git worktree ([#273](https://github.com/VirtusLab/visdom-ai-tracing/pull/273))

## [0.19.0](https://github.com/VirtusLab/visdom-ai-tracing/compare/v0.18.0...v0.19.0) - 2026-06-22

## [0.18.0](https://github.com/VirtusLab/visdom-ai-tracing/compare/v0.17.3...v0.18.0) - 2026-06-19

### Fixed

- *(events)* identity dedup + UUIDv7 ordering (retire .event_counter) ([#243](https://github.com/VirtusLab/visdom-ai-tracing/pull/243))

## [0.17.1](https://github.com/softwaremill/tracevault/compare/v0.17.0...v0.17.1) - 2026-06-01

### Fixed

- *(cli)* init only gitignores files it actually modified ([#219](https://github.com/softwaremill/tracevault/pull/219))

## [0.17.0](https://github.com/softwaremill/tracevault/compare/v0.16.1...v0.17.0) - 2026-06-01

### Added

- *(proxy)* per-credential and global concurrency caps ([#210](https://github.com/softwaremill/tracevault/pull/210)) ([#211](https://github.com/softwaremill/tracevault/pull/211))
- [**breaking**] rename validation window to verification phase ([#213](https://github.com/softwaremill/tracevault/pull/213))

### Fixed

- *(auth, cli)* sliding session window + actionable check errors ([#212](https://github.com/softwaremill/tracevault/pull/212))

## [0.16.1](https://github.com/softwaremill/tracevault/compare/v0.16.0...v0.16.1) - 2026-06-01

### Fixed

- *(server,cli)* default session tool to 'claude-code' to fix validation-start 500

## [0.16.0](https://github.com/softwaremill/tracevault/compare/v0.15.0...v0.16.0) - 2026-05-27

### Added

- agent-policies — server-rendered policy instructions for agents

## [0.15.0](https://github.com/softwaremill/tracevault/compare/v0.14.0...v0.15.0) - 2026-05-22

### Changed

- *(cli)* remove unused _cwd param from run_stream

### Documentation

- rename product Visdom → Visdom Trace across all documentation

### Fixed

- *(cli)* resolve project_root from hook_event.cwd instead of process cwd

## [0.14.0](https://github.com/softwaremill/tracevault/compare/v0.13.0...v0.14.0) - 2026-05-22

### Added

- *(policies)* validation window for scoped policy enforcement

### Fixed

- *(policies)* address self-review findings

## [0.13.0](https://github.com/softwaremill/tracevault/compare/v0.12.0...v0.13.0) - 2026-05-21

### Added

- *(init)* add --no-gitignore flag to skip .gitignore updates
- *(policies)* add must_succeed flag to tool call policies

### Changed

- *(init)* remove unused claude_target param from update_root_gitignore

### Fixed

- *(auth)* move device status poll off strict rate limiter and handle 429 in CLI
- *(init)* always gitignore both .claude/settings.json and settings.local.json

## [0.12.0](https://github.com/softwaremill/tracevault/compare/v0.11.3...v0.12.0) - 2026-05-08

### Added

- *(init)* add --claude-settings flag to choose shared vs local hooks

## [0.11.3](https://github.com/softwaremill/tracevault/compare/v0.11.2...v0.11.3) - 2026-04-23

### Fixed

- *(cli)* keep all tracevault files local, update root .gitignore on init

## [0.11.2](https://github.com/softwaremill/tracevault/compare/v0.11.1...v0.11.2) - 2026-04-23

### Fixed

- *(cli)* remove broken fixed-width box from login URL display

## [0.11.1](https://github.com/softwaremill/tracevault/compare/v0.11.0...v0.11.1) - 2026-04-23

### Fixed

- *(cli)* fix flush 413 loop, add timeout/progress, fix status pending check

## [0.11.0](https://github.com/softwaremill/tracevault/compare/v0.10.0...v0.11.0) - 2026-04-23

## [0.10.0](https://github.com/softwaremill/tracevault/compare/v0.9.0...v0.10.0) - 2026-04-22

### Fixed

- *(cli)* make login work in headless environments (Docker, CI, SSH)

## [0.6.2](https://github.com/softwaremill/tracevault/compare/v0.6.1...v0.6.2) - 2026-04-01

### Fixed

- use rustls-tls for CLI and macos-latest for x86_64 builds

## [0.6.1](https://github.com/softwaremill/tracevault/compare/v0.6.0...v0.6.1) - 2026-03-29

### Test

- add CLI unit tests (config, hooks, init, commit_push)

## [0.6.0](https://github.com/softwaremill/tracevault/compare/v0.5.0...v0.6.0) - 2026-03-29

### Added

- add hook adapter architecture with multi-tool detection
- add tool field to streaming protocol v2

## [0.5.0](https://github.com/softwaremill/tracevault/compare/v0.4.0...v0.5.0) - 2026-03-28

### Changed

- remove git-ai, compute attribution server-side from sessions

## [0.4.0](https://github.com/softwaremill/tracevault/compare/v0.3.2...v0.4.0) - 2026-03-25

### Added

- add commit message storage and display

## [0.3.2](https://github.com/softwaremill/tracevault/compare/v0.3.1...v0.3.2) - 2026-03-25

### Added

- send SessionEnd on Claude Code Stop hook

## [0.3.0](https://github.com/softwaremill/tracevault/compare/v0.2.0...v0.3.0) - 2026-03-25

### Added

- *(init)* update hooks for streaming architecture
- *(cli)* add commit-push and flush commands
- *(cli)* add stream command with transcript piggybacking and pending queue
- *(core)* add streaming types, file change extraction, and repo_id to config

## [0.2.0](https://github.com/softwaremill/tracevault/compare/v0.1.0...v0.2.0) - 2026-03-23

### Fixed

- fix tests
- fix cargo clippy
