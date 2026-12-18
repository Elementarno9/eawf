# eawf: Eä Workflow

Eä Workflow is an agent-driven development framework: it plans work as Milestones, Batches and Tasks, runs each Task as an agent Run, and keeps the project state in the repository.

This repository holds the Rust implementation, which starts at version 0.1.0. Its workspace is being built, and no Rust release is published yet. The released eawf 0.7.4 stays available on PyPI and on npm as `@elementarno/eawf`.

## Building from source

Prerequisites: `rustup`, which installs the toolchain that `rust-toolchain.toml` pins, plus `just` and `cargo-nextest`. The lint recipes also use `cargo-deny` and `cargo-shear`.

| Command | What it runs |
| --- | --- |
| `just test -p <crate>` | the tests of one crate |
| `just test-all` | the tests of the whole workspace |
| `just lint` | formatting check, clippy, `cargo deny` and `cargo shear` |

The `justfile` is the single source of these recipes; the workflows under `.github/workflows/` call the same recipes.

## Security

Report a vulnerability as described in [SECURITY.md](SECURITY.md).

## License

MIT; see [LICENSE](LICENSE).
