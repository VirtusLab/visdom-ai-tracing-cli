# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.10.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v1.9.1...visdom-v1.10.0) - 2026-12-29

### Added

- *(login)* reuse the last server URL when --server-url is omitted (VIS-1373)

## [1.9.1](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v1.9.0...visdom-v1.9.1) - 2026-12-22

### Fixed

- *(attribution)* user-level defaults apply only on a machine marked for them (VIS-1621)

## [1.9.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v1.8.1...visdom-v1.9.0) - 2026-12-17

### Added

- *(auth)* auth token --json says who is logged in (VIS-1594)

### Fixed

- *(auth)* report the email of the session the token is of (VIS-1594)

## [1.8.1](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v1.8.0...visdom-v1.8.1) - 2026-12-09

### Other

- updated the following local packages: tracevault-cli

## [1.8.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v1.7.0...visdom-v1.8.0) - 2026-12-09

### Added

- *(login)* log in to the suite's Control Plane (VIS-1499)

### Fixed

- *(login)* no tracing token or setup without a tracing server
- *(login)* close the remaining paths for a login without tracing

## [1.7.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v1.6.0...visdom-v1.7.0) - 2026-12-07

### Added

- *(visdom)* the subscription check follows the tier aliases
- *(visdom)* point every Claude Code tier at a gateway alias
- *(visdom)* resolve Claude Code model tiers to gateway aliases
- *(visdom)* add `visdom endpoints` to print the suite's addresses

### Fixed

- *(visdom)* `visdom endpoints` finds the named server without a usable login

### Other

- match on (named, tiers) and refresh the subscription_model comment
- cover the declared tier join in tiers::candidates
- scrub the tier variables and test the tier wiring end to end

## [1.6.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v1.5.0...visdom-v1.6.0) - 2026-12-01

### Added

- *(auth)* add the auth token command

### Other

- *(auth)* pin visdom auth token at the process level

## [1.5.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v1.4.0...visdom-v1.5.0) - 2026-12-01

### Added

- warn about a newer visdom in init; tracevault's deprecation is a warning
- *(visdom-cli)* offer to update at launch and stop across a major version
- *(visdom-cli)* read the published visdom version per install channel
- *(visdom-cli)* decide whether a newer visdom is published

### Fixed

- *(visdom-cli)* the update check cannot hold up a launch; remember a failed lookup
- *(visdom-cli)* keep the major block through a partial update; update output to stderr
- *(visdom-cli)* a build without a strict version skips the update check

## [1.4.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v1.3.0...visdom-v1.4.0) - 2026-12-01

### Added

- *(desktop)* gateway sessions in the Claude Desktop app (VIS-1396)
- *(desktop)* generate and judge the Claude Desktop gateway configuration
- *(desktop)* gateway mode is supported when the project pays (VIS-1396)

### Fixed

- *(desktop)* a subscription helper is of no use to the app; read the project in any order
- *(desktop)* address the second Copilot review
- *(desktop)* a hive without a Policies key has no policy; test the helper's environment
- *(desktop)* address the independent review of the desktop gateway
- *(desktop)* try a static app key on the gateway; doctor asks the gateway too
- *(desktop)* address the Copilot review of the desktop gateway launch
- *(desktop)* try the app's own key on the gateway before opening the app
- *(desktop)* an app whose key helper fails is not opened
- *(desktop)* the mode is not where desktop sessions go; no unused key
- *(desktop)* judge the helper the app really runs
- *(desktop)* say only what was read about the app's gateway setup

### Other

- the Claude Desktop app on the AI Gateway (VIS-1396)
- *(gateway-key)* the helper answers the way Claude Desktop runs it

## [1.3.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v1.2.0...visdom-v1.3.0) - 2026-11-30

### Added

- *(visdom)* init asks where the agent opens; document the desktop surface
- sessions not started by visdom are told about Visdom's tools by the session-start hook
- *(visdom)* doctor verifies a desktop setup and shows whether a desktop session was traced
- *(visdom)* open Claude Desktop instead of the terminal agent
- *(visdom)* what the desktop surface supports, and how it refuses the rest
- *(visdom)* the surface setting (terminal or desktop)

### Fixed

- *(visdom)* desktop checks after review

### Other

- desktop surface verified on Linux with the built binary; the opener drops two more session variables

## [1.2.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v1.1.1...visdom-v1.2.0) - 2026-11-27

### Added

- *(visdom)* final check of a subscription setup in init, doctor and launch
- *(visdom)* start Claude Code on its claude.ai login through the gateway (billing = subscription)
- *(visdom)* who pays for gateway calls — billing = project | subscription, asked by init

### Fixed

- *(visdom)* Copilot review on the subscription check
- *(visdom)* ask Claude Code's login as the launch sets it up; check every model setting; merge --settings as the launch does
- *(visdom)* the subscription check reads models from Claude's settings, managed provider switches and a free plan
- *(visdom)* the subscription check covers the models in use, an unanswerable login, empty managed overrides and a gateway without the alias list
- *(visdom)* a subscription key the gateway refused is not handed out again; test a termination before the agent runs
- *(visdom)* a termination that comes while the agent is being started is passed on to it
- *(visdom)* logout holds the key store while it revokes and forgets; test the signal path of a subscription session
- *(visdom)* an inherited billing is written with the folder's project; Codex init keeps --billing project
- *(visdom)* init keeps an inherited billing whatever writes the folder's config first; --billing reaches every init step
- *(visdom)* a workspace folder's new config keeps the billing named further up

## [1.1.1](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v1.1.0...visdom-v1.1.1) - 2026-11-25

### Other

- updated the following local packages: tracevault-cli

## [1.1.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v1.0.0...visdom-v1.1.0) - 2026-11-24

### Added

- *(visdom)* the agent visdom starts is told what the session has of Visdom's (VIS-1297)
- *(visdom)* run as visdom, nothing the CLI says or installs names tracevault (VIS-1297)
- *(visdom)* what visdom init installs calls visdom trace, not tracevault (VIS-1297)
- keep files under .visdom/ and visdom/, still reading the tracevault ones (VIS-1297)
- *(visdom)* init asks what to set up, and sets all of it up for a machine or a workspace (VIS-1297)
- *(visdom)* init leaves the AI Gateway ready, and env for an agent started by hand (VIS-1297)

### Fixed

- *(visdom)* the agent's own options decide what it is told of (VIS-1297)
- *(visdom)* Codex options written attached are read; a server the caller's options change is not told of (VIS-1297)
- *(visdom)* a project's Codex instructions are left in charge; tracing is told of only where a session is bound (VIS-1297)
- *(visdom)* the earlier GSD registration goes only after the new one is in; tests for the new variables (VIS-1297)
- name the login file where it is (VIS-1297)
- *(visdom)* a workspace's new config does not drop the mode or keep an empty project (VIS-1297)
- *(visdom)* a machine or workspace setup does not stop at what one directory already has (VIS-1297)
- *(visdom)* the gateway marker names the agent that was routed (VIS-1297)
- *(visdom)* a model alias the project does not have, or a mode that cannot be saved, is not a ready gateway (VIS-1297)
- *(visdom)* init does not call a gateway ready that the next start cannot use (VIS-1297)

### Other

- *(visdom)* a workspace init binds the folder and sets up the gateway (VIS-1297)

## [1.0.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v0.29.5...visdom-v1.0.0) - 2026-11-23

The first stable release of `visdom`. From here it has its own version, apart from
`tracevault`'s, which it is still shipped with.

### Added

- *(visdom)* start the agent through the AI Gateway (VIS-1297)

### Fixed

- *(visdom)* every Claude Code provider switch is off in a gateway session (VIS-1297)
- *(visdom)* the gateway key is written as the key helper's output (VIS-1297)
- *(visdom)* only an agent visdom routed through the gateway goes uncaptured (VIS-1297)
- *(visdom)* a key in Claude's settings is not sent in place of the gateway's (VIS-1297)
- *(visdom)* the agent's own configuration cannot take a gateway session elsewhere (VIS-1297)
- *(visdom)* a gateway session cannot slip past the gateway (VIS-1297)

## [0.29.5](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/visdom-v0.29.4...visdom-v0.29.5) - 2026-11-19

### Added

- *(visdom)* init asks for what it was not given (VIS-1297)
- *(visdom)* init also registers the bazaar MCP server (VIS-1297)
- *(visdom)* add the visdom binary — check, fix, launch (VIS-1297)

### Fixed

- *(visdom)* pass only plain http(s) URLs and option-safe names to agent CLIs (VIS-1297)
- *(visdom)* read Codex project MCP config, disabled servers and a broken credential file (VIS-1297)
- *(visdom)* never replace another MCP server; respect Claude's name precedence (VIS-1297)
- *(visdom)* keep an MCP entry's scope on repair; never apply on EOF; no prompts under --yes (VIS-1297)

### Other

- *(release)* publish visdom-cli to crates.io (VIS-1297)
- *(release)* ship visdom alongside tracevault (VIS-1297)
