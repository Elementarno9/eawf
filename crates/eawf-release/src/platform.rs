//! The release platforms: one target triple, one archive and one npm platform
//! package each.

/// One release platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Platform {
    /// The Rust target triple the binaries are built for.
    pub triple: &'static str,
    /// The npm package that carries the platform's binaries.
    pub package: &'static str,
    /// The npm `os` value of that package.
    pub os: &'static str,
    /// The npm `cpu` value of that package.
    pub cpu: &'static str,
    /// The file name of the platform's archive on the GitHub Release.
    pub archive: &'static str,
}

/// Every release platform. A triple not listed here is never built, archived
/// or published.
pub const PLATFORMS: [Platform; 4] = [
    Platform {
        triple: "x86_64-unknown-linux-gnu",
        package: "@elementarno/eawf-linux-x64",
        os: "linux",
        cpu: "x64",
        archive: "eawf-x86_64-unknown-linux-gnu.tar.gz",
    },
    Platform {
        triple: "aarch64-unknown-linux-gnu",
        package: "@elementarno/eawf-linux-arm64",
        os: "linux",
        cpu: "arm64",
        archive: "eawf-aarch64-unknown-linux-gnu.tar.gz",
    },
    Platform {
        triple: "aarch64-apple-darwin",
        package: "@elementarno/eawf-darwin-arm64",
        os: "darwin",
        cpu: "arm64",
        archive: "eawf-aarch64-apple-darwin.tar.gz",
    },
    Platform {
        triple: "x86_64-pc-windows-msvc",
        package: "@elementarno/eawf-win32-x64",
        os: "win32",
        cpu: "x64",
        archive: "eawf-x86_64-pc-windows-msvc.zip",
    },
];

impl Platform {
    /// Looks up the release platform of a target triple.
    ///
    /// # Errors
    ///
    /// [`PlatformError::Unknown`] when `triple` is not one of [`PLATFORMS`].
    pub fn for_triple(triple: &str) -> Result<&'static Self, PlatformError> {
        PLATFORMS
            .iter()
            .find(|platform| platform.triple == triple)
            .ok_or_else(|| PlatformError::Unknown {
                triple: triple.to_owned(),
            })
    }
}

/// A target triple that is not a release platform.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlatformError {
    /// The triple is not one of [`PLATFORMS`].
    #[error("platform_unknown: {triple}")]
    Unknown {
        /// The triple as given.
        triple: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_platform_map_holds_exactly_the_four_pinned_rows() {
        let rows: Vec<_> = PLATFORMS
            .iter()
            .map(|p| (p.triple, p.package, p.os, p.cpu, p.archive))
            .collect();
        assert_eq!(
            rows,
            [
                (
                    "x86_64-unknown-linux-gnu",
                    "@elementarno/eawf-linux-x64",
                    "linux",
                    "x64",
                    "eawf-x86_64-unknown-linux-gnu.tar.gz",
                ),
                (
                    "aarch64-unknown-linux-gnu",
                    "@elementarno/eawf-linux-arm64",
                    "linux",
                    "arm64",
                    "eawf-aarch64-unknown-linux-gnu.tar.gz",
                ),
                (
                    "aarch64-apple-darwin",
                    "@elementarno/eawf-darwin-arm64",
                    "darwin",
                    "arm64",
                    "eawf-aarch64-apple-darwin.tar.gz",
                ),
                (
                    "x86_64-pc-windows-msvc",
                    "@elementarno/eawf-win32-x64",
                    "win32",
                    "x64",
                    "eawf-x86_64-pc-windows-msvc.zip",
                ),
            ]
        );
    }

    #[test]
    fn release_platform_map_finds_each_pinned_triple() {
        for platform in &PLATFORMS {
            assert_eq!(Platform::for_triple(platform.triple), Ok(platform));
        }
    }

    #[test]
    fn release_platform_map_refuses_other_triples() {
        for triple in [
            "",
            "x86_64-apple-darwin",
            "aarch64-pc-windows-msvc",
            "x86_64-unknown-linux-musl",
            "X86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu ",
            "npm",
        ] {
            assert_eq!(
                Platform::for_triple(triple),
                Err(PlatformError::Unknown {
                    triple: triple.to_owned()
                })
            );
        }
    }
}
