//! Release preflight, tag, publish and observe, and the release facts.

pub mod facts;
pub mod manifest;
pub mod notes;
pub mod p10;
pub mod platform;
pub mod preflight;
pub mod repo_config;
pub mod version;

pub use manifest::{
    Artefact, GateRun, ManifestError, ManifestFields, ManifestSchema, NpmPackage, ReleaseManifest,
};
pub use platform::{PLATFORMS, Platform, PlatformError};
pub use version::{Channel, ReleaseVersion, VersionError};
