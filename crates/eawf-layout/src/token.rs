//! The token the store requires before it writes a committed path.

/// The verb whose constructor built a [`CommittedWriter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    /// `eawf init`.
    Init,
    /// `eawf config set`.
    ConfigSet,
    /// The `eawf rules` verbs.
    Rules,
    /// `eawf ship open`.
    ShipOpen,
    /// `eawf import`.
    Import,
}

/// Proof that the running verb may write a committed `.ea/` path.
///
/// The only constructors are named after the five verbs allowed to write
/// committed files, so every write site names its verb and a read path has
/// no way to obtain one. The store refuses a committed write without it,
/// and reads [`CommittedWriter::verb`] where the verb decides what may be
/// written.
#[derive(Debug)]
pub struct CommittedWriter(Verb);

impl CommittedWriter {
    /// The token of `eawf init`.
    #[must_use]
    pub const fn init() -> Self {
        Self(Verb::Init)
    }

    /// The token of `eawf config set`.
    #[must_use]
    pub const fn config_set() -> Self {
        Self(Verb::ConfigSet)
    }

    /// The token of the `eawf rules` verbs.
    #[must_use]
    pub const fn rules() -> Self {
        Self(Verb::Rules)
    }

    /// The token of `eawf ship open`.
    #[must_use]
    pub const fn ship_open() -> Self {
        Self(Verb::ShipOpen)
    }

    /// The token of `eawf import`.
    #[must_use]
    pub const fn import() -> Self {
        Self(Verb::Import)
    }

    /// Returns the verb whose constructor built this token.
    #[must_use]
    pub const fn verb(&self) -> Verb {
        self.0
    }
}
