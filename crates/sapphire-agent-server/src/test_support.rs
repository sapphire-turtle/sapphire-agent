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

/// A [`std::io::Write`] that records what the subscriber wrote into `sink`.
pub(crate) struct LogSink(
    std::io::Cursor<Vec<u8>>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
);

impl std::io::Write for LogSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Drop for LogSink {
    fn drop(&mut self) {
        // One entry per event, not one per `write` call: a formatted event
        // can arrive in several chunks, and pushing per chunk would leave
        // overlapping partial lines in `sink`.
        self.1
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(self.0.get_ref()).into_owned());
    }
}

/// Run `f` with a WARN-level subscriber writing into a buffer, and hand back
/// the lines it saw. The subscriber's guard is dropped before the buffer is
/// read: the lines land there when each event's writer is dropped, and that
/// only happens once the subscriber is torn down.
pub(crate) fn capture_warnings(f: impl FnOnce()) -> Vec<String> {
    let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let make_writer = {
        let sink = std::sync::Arc::clone(&sink);
        move || {
            LogSink(
                std::io::Cursor::new(Vec::new()),
                std::sync::Arc::clone(&sink),
            )
        }
    };
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(make_writer)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    f();
    std::mem::drop(_guard);
    std::mem::take(&mut *sink.lock().unwrap())
}

/// [`capture_warnings`], for a body that needs to await. The body is built
/// inside the capture window and driven to completion there on a runtime of
/// its own, on a thread of its own: the caller is already on one
/// (`#[tokio::test]`), and a nested `block_on` on that one is refused
/// whatever the runtime's shape. The subscriber's guard is still installed
/// while the body runs, so the events it logs are the ones the buffer ends
/// up holding.
pub(crate) fn capture_warnings_async<F>(f: impl FnOnce() -> F) -> Vec<String>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let make_writer = {
        let sink = std::sync::Arc::clone(&sink);
        move || {
            LogSink(
                std::io::Cursor::new(Vec::new()),
                std::sync::Arc::clone(&sink),
            )
        }
    };
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(make_writer)
        .finish();
    let fut = f();
    // The subscriber is installed on this thread and the body runs on its
    // own, so the guard has to travel with it. `set_default` on the body's
    // thread is what puts the events in this buffer; the guard's drop there
    // is what flushes the last writer.
    let body = std::thread::Builder::new()
        .spawn(move || {
            let _guard = tracing::subscriber::set_default(subscriber);
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(fut);
        })
        .unwrap();
    body.join().unwrap();
    std::mem::take(&mut *sink.lock().unwrap())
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
