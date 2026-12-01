# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.29.11](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/protocol-v0.29.10...protocol-v0.29.11) - 2026-12-01

### Other

- version kept in step with `tracevault-cli` (no change)

## [0.29.9](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/protocol-v0.29.8...protocol-v0.29.9) - 2026-11-27

### Other

- version kept in step with `tracevault-cli` (no change)

## [0.29.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/protocol-v0.28.4...protocol-v0.29.0) - 2026-10-26

### Other

- stop splitting sessions across duplicate repo records and dropping large transcript batches ([#63](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/63))
- [**breaking**] relicense the CLI as proprietary ([#61](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/61))

## [0.28.4](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/protocol-v0.28.3...protocol-v0.28.4) - 2026-10-12

### Added

- *(protocol,cli)* record each session's billing mode (VIS-748) ([#59](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/59))

## [0.25.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/protocol-v0.24.0...protocol-v0.25.0) - 2026-07-22

### Added

- *(cli)* OpenCode agent support — init --agent opencode + bundled plugin + fileless inline capture ([#29](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/29))

## [0.24.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/protocol-v0.23.3...protocol-v0.24.0) - 2026-07-13

### Added

- *(cli)* Codex CLI agent support (init --agent codex + codex-tagged streaming) ([#24](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/24))

## [0.23.3](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/protocol-v0.23.1...protocol-v0.23.3) - 2026-07-09

### Added

- *(protocol)* add optional utoipa schema feature for wire types ([#20](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/20))

### Other

- release v0.23.2 ([#22](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/22))

## [0.23.2](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/protocol-v0.23.1...protocol-v0.23.2) - 2026-07-09

### Added

- *(protocol)* add optional utoipa schema feature for wire types ([#20](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/20))

## [0.21.0](https://github.com/VirtusLab/visdom-ai-tracing-cli/compare/protocol-v0.20.2...protocol-v0.21.0) - 2026-07-07

### Added

- *(cli)* init --global + session hooks (workspace mode, sub-plan C) ([#12](https://github.com/VirtusLab/visdom-ai-tracing-cli/pull/12))
