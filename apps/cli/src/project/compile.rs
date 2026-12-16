//! Compiling the targets of one or more link crates, sharing one jobserver.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use std::{env, panic};

use anyhow::{Context, Result, bail};

use crate::cargo::rustc_wrapper::LinkTargetOverride;
use crate::cargo::{self, Jobserver, PathRemaps, Resolution, messages, rustc_wrapper};
use crate::output::{self, Platform};

use super::Project;
use super::link::LinkCrate;

/// The target triple of the Wasm build.
const WASM_TARGET: &str = "wasm32-unknown-unknown";

/// Linker arguments for every macOS library that Bimetal builds, which only
/// the link crate takes. The linker drops the debug symbols: Apple's `strip`,
/// which rustc would run instead, can misalign the string table, and dyld
/// then refuses the library.
const MACOS_LIBRARY_ARGUMENTS: [&str; 4] = ["-C", "strip=none", "-C", "link-arg=-Wl,-S"];

/// The macOS linker arguments that only the Python extension takes, whose
/// libpython symbols the interpreter provides when it loads the extension.
const MACOS_EXTENSION_ARGUMENTS: [&str; 4] =
    ["-C", "link-arg=-undefined", "-C", "link-arg=dynamic_lookup"];

/// The profile of the discovery build, which runs once to describe the
/// contract, and so skips optimization and debug info. It inherits the release
/// profile of the extension, so that both see the same `cfg(debug_assertions)`,
/// and its own directories hold no Cargo lock that the extension waits for.
const DISCOVERY_PROFILE: &str = "bimetal-discovery";

/// Base settings of [`DISCOVERY_PROFILE`]. Incremental compilation is added
/// separately so CI environments default to `incremental=false` and
/// `CARGO_INCREMENTAL` is honored when set.
const DISCOVERY_BASE_SETTINGS: [&str; 6] = [
    "inherits='release'",
    "opt-level=0",
    "debug=0",
    "lto=false",
    "codegen-units=256",
    // A panic during discovery must not abort the `bimetal` command, which
    // loads the library.
    "panic='unwind'",
];

/// The profile of the Node.js addon. Its own directories hold no Cargo lock
/// that the Python extension, which keeps the release profile, waits for.
const NATIVE_PROFILE: &str = "bimetal-native";

/// The settings of [`NATIVE_PROFILE`]. The addon reports a panic only if it
/// unwinds, whatever the application's profile says.
const NATIVE_SETTINGS: [&str; 2] = ["inherits='release'", "panic='unwind'"];

/// The directory of release Wasm builds in Bimetal's part of the target
/// directory. Cargo fingerprints neither the rustc wrapper nor what it
/// changes, so the name changes whenever the wrapper compiles differently, and
/// a Wasm build never links what an older wrapper compiled.
const WASM_TARGET_DIRECTORY: &str = "wasm-2";

/// Separate target directory for `--fast` Wasm builds so fast local artifacts
/// never invalidate or mix with size-optimized release Wasm caches.
const WASM_FAST_TARGET_DIRECTORY: &str = "wasm-fast-2";

/// Optimization profile for WebAssembly builds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WasmOptimization {
    /// Reproducible size-optimized build (`opt-level = "s"`, fat LTO, 1 CGU).
    #[default]
    Release,
    /// Fast local iteration build (`opt-level = 1`, no LTO, 256 CGUs).
    Fast,
}

/// Target-specific build of a link crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum CompileKind {
    Discovery,
    Python,
    Wasm,
    /// The Node.js addon.
    Native,
}

impl CompileKind {
    /// Return the name of the build in messages.
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Discovery => "contract discovery",
            Self::Python => "Python extension",
            Self::Wasm => "WebAssembly module",
            Self::Native => "Node.js addon",
        }
    }

    /// Return the short CLI/JSON name of this build kind.
    #[must_use]
    pub(crate) const fn cli_name(self) -> &'static str {
        match self {
            Self::Discovery => "discovery",
            Self::Python => "python",
            Self::Wasm => "wasm",
            Self::Native => "node",
        }
    }

    /// Say that the application's code does not compile for this build.
    #[must_use]
    const fn compile_error(self) -> &'static str {
        match self {
            Self::Discovery => "your crate does not compile",
            Self::Python => "your crate does not compile into the Python extension",
            Self::Wasm => "your crate does not compile for WebAssembly",
            Self::Native => "your crate does not compile into the Node.js addon",
        }
    }
}

/// One link crate built inside a single Cargo invocation.
pub(super) struct CompileTarget {
    pub(super) package_name: String,
    pub(super) package_id: String,
    pub(super) shared_library_name: Option<String>,
    /// Reachable local Cargo package IDs for this application, used to scope
    /// build-script / env dep-info records when several apps build together.
    pub(super) local_package_ids: Option<BTreeSet<String>>,
}

/// Inputs for starting one Cargo build (single-app, multi-app workspace, or
/// third-party warmup).
pub(super) struct CompileRequest<'req> {
    pub(super) manifest: &'req Path,
    pub(super) working_dir: &'req Path,
    pub(super) target_directory: &'req Path,
    pub(super) link_crates: &'req Path,
    pub(super) host: &'req str,
    pub(super) resolution: Resolution,
    pub(super) remaps: PathRemaps,
    pub(super) remap_flags: &'req [String],
    pub(super) rustc_wrapper: Option<&'req Path>,
    pub(super) kind: CompileKind,
    pub(super) wasm_opt: WasmOptimization,
    pub(super) targets: Vec<CompileTarget>,
}

/// One running Cargo build of one or more link crate targets.
///
/// Cargo writes its JSON messages to an anonymous file, and a thread reads its
/// own output as it comes, so concurrent builds never stall on unread output.
/// Dropping an unfinished build kills Cargo, waits for it to exit, and returns
/// its slot to the shared [`Jobserver`].
pub(super) struct Compilation<'job> {
    jobserver: &'job Jobserver,
    released: bool,
    kind: CompileKind,
    remaps: PathRemaps,
    targets: Vec<CompileTarget>,
    started: Instant,
    child: Child,
    messages: File,
    /// The thread that reads Cargo's own output; see [`messages::read_output`].
    diagnostics: Option<JoinHandle<io::Result<Vec<u8>>>>,
}

impl<'job> Compilation<'job> {
    /// Start compiling one link crate target for a single application.
    pub(super) fn start(
        project: &Project,
        link: &LinkCrate,
        kind: CompileKind,
        wasm_opt: WasmOptimization,
        jobserver: &'job Jobserver,
    ) -> Result<Self> {
        let target = link.target(kind);
        let compile_target = CompileTarget {
            package_name: link.package_name.clone(),
            package_id: target.package_id.clone(),
            shared_library_name: project.shared_library_name(kind),
            local_package_ids: None,
        };
        Self::start_request(
            CompileRequest {
                manifest: &target.manifest,
                working_dir: &project.root,
                target_directory: &link.target_directory,
                link_crates: &link.link_crates,
                host: &link.host,
                resolution: project.resolution,
                remaps: link.remaps.clone(),
                remap_flags: &link.remap_flags,
                rustc_wrapper: link.rustc_wrapper.as_deref(),
                kind,
                wasm_opt,
                targets: vec![compile_target],
            },
            jobserver,
        )
    }

    /// Start compiling one Cargo request (single-app, multi-app batch, or
    /// third-party warmup when `targets` is empty).
    pub(super) fn start_request(
        request: CompileRequest<'_>,
        jobserver: &'job Jobserver,
    ) -> Result<Self> {
        let mut command = Command::new(cargo::executable());
        // The synthetic crate's lockfile is complete, so every build is locked.
        let resolution = Resolution {
            locked: true,
            ..request.resolution
        };
        // Bimetal reads Cargo's own messages, so they stay plain, and shows
        // rustc's diagnostics, in colour on a terminal.
        let message_format = if io::stderr().is_terminal() {
            "--message-format=json-diagnostic-rendered-ansi"
        } else {
            "--message-format=json"
        };
        command
            .args(["build", "--lib", "--color", "never", message_format])
            .args(resolution.flags())
            .arg("--manifest-path")
            .arg(request.manifest);
        for target in &request.targets {
            command.args(["-p", &target.package_name]);
        }
        jobserver.configure(&mut command);
        let target_directory = select_target(
            &mut command,
            request.target_directory,
            request.link_crates,
            request.host,
            request.kind,
            request.wasm_opt,
        );
        let overrides: Vec<LinkTargetOverride> = request
            .targets
            .iter()
            .filter_map(|target| {
                let link_args = link_arguments(
                    Platform::CURRENT,
                    request.kind,
                    target.shared_library_name.as_deref(),
                );
                (!link_args.is_empty()).then(|| LinkTargetOverride {
                    package_name: target.package_name.clone(),
                    link_args,
                })
            })
            .collect();
        rustc_wrapper::wrap(
            &mut command,
            request.remap_flags,
            &overrides,
            request.rustc_wrapper,
        )?;
        let messages = tempfile::tempfile()?;
        let mut child = command
            // Cargo reads the `.cargo/config.toml` files of the directory it
            // runs in, so every build of the application reads the same ones.
            .current_dir(request.working_dir)
            .env("CARGO_TARGET_DIR", target_directory)
            .stdin(Stdio::null())
            .stdout(messages.try_clone()?)
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to start the {} build", request.kind.label()))?;
        let output = child
            .stderr
            .take()
            .context("Cargo's output is not readable")?;
        let label = request.kind.label();
        Ok(Self {
            jobserver,
            released: false,
            kind: request.kind,
            remaps: request.remaps,
            targets: request.targets,
            started: Instant::now(),
            child,
            messages,
            diagnostics: Some(thread::spawn(move || messages::read_output(output, label))),
        })
    }

    /// Release this build's concurrent child slot back to the shared jobserver
    /// at most once.
    fn release_jobserver(&mut self) {
        if !self.released {
            self.released = true;
            self.jobserver.release_child();
        }
    }

    /// Wait for the build and parse its JSON messages, returning an error with
    /// restored source paths on failure.
    fn wait_messages(&mut self, warnings: &mut Warnings) -> Result<Vec<messages::CargoMessage>> {
        let label = self.kind.label();
        let status = self
            .child
            .wait()
            .with_context(|| format!("failed to compile the {label}"));
        self.release_jobserver();
        let status = status?;
        let parsed = messages::parse(&read_all(&mut self.messages)?);
        if !status.success() {
            let output = match self.diagnostics.take().map(JoinHandle::join) {
                Some(Ok(output)) => output?,
                Some(Err(panic)) => panic::resume_unwind(panic),
                None => Vec::new(),
            };
            let errors = messages::compiler_messages(&parsed, |level| level.starts_with("error"));
            let summary = if errors.is_empty() {
                format!("Cargo could not build the {label}")
            } else {
                self.kind.compile_error().to_owned()
            };
            let diagnostics = messages::compiler_messages(&parsed, |_| true).concat();
            let cargo_errors = messages::errors(&output);
            bail!(
                "{summary}:\n{}{}",
                self.remaps.restore_paths(&diagnostics),
                self.remaps.restore_paths(&cargo_errors)
            );
        }
        for warning in messages::compiler_messages(&parsed, |level| level == "warning") {
            warnings.show(self.remaps.restore_paths(&warning));
        }
        Ok(parsed)
    }

    /// Wait for a single- or multi-target build and return one [`Built`] per
    /// requested target in request order.
    pub(super) fn finish_batch(mut self, warnings: &mut Warnings) -> Result<Vec<Built>> {
        let label = self.kind.label();
        let parsed = self.wait_messages(warnings)?;
        let mut results = Vec::with_capacity(self.targets.len());
        for target in &self.targets {
            let files = messages::cdylib_files(&parsed, &target.package_id);
            let Some(library) = files.into_iter().find(|path| output::is_library(path)) else {
                bail!(
                    "Cargo did not report the {label} cdylib for `{}`",
                    target.package_name
                );
            };
            results.push(Built {
                kind: self.kind,
                package_name: target.package_name.clone(),
                library,
                records: cargo::dep_info::local_records(&parsed, target.local_package_ids.as_ref()),
            });
        }
        eprintln!(
            "  Compiled the {label} in {:.1}s",
            self.started.elapsed().as_secs_f64()
        );
        Ok(results)
    }

    /// Wait for a warmup build (which compiles an `rlib` of third-party
    /// dependencies without linking a `cdylib`).
    pub(super) fn finish_warmup(mut self, warnings: &mut Warnings) -> Result<()> {
        let label = self.kind.label();
        let _ = self.wait_messages(warnings)?;
        eprintln!(
            "  Warmed {label} dependencies in {:.1}s",
            self.started.elapsed().as_secs_f64()
        );
        Ok(())
    }
}

impl Drop for Compilation<'_> {
    fn drop(&mut self) {
        // A finished build has exited, so only an unfinished one is killed.
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.release_jobserver();
    }
}

/// Return the `incremental` setting for [`DISCOVERY_PROFILE`], or `None` when
/// `CARGO_INCREMENTAL` is explicitly set in the environment.
#[must_use]
fn discovery_incremental_setting() -> Option<&'static str> {
    if env::var_os("CARGO_INCREMENTAL").is_some() {
        return None;
    }
    if env::var_os("CI").is_some() {
        Some("incremental=false")
    } else {
        Some("incremental=true")
    }
}

/// Add the arguments that select the target, profile, features, and shared
/// build cache of a build of `kind` to `command`, and return the per-workspace
/// artifact directory for `CARGO_TARGET_DIR`.
///
/// Keeping `build.build-dir` in Cargo's shared target directory shares
/// compiled dependency caches across git worktrees, while giving each
/// workspace its own `CARGO_TARGET_DIR` isolates uplifted `cdylib` and `.d`
/// outputs so concurrent worktree builds never overwrite each other's
/// artifacts.
fn select_target(
    command: &mut Command,
    target_directory: &Path,
    link_crates: &Path,
    host: &str,
    kind: CompileKind,
    wasm_opt: WasmOptimization,
) -> PathBuf {
    let (build_dir, artifact_dir) = match kind {
        CompileKind::Discovery => {
            command.args(["--target", host, "--profile", DISCOVERY_PROFILE]);
            for setting in DISCOVERY_BASE_SETTINGS {
                command.args([
                    "--config",
                    &format!("profile.{DISCOVERY_PROFILE}.{setting}"),
                ]);
            }
            if let Some(incremental) = discovery_incremental_setting() {
                command.args([
                    "--config",
                    &format!("profile.{DISCOVERY_PROFILE}.{incremental}"),
                ]);
            }
            (
                target_directory.to_path_buf(),
                link_crates.join("artifacts"),
            )
        }
        CompileKind::Python => {
            // Only the extension enables `python`, so no binary links
            // libpython. `PanicException` needs a panic that unwinds.
            command
                .args([
                    "--target",
                    host,
                    "--release",
                    "--features",
                    "bimetal/python",
                    "--config",
                    "profile.release.panic='unwind'",
                ])
                .env(cargo::PYTHON_EXTENSION_VARIABLE, "1");
            (
                target_directory.to_path_buf(),
                link_crates.join("artifacts"),
            )
        }
        CompileKind::Wasm => {
            command.args([
                "--target",
                WASM_TARGET,
                "--release",
                "--config",
                &format!(
                    "target.{WASM_TARGET}.rustflags=['--cfg','getrandom_backend=\"wasm_js\"']"
                ),
            ]);
            let (settings, directory) = match wasm_opt {
                WasmOptimization::Release => (
                    ["opt-level='s'", "lto=true", "codegen-units=1"],
                    WASM_TARGET_DIRECTORY,
                ),
                WasmOptimization::Fast => (
                    ["opt-level=1", "lto=false", "codegen-units=256"],
                    WASM_FAST_TARGET_DIRECTORY,
                ),
            };
            for setting in settings {
                command.args(["--config", &format!("profile.release.{setting}")]);
            }
            // A separate build directory has its own Cargo lock, so Wasm
            // builds alongside the host-native targets.
            (
                target_directory.join("bimetal").join(directory),
                link_crates.join(format!("{directory}-artifacts")),
            )
        }
        CompileKind::Native => {
            command.args([
                "--target",
                host,
                "--profile",
                NATIVE_PROFILE,
                "--features",
                "bimetal/node",
            ]);
            for setting in NATIVE_SETTINGS {
                command.args(["--config", &format!("profile.{NATIVE_PROFILE}.{setting}")]);
            }
            (
                target_directory.to_path_buf(),
                link_crates.join("artifacts"),
            )
        }
    };
    command.args([
        "--config",
        &format!(
            "build.build-dir={}",
            crate::literal::quoted(&build_dir.to_string_lossy())
        ),
    ]);
    artifact_dir
}

/// Return the arguments that only the link crate's rustc takes: on macOS,
/// the linker arguments of every library that Bimetal builds, and the name
/// that it installs `library` under. The discovery library is loaded where
/// it is built, so it has no such name.
#[must_use]
fn link_arguments(platform: Platform, kind: CompileKind, library: Option<&str>) -> Vec<String> {
    let mut arguments = Vec::new();
    if platform != Platform::MacOs || kind == CompileKind::Wasm {
        return arguments;
    }
    if kind == CompileKind::Python {
        arguments.extend(MACOS_EXTENSION_ARGUMENTS.map(str::to_owned));
    }
    arguments.extend(MACOS_LIBRARY_ARGUMENTS.map(str::to_owned));
    if let Some(library) = library {
        arguments.extend([
            "-C".to_owned(),
            format!("link-arg=-Wl,-install_name,@rpath/{library}"),
        ]);
    }
    arguments
}

/// Read a build's output file from its start.
fn read_all(file: &mut File) -> Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};

    let mut contents = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.read_to_end(&mut contents)?;
    Ok(contents)
}

/// A finished build of one link crate target.
pub(super) struct Built {
    pub(super) kind: CompileKind,
    pub(super) package_name: String,
    /// The shared library, or the Wasm module, that the build produced, beside
    /// which Cargo writes the dep-info file of the build.
    pub(super) library: PathBuf,
    /// The files that name the environment variables that the build's local
    /// packages read; see [`cargo::dep_info::local_records`].
    pub(super) records: Vec<PathBuf>,
}

/// The warnings that the builds of one command have shown. The builds of
/// every target compile the same code, so each shows only the warnings that
/// no other build has shown, such as those of code for Wasm alone.
#[derive(Default)]
pub(super) struct Warnings {
    shown: BTreeSet<String>,
}

impl Warnings {
    /// Print a rendered warning unless a build showed it already.
    fn show(&mut self, rendered: String) {
        if !self.shown.contains(&rendered) {
            eprint!("{rendered}");
            self.shown.insert(rendered);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_macos_library_skips_apples_strip() {
        let strips = |arguments: &[String]| {
            arguments
                .windows(2)
                .any(|pair| pair[0] == "-C" && pair[1] == "strip=none")
        };
        for kind in [
            CompileKind::Discovery,
            CompileKind::Python,
            CompileKind::Native,
        ] {
            assert!(
                strips(&link_arguments(Platform::MacOs, kind, None)),
                "the {} would go through Apple's strip",
                kind.label()
            );
        }
        let extension = link_arguments(Platform::MacOs, CompileKind::Python, Some("_native.so"));
        assert!(extension.contains(&"link-arg=-Wl,-install_name,@rpath/_native.so".to_owned()));
        assert!(link_arguments(Platform::MacOs, CompileKind::Wasm, None).is_empty());
        assert!(
            link_arguments(Platform::Linux, CompileKind::Python, Some("_native.so")).is_empty()
        );
    }
}
