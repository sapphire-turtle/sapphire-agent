//! Helpers shared by the crate's unit tests.

use std::path::PathBuf;

/// The cache dir for the test context `name`: under the system temp dir, one per user and
/// per test process.
///
/// A fixed path is shared by everyone on the host. Whoever runs the tests first owns the
/// directory, and every other user's tests then fail on permissions — as they did for an
/// agent account building this repo next to its owner's.
///
/// The pid is part of the name because `set_cache_dir` is first-writer-wins: two test
/// binaries of the same user running at once would otherwise share one directory, and the
/// first to finish could delete redb files the other still has open (Access denied on
/// Windows). Nothing cleans these up — they are a handful of small directories in the temp
/// dir per test run, and the OS reclaims the temp dir.
pub(crate) fn test_cache_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{name}-{}-{}", user_tag(), std::process::id()))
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
    fn the_cache_dir_is_per_user_and_per_process() {
        let dir = test_cache_dir("x-test-cache");
        assert_eq!(dir, test_cache_dir("x-test-cache"));
        assert_eq!(dir.parent(), Some(std::env::temp_dir().as_path()));
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        // name-uid{uid}-pid: the two tags that make it per user and per process.
        assert!(name.starts_with("x-test-cache-"), "{name}");
        assert!(name.contains(&format!("-{}", std::process::id())), "{name}");
        #[cfg(unix)]
        {
            // SAFETY: getuid has no preconditions and cannot fail.
            let uid = unsafe { libc::getuid() };
            assert!(name.contains(&format!("uid{uid}-")), "{name}");
        }
    }
}
