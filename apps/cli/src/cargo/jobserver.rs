//! Shared GNU Make jobserver for concurrent Cargo builds.
//!
//! Bimetal runs multiple Cargo subprocesses together (for discovery, Wasm,
//! Python, and Node.js builds). Sharing one jobserver through `CARGO_MAKEFLAGS`
//! bounds total `rustc` concurrency to one budget and shifts freed slots to
//! slower builds as faster ones finish.

use std::env;
use std::ffi::OsString;
use std::num::NonZero;
use std::process::Command;
use std::sync::Mutex;
use std::thread;

use anyhow::Result;

use super::ConfigFiles;

/// Environment variable Cargo checks for an inherited GNU Make jobserver.
const CARGO_MAKEFLAGS: &str = "CARGO_MAKEFLAGS";

/// Environment variable GNU Make uses for an inherited jobserver.
const MAKEFLAGS: &str = "MAKEFLAGS";

/// A shared jobserver coordinating `rustc` parallelism across concurrent Cargo
/// builds within one Bimetal command.
pub(crate) struct Jobserver {
    mode: Mode,
}

enum Mode {
    /// An outer process (such as `make -j`) already provided a jobserver.
    Inherited,
    /// Bimetal owns the jobserver and releases one held token as each extra
    /// concurrent Cargo child exits.
    Owned {
        platform: PlatformJobserver,
        held_tokens: Mutex<usize>,
    },
}

impl Jobserver {
    /// Create a jobserver for a batch of `concurrent` builds sharing one
    /// parallelism budget derived from `CARGO_BUILD_JOBS`, `build.jobs`, or
    /// the machine's CPU count.
    ///
    /// When an outer jobserver is already present in `CARGO_MAKEFLAGS` or
    /// `MAKEFLAGS`, Cargo children inherit it unchanged.
    ///
    /// # Errors
    ///
    /// Returns an error when the platform jobserver primitive cannot be
    /// created.
    pub(crate) fn for_batch(configuration: &ConfigFiles, concurrent: usize) -> Result<Self> {
        let budget = resolve_budget(configuration);
        if has_inherited_jobserver() {
            return Ok(Self {
                mode: Mode::Inherited,
            });
        }
        let active = concurrent.clamp(1, budget);
        let initial_tokens = budget.saturating_sub(active);
        let held_tokens = active.saturating_sub(1);
        let platform = PlatformJobserver::new(initial_tokens, budget)?;
        Ok(Self {
            mode: Mode::Owned {
                platform,
                held_tokens: Mutex::new(held_tokens),
            },
        })
    }

    /// Attach this jobserver to `command` so Cargo shares its token pool.
    pub(crate) fn configure(&self, command: &mut Command) {
        if let Mode::Owned { platform, .. } = &self.mode {
            command.env(CARGO_MAKEFLAGS, platform.makeflags());
        }
    }

    /// Release one held slot back into the token pool after a concurrent Cargo
    /// child finishes, allowing remaining builds to expand up to `budget`.
    pub(crate) fn release_child(&self) {
        let Mode::Owned {
            platform,
            held_tokens,
        } = &self.mode
        else {
            return;
        };
        let release = {
            let mut held = held_tokens
                .lock()
                .expect("jobserver token counter lock is never held across a panic");
            if *held > 0 {
                *held -= 1;
                true
            } else {
                false
            }
        };
        if release {
            platform.release_one();
        }
    }
}

/// Resolve the single parallelism budget across all Cargo builds of one
/// command: `CARGO_BUILD_JOBS`, then `.cargo/config.toml` `build.jobs`, then
/// the machine's available parallelism.
#[must_use]
pub(crate) fn resolve_budget(configuration: &ConfigFiles) -> usize {
    let cores = thread::available_parallelism().map_or(1, NonZero::get);
    if let Ok(value) = env::var("CARGO_BUILD_JOBS")
        && let Some(jobs) = parse_jobs_spec(&value, cores)
    {
        return jobs;
    }
    if let Some(jobs) = configuration.jobs(cores) {
        return jobs;
    }
    cores
}

/// Parse Cargo's `build.jobs` string/integer grammar: positive integers set an
/// exact limit, negative integers subtract from `cores`, and `"default"` uses
/// `cores`.
#[must_use]
pub(crate) fn parse_jobs_spec(value: &str, cores: usize) -> Option<usize> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("default") {
        return Some(cores.max(1));
    }
    let parsed: isize = trimmed.parse().ok()?;
    jobs_from_signed(parsed, cores)
}

/// Convert a signed Cargo job count into a positive concurrency limit.
#[must_use]
pub(crate) fn jobs_from_signed(value: isize, cores: usize) -> Option<usize> {
    if value > 0 {
        usize::try_from(value).ok()
    } else if value < 0 {
        let offset = value.unsigned_abs();
        Some(cores.saturating_sub(offset).max(1))
    } else {
        None
    }
}

/// Return whether the current process already inherited a GNU Make jobserver.
#[must_use]
fn has_inherited_jobserver() -> bool {
    [CARGO_MAKEFLAGS, MAKEFLAGS].into_iter().any(|name| {
        env::var(name).is_ok_and(|value| {
            value.contains("--jobserver-auth=") || value.contains("--jobserver-fds=")
        })
    })
}

#[cfg(windows)]
use std::ffi::c_void;
#[cfg(unix)]
use std::fs::File;
#[cfg(any(unix, windows))]
use std::io;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(windows)]
use std::process;

#[cfg(unix)]
struct PlatformJobserver {
    _dir: tempfile::TempDir,
    fifo_path: PathBuf,
    /// Kept open `O_RDWR` so opening never blocks and tokens stay buffered
    /// even when no Cargo process has opened the FIFO yet.
    file: Mutex<File>,
}

#[cfg(unix)]
impl PlatformJobserver {
    fn new(initial_tokens: usize, _max_tokens: usize) -> Result<Self> {
        use std::ffi::{CString, c_char, c_int};
        use std::fs::OpenOptions;
        use std::io::Write;
        use std::os::unix::ffi::OsStrExt;

        use anyhow::{Context, bail};

        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        type ModeT = u16;
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        )))]
        type ModeT = u32;

        unsafe extern "C" {
            fn mkfifo(pathname: *const c_char, mode: ModeT) -> c_int;
        }

        let dir = tempfile::Builder::new()
            .prefix("bimetal-jobserver-")
            .tempdir()
            .context("failed to create temporary directory for jobserver")?;
        let fifo_path = dir.path().join("fifo");
        let c_path = CString::new(fifo_path.as_os_str().as_bytes())
            .context("jobserver FIFO path contains an interior NUL byte")?;
        // SAFETY: `c_path` is a valid NUL-terminated path pointing into a
        // freshly created private temporary directory.
        let rc = unsafe { mkfifo(c_path.as_ptr(), 0o600) };
        if rc != 0 {
            let error = io::Error::last_os_error();
            bail!(
                "failed to create jobserver FIFO at {}: {error}",
                fifo_path.display()
            );
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo_path)
            .with_context(|| format!("failed to open jobserver FIFO at {}", fifo_path.display()))?;
        if initial_tokens > 0 {
            let tokens = vec![b'+'; initial_tokens];
            file.write_all(&tokens)
                .context("failed to seed jobserver tokens")?;
        }
        Ok(Self {
            _dir: dir,
            fifo_path,
            file: Mutex::new(file),
        })
    }

    fn makeflags(&self) -> OsString {
        let mut value = OsString::from("--jobserver-auth=fifo:");
        value.push(&self.fifo_path);
        value
    }

    fn release_one(&self) {
        use std::io::Write;

        let mut file = self
            .file
            .lock()
            .expect("jobserver FIFO lock is never held across a panic");
        let _ = file.write_all(b"+");
    }
}

#[cfg(windows)]
struct PlatformJobserver {
    name: String,
    handle: *mut c_void,
}

// SAFETY: A Win32 semaphore handle is process-wide and safe to signal from any
// thread; `Drop` runs once when `PlatformJobserver` is destroyed.
#[cfg(windows)]
unsafe impl Send for PlatformJobserver {}
// SAFETY: `ReleaseSemaphore` is thread-safe on a Win32 semaphore handle.
#[cfg(windows)]
unsafe impl Sync for PlatformJobserver {}

#[cfg(windows)]
impl PlatformJobserver {
    fn new(initial_tokens: usize, max_tokens: usize) -> Result<Self> {
        use std::ffi::{CString, c_char};
        use std::ptr;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use anyhow::{Context, bail};

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateSemaphoreA(
                attributes: *mut c_void,
                initial_count: i32,
                maximum_count: i32,
                name: *const c_char,
            ) -> *mut c_void;
        }

        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("bimetal-jobserver-{}-{id}", process::id());
        let c_name = CString::new(name.as_str()).context("jobserver semaphore name")?;
        let initial = i32::try_from(initial_tokens).unwrap_or(i32::MAX);
        let maximum = i32::try_from(max_tokens.max(1)).unwrap_or(i32::MAX);
        // SAFETY: `c_name` is NUL-terminated and `attributes` is NULL for default security.
        let handle =
            unsafe { CreateSemaphoreA(ptr::null_mut(), initial, maximum, c_name.as_ptr()) };
        if handle.is_null() {
            let error = io::Error::last_os_error();
            bail!("failed to create jobserver semaphore `{name}`: {error}");
        }
        Ok(Self { name, handle })
    }

    fn makeflags(&self) -> OsString {
        OsString::from(format!("--jobserver-auth={}", self.name))
    }

    fn release_one(&self) {
        use std::ptr;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn ReleaseSemaphore(
                handle: *mut c_void,
                release_count: i32,
                previous_count: *mut i32,
            ) -> i32;
        }

        // SAFETY: `self.handle` is a live semaphore handle owned until `Drop`.
        unsafe {
            let _ = ReleaseSemaphore(self.handle, 1, ptr::null_mut());
        }
    }
}

#[cfg(windows)]
impl Drop for PlatformJobserver {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CloseHandle(handle: *mut c_void) -> i32;
        }

        // SAFETY: `self.handle` was returned by `CreateSemaphoreA` and closed once here.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

#[cfg(not(any(unix, windows)))]
struct PlatformJobserver;

#[cfg(not(any(unix, windows)))]
impl PlatformJobserver {
    fn new(_initial_tokens: usize, _max_tokens: usize) -> Result<Self> {
        Ok(Self)
    }

    fn makeflags(&self) -> OsString {
        OsString::new()
    }

    fn release_one(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cargo_job_specifications() {
        assert_eq!(parse_jobs_spec("4", 8), Some(4));
        assert_eq!(parse_jobs_spec("default", 8), Some(8));
        assert_eq!(parse_jobs_spec("-2", 8), Some(6));
        assert_eq!(parse_jobs_spec("-10", 4), Some(1));
        assert_eq!(parse_jobs_spec("0", 8), None);
        assert_eq!(parse_jobs_spec("invalid", 8), None);
    }

    #[cfg(unix)]
    #[test]
    fn owned_fifo_jobserver_seeds_and_releases_exact_tokens() {
        use std::io::Read;

        let platform = PlatformJobserver::new(1, 4).expect("create FIFO jobserver");
        let flags = platform.makeflags();
        assert!(
            flags
                .to_string_lossy()
                .starts_with("--jobserver-auth=fifo:"),
            "{flags:?}"
        );
        // Simulate 2 concurrent builds finishing: 1 initial token + 2 released = 3 tokens.
        platform.release_one();
        platform.release_one();
        let mut buf = [0_u8; 3];
        let mut file = platform.file.lock().unwrap();
        file.read_exact(&mut buf).expect("read 3 tokens");
        assert_eq!(&buf, b"+++");
    }
}
