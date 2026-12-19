# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

The history of the earlier Python line of eawf is not repeated here; this repository's initial commit 4e78618 holds its last copy (`git show 4e78618:CHANGELOG.md`).

## [0.1.0-dev.1]

### Added

- The Rust workspace, its CI lanes and the release tooling.
- eawf-model: error and exit codes, keys and URNs, status tables, the job, Run, Finding, seal, Decision, question set, PlanRevision body and entity row types, the closed JSON Schema dump with `format.lock`, and the frozen operation index.
- eawf-config: the settings catalogue, the TOML-subset loader, the layer merge with the guarded-key ratchet, and the `list`, `get`, `explain`, `check` and `schema` verbs.
- eawf-layout: per-instance user roots, repository discovery, paths, classification, managed ignore blocks and the layout-literal scan.
- eawf-store: the closed record envelope, hash-chained state and run logs, recovery under the writer lock, store format 2 with `store upgrade`, group commit, the acknowledgement bench and the committed-tier guard.
