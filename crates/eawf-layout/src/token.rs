//! The token the store requires before it writes a committed path.

/// Proof that the running verb may write a committed `.ea/` path.
///
/// The only constructors are named after the five verbs allowed to write
/// committed files, so every write site names its verb and a read path has
/// no way to obtain one. The store refuses a committed write without it.
#[derive(Debug)]
pub struct CommittedWriter(());

impl CommittedWriter {
    /// The token of `eawf init`.
    #[must_use]
    pub const fn init() -> Self {
        Self(())
    }

    /// The token of `eawf config set`.
    #[must_use]
    pub const fn config_set() -> Self {
        Self(())
    }

    /// The token of the `eawf rules` verbs.
    #[must_use]
    pub const fn rules() -> Self {
        Self(())
    }

    /// The token of `eawf ship open`.
    #[must_use]
    pub const fn ship_open() -> Self {
        Self(())
    }

    /// The token of `eawf import`.
    #[must_use]
    pub const fn import() -> Self {
        Self(())
    }
}
