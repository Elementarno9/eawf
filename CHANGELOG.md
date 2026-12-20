# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

The history of the earlier Python line of eawf is not repeated here; this repository's initial commit 4e78618 holds its last copy (`git show 4e78618:CHANGELOG.md`).

## [0.1.0-dev.3]

Planned for this pre-release: the importer for existing eawf trees, the hub daemon `eawfd` with instances, its Unix socket and Windows named pipe transports and read-only shadow registration, the `eawf` command line verbs and the `eawf-hook` binary.

## [0.1.0-dev.2]

0.1.0-dev.1 was tagged but not published to npm.

### Changed

- Each platform ships one release file, its npm platform tarball, packed straight from the binaries the gate built; npm and both install scripts use it, and the plain `.tar.gz` and `.zip` archives are no longer built.
- The gate pins taiki-e/install-action to v2.91.0.
- The scan tests build their leak and token samples at runtime instead of decoding base64 fixtures.

### Fixed

- The npm publish step hands npm a file path instead of a bare relative name, which npm read as a GitHub repository.
- Gate failures on macOS and Windows: text files check out with LF line endings, canonical Windows paths lose the verbatim prefix, and git-printed repository paths use the native separator.
- eawf-store cuts a store file back after a failed write through a writable handle.

## [0.1.0-dev.1]

### Added

- The Rust workspace, its CI lanes and the release tooling.
- eawf-model: error and exit codes, keys and URNs, status tables, the job, Run, Finding, seal, Decision, question set, PlanRevision body and entity row types, the closed JSON Schema dump with `format.lock`, and the frozen operation index.
- eawf-config: the settings catalogue, the TOML-subset loader, the layer merge with the guarded-key ratchet, and the `list`, `get`, `explain`, `check` and `schema` verbs.
- eawf-layout: per-instance user roots, repository discovery, paths, classification, managed ignore blocks and the layout-literal scan.
- eawf-store: the closed record envelope, hash-chained state and run logs, recovery under the writer lock, store format 2 with `store upgrade`, group commit, the acknowledgement bench and the committed-tier guard.
