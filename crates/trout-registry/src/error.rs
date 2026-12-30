//! Registry diagnostics with stable `E05xx` codes.

use std::fmt;

/// The category of a registry failure. Each kind maps to one stable diagnostic code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// Malformed JSON, or JSON that is not in canonical form.
    Json,
    /// A document is missing a required field or has a field of the wrong type.
    Schema,
    /// The document uses a format version or critical field this client does not support.
    Unsupported,
    /// Invalid package name, or a name that is reserved or unowned.
    Name,
    /// The document belongs to another registry, package, version or document type.
    Substitution,
    /// An Ed25519 threshold signature did not verify.
    Signature,
    /// The root chain could not be advanced or would roll back.
    Root,
    /// A document has expired.
    Expired,
    /// A generation number went backwards, or the same generation changed.
    Rollback,
    /// A version list dropped or altered a previously seen release.
    Tampered,
    /// A digest or size did not match.
    Digest,
    /// The Sigstore certificate chain, identity or issuer did not verify.
    Certificate,
    /// The signer is not an authorized publisher for this package at signing time.
    Unauthorized,
    /// Transparency log evidence is missing or invalid.
    Transparency,
    /// The release has been revoked by the registry root.
    Revoked,
    /// The release is yanked and cannot be selected by new resolution.
    Yanked,
    /// The package or version does not exist in the registry.
    NotFound,
    /// Network or file access failed.
    Transport,
    /// Local client state could not be read or written.
    State,
    /// An archive is malformed, non-canonical, over a limit, or contains a disallowed entry.
    Archive,
    /// A package cannot be published as-is, or a signed record disagrees with the local build.
    Publish,
    /// A private key file or key variable is missing, malformed, or readable by others.
    Key,
}

impl ErrorKind {
    /// Every registry error kind in stable `E0500`–`E0521` code order.
    pub const ALL: [Self; 22] = [
        Self::Json,
        Self::Schema,
        Self::Unsupported,
        Self::Name,
        Self::Substitution,
        Self::Signature,
        Self::Root,
        Self::Expired,
        Self::Rollback,
        Self::Tampered,
        Self::Digest,
        Self::Certificate,
        Self::Unauthorized,
        Self::Transparency,
        Self::Revoked,
        Self::Yanked,
        Self::NotFound,
        Self::Transport,
        Self::State,
        Self::Archive,
        Self::Publish,
        Self::Key,
    ];

    /// The stable diagnostic code for this kind.
    pub fn code(self) -> &'static str {
        match self {
            Self::Json => "E0500",
            Self::Schema => "E0501",
            Self::Unsupported => "E0502",
            Self::Name => "E0503",
            Self::Substitution => "E0504",
            Self::Signature => "E0505",
            Self::Root => "E0506",
            Self::Expired => "E0507",
            Self::Rollback => "E0508",
            Self::Tampered => "E0509",
            Self::Digest => "E0510",
            Self::Certificate => "E0511",
            Self::Unauthorized => "E0512",
            Self::Transparency => "E0513",
            Self::Revoked => "E0514",
            Self::Yanked => "E0515",
            Self::NotFound => "E0516",
            Self::Transport => "E0517",
            Self::State => "E0518",
            Self::Archive => "E0519",
            Self::Publish => "E0520",
            Self::Key => "E0521",
        }
    }
}

/// A registry error with a stable code and a human-readable message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryError {
    pub kind: ErrorKind,
    pub message: String,
}

impl RegistryError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn code(&self) -> &'static str {
        self.kind.code()
    }
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "error[{}]: {}", self.code(), self.message)
    }
}

impl std::error::Error for RegistryError {}

pub type Result<T> = std::result::Result<T, RegistryError>;

/// Shorthand constructor used throughout the crate.
pub(crate) fn err<T>(kind: ErrorKind, message: impl Into<String>) -> Result<T> {
    Err(RegistryError::new(kind, message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_and_in_range() {
        let kinds = [
            ErrorKind::Json,
            ErrorKind::Schema,
            ErrorKind::Unsupported,
            ErrorKind::Name,
            ErrorKind::Substitution,
            ErrorKind::Signature,
            ErrorKind::Root,
            ErrorKind::Expired,
            ErrorKind::Rollback,
            ErrorKind::Tampered,
            ErrorKind::Digest,
            ErrorKind::Certificate,
            ErrorKind::Unauthorized,
            ErrorKind::Transparency,
            ErrorKind::Revoked,
            ErrorKind::Yanked,
            ErrorKind::NotFound,
            ErrorKind::Transport,
            ErrorKind::State,
            ErrorKind::Archive,
            ErrorKind::Publish,
            ErrorKind::Key,
        ];
        let mut codes: Vec<_> = kinds.iter().map(|k| k.code()).collect();
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), kinds.len());
        assert!(codes.iter().all(|c| c.starts_with("E05")));
        let e = RegistryError::new(ErrorKind::Revoked, "gone");
        assert_eq!(e.to_string(), "error[E0514]: gone");
    }
}
