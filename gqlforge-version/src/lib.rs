pub struct Version {
    version: &'static str,
}

impl Version {
    #[must_use]
    pub const fn new(version: &'static str) -> Self {
        Version { version }
    }

    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        self.version
    }

    #[must_use]
    pub fn is_dev(&self) -> bool {
        self.version.contains("dev")
    }
}

/// Only debug builds are marked as `-dev`, so a release needs no build-time
/// configuration to report its version.
pub const VERSION: Version = Version::new(if cfg!(debug_assertions) {
    concat!(env!("CARGO_PKG_VERSION"), "-dev")
} else {
    env!("CARGO_PKG_VERSION")
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_version() {
        assert!(VERSION.as_str().starts_with(env!("CARGO_PKG_VERSION")));
        assert_eq!(VERSION.is_dev(), cfg!(debug_assertions));
    }

    #[test]
    fn test_custom_version() {
        const CUSTOM_VERSION: Version = Version::new("1.0.0-release");
        assert_eq!(CUSTOM_VERSION.as_str(), "1.0.0-release");
        assert!(!CUSTOM_VERSION.is_dev());
    }
}
