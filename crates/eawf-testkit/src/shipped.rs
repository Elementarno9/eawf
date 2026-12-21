//! The shipped binaries a perf probe drives, from the release folder
//! `cargo xtask perf` names.

use std::io;
use std::path::{Path, PathBuf};

/// The variable naming the folder that holds the shipped binaries when
/// `cargo xtask perf` runs a probe.
const BIN_DIR_VAR: &str = "EAWF_PERF_BIN_DIR";

/// Returns the path of the shipped binary `name`, such as `eawf` or
/// `eawf-hook`, in the folder `EAWF_PERF_BIN_DIR` names, with the
/// platform's executable suffix.
///
/// # Errors
///
/// Returns `NotFound` when the folder holds no such file, an unset
/// variable included.
pub fn shipped(name: &str) -> io::Result<PathBuf> {
    let path = Path::new(&std::env::var_os(BIN_DIR_VAR).unwrap_or_default())
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    if path.is_file() {
        Ok(path)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{BIN_DIR_VAR} holds no {name}: {}", path.display()),
        ))
    }
}
