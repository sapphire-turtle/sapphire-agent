//! Helpers shared by the crate's unit tests.

use std::path::PathBuf;

/// The cache dir for the test context `name`: under the system temp dir, one per user.
///
/// A fixed path is shared by everyone on the host. Whoever runs the tests first owns the
/// directory, and every other user's tests then fail on permissions — as they did for an
/// agent account building this repo next to its owner's.
pub(crate) fn test_cache_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{name}-{}", user_tag()))
}

#[cfg(unix)]
fn user_tag() -> String {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    format!("uid{uid}")
}

#[cfg(not(unix))]
fn user_tag() -> String {
    std::env::var("USERNAME").unwrap_or_else(|_| "user".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cache_dir_is_per_user_and_stable() {
        let dir = test_cache_dir("x-test-cache");
        assert_eq!(dir, test_cache_dir("x-test-cache"));
        assert_eq!(dir.parent(), Some(std::env::temp_dir().as_path()));
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("x-test-cache-") && name.len() > "x-test-cache-".len());
    }
}
