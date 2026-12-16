//! The `bimetal` command as the `RUSTC_WRAPPER` of the link crate's builds.
//!
//! In every compilation for the build's target, the wrapper adds Bimetal's
//! flags, which give local directories portable names (see `remap`), after
//! the user's, replaces `-C metadata` with a hash of what names the crate in
//! every checkout, and then runs the user's own wrapper, such as sccache.
//! Build scripts and procedural macros pass through unchanged.
//! `docs/internals/reproducible.md` says why.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use bimetal_ir::hash;
use serde::{Deserialize, Serialize};

/// The variable that holds Bimetal's flags for the wrapper, separated as in
/// `CARGO_ENCODED_RUSTFLAGS`. A `bimetal` process that has it is the wrapper.
const FLAGS: &str = "BIMETAL_RUSTC_FLAGS";

/// The variable that names the user's own wrapper.
const USER_WRAPPER: &str = "BIMETAL_RUSTC_WRAPPER";

/// Per-link-crate linker flags injected only when compiling a matching link
/// crate (for example macOS `-Wl,-install_name` and `-undefined dynamic_lookup`).
const LINK_TARGETS: &str = "BIMETAL_LINK_TARGETS";

/// The separator of the flags in [`FLAGS`].
const SEPARATOR: &str = "\u{1f}";

/// Per-link-crate rustc flags injected by [`run`] when Cargo compiles
/// `package_name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LinkTargetOverride {
    /// Cargo package name of the synthetic link crate (`bimetal-link-<key>`).
    pub(crate) package_name: String,
    /// Extra rustc arguments (such as macOS linker flags) applied only to this
    /// link crate.
    pub(crate) link_args: Vec<String>,
}

/// Make the Cargo build `command` run rustc through this executable, which
/// adds `flags`, applies any per-link-crate `overrides`, and then runs through
/// `user_wrapper`.
///
/// # Errors
///
/// Returns an error when the running executable cannot be found.
pub(crate) fn wrap(
    command: &mut Command,
    flags: &[String],
    overrides: &[LinkTargetOverride],
    user_wrapper: Option<&Path>,
) -> Result<()> {
    let executable = env::current_exe().context("cannot find the bimetal executable")?;
    command
        .env("RUSTC_WRAPPER", executable)
        .env(FLAGS, flags.join(SEPARATOR));
    if overrides.is_empty() {
        command.env_remove(LINK_TARGETS);
    } else {
        let encoded = serde_json::to_string(overrides)
            .context("failed to serialize per-link-crate rustc overrides")?;
        command.env(LINK_TARGETS, encoded);
    }
    match user_wrapper {
        Some(wrapper) => command.env(USER_WRAPPER, wrapper),
        None => command.env_remove(USER_WRAPPER),
    };
    Ok(())
}

/// Run rustc for the build that [`wrap`] set up, if it started this process,
/// and return its exit status.
#[must_use]
pub(crate) fn run() -> Option<i32> {
    let flags = env::var(FLAGS).ok()?;
    // Cargo runs `bimetal rustc ...`, or `bimetal <workspace wrapper> rustc ...`.
    let mut arguments = env::args_os().skip(1);
    let Some(program) = env::var_os(USER_WRAPPER).or_else(|| arguments.next()) else {
        eprintln!("error: Cargo ran bimetal as its rustc wrapper without a compiler");
        return Some(1);
    };
    let mut arguments: Vec<OsString> = arguments.collect();
    let has_response_files = arguments
        .iter()
        .any(|argument| argument.to_str().is_some_and(|text| text.starts_with('@')));
    let direct_target = arguments.iter().any(|argument| {
        argument
            .to_str()
            .is_some_and(|text| text == "--target" || text.starts_with("--target="))
    });
    // Build scripts, proc-macros, and version queries have neither `--target`
    // nor `@file` response files, so pass them straight through.
    if !direct_target && !has_response_files {
        let mut command = Command::new(&program);
        command.args(&arguments);
        return Some(execute(command, &program));
    }
    let response_files = if has_response_files {
        read_response_files(&arguments)
    } else {
        Vec::new()
    };
    let for_target = direct_target || response_files_target(&response_files);
    let mut command = Command::new(&program);
    if for_target {
        let flags: Vec<&str> = flags.split(SEPARATOR).collect();
        // Cargo gives every compilation the directory of its package.
        if let Some(manifest_directory) = env::var_os("CARGO_MANIFEST_DIR") {
            let expanded = expand(&arguments, &response_files);
            let metadata = portable_metadata(&expanded, Path::new(&manifest_directory), &flags);
            if let Err(error) = set_metadata(&mut arguments, &response_files, &metadata) {
                eprintln!("error: {error:#}");
                return Some(1);
            }
        }
        command.args(&arguments);
        command.args(&flags);
        if let Ok(package_name) = env::var("CARGO_PKG_NAME")
            && let Some(target_override) = matching_override(&package_name)
        {
            command.args(&target_override.link_args);
        }
    } else {
        command.args(&arguments);
    }
    Some(execute(command, &program))
}

/// Return the [`LinkTargetOverride`] for `package_name` from [`LINK_TARGETS`],
/// skipping JSON parsing for dependency crates whose names are not present.
#[must_use]
fn matching_override(package_name: &str) -> Option<LinkTargetOverride> {
    let encoded = env::var(LINK_TARGETS).ok()?;
    parse_matching_override(&encoded, package_name)
}

/// Parse `encoded` JSON overrides and return the one for `package_name`, if any.
#[must_use]
fn parse_matching_override(encoded: &str, package_name: &str) -> Option<LinkTargetOverride> {
    if !encoded.contains(package_name) {
        return None;
    }
    let overrides: Vec<LinkTargetOverride> = serde_json::from_str(encoded).ok()?;
    overrides
        .into_iter()
        .find(|entry| entry.package_name == package_name)
}

/// Read every `@path` response file named in `arguments` once.
fn read_response_files(arguments: &[OsString]) -> Vec<(String, io::Result<String>)> {
    let mut files = Vec::new();
    for argument in arguments {
        if let Some(file) = argument.to_str().and_then(|text| text.strip_prefix('@')) {
            files.push((file.to_owned(), fs::read_to_string(file)));
        }
    }
    files
}

/// Return whether any read `@path` response file names an explicit target.
fn response_files_target(files: &[(String, io::Result<String>)]) -> bool {
    files.iter().any(|(_, contents)| {
        contents.as_ref().is_ok_and(|text| {
            text.lines()
                .any(|line| line == "--target" || line.starts_with("--target="))
        })
    })
}

/// Return the arguments of a rustc call that are UTF-8, with the lines of each
/// `@path` file in its place. Cargo moves the arguments into such a file, one
/// per line, when the command line is too long.
#[must_use]
fn expand<'a>(
    arguments: &'a [OsString],
    files: &'a [(String, io::Result<String>)],
) -> Vec<&'a str> {
    let mut expanded = Vec::with_capacity(arguments.len());
    let mut file_index = 0;
    for argument in arguments.iter().filter_map(|argument| argument.to_str()) {
        if argument.starts_with('@') {
            if let Some((_, Ok(contents))) = files.get(file_index) {
                expanded.extend(contents.lines());
            }
            file_index += 1;
        } else {
            expanded.push(argument);
        }
    }
    expanded
}

/// Return whether rustc compiles for an explicit target, as Cargo has it do
/// for each crate of a build that names one.
#[cfg(test)]
#[must_use]
fn compiles_for_target(arguments: &[&str]) -> bool {
    arguments
        .iter()
        .any(|argument| *argument == "--target" || argument.starts_with("--target="))
}

/// Set the `-C metadata` among `arguments`, and in the `@path` files that they
/// name, to `metadata`.
///
/// # Errors
///
/// Returns an error when an `@path` file cannot be read or rewritten.
fn set_metadata(
    arguments: &mut [OsString],
    files: &[(String, io::Result<String>)],
    metadata: &str,
) -> Result<()> {
    replace_metadata(arguments, metadata);
    for (file, contents) in files {
        let contents = match contents {
            Ok(contents) => contents,
            Err(error) => {
                return Err(anyhow::Error::msg(format!(
                    "failed to read {file}: {error}"
                )));
            }
        };
        let mut lines: Vec<OsString> = contents.lines().map(OsString::from).collect();
        if replace_metadata(&mut lines, metadata) {
            let mut rewritten = String::with_capacity(contents.len());
            for line in lines {
                rewritten.push_str(line.to_str().expect("the lines of a string are UTF-8"));
                rewritten.push('\n');
            }
            fs::write(file, rewritten).with_context(|| format!("failed to rewrite {file}"))?;
        }
    }
    Ok(())
}

/// Return the `-C metadata` of the crate in `manifest_directory` that
/// `arguments` compile, which hashes only what every host and checkout sees
/// the same.
#[must_use]
fn portable_metadata(
    arguments: &[impl AsRef<str>],
    manifest_directory: &Path,
    flags: &[&str],
) -> String {
    let mut hasher = hash::Fnv1a::new();
    hasher.update(portable_path(manifest_directory, flags).as_bytes());
    for (index, argument) in arguments.iter().enumerate() {
        let argument = argument.as_ref();
        for option in ["--crate-name", "--crate-type", "--cfg"] {
            let value = if argument == option {
                arguments.get(index + 1).map(AsRef::as_ref)
            } else {
                argument
                    .strip_prefix(option)
                    .and_then(|value| value.strip_prefix('='))
            };
            if let Some(value) = value {
                hasher.update(b"\0");
                hasher.update(option.as_bytes());
                hasher.update(b"=");
                hasher.update(value.as_bytes());
            }
        }
    }
    format!("{:016x}", hasher.finish())
}

/// Write `path` as rustc does under the `--remap-path-prefix` flags among
/// `flags`, which apply the last mapping that matches, with `/` between its
/// components.
#[must_use]
fn portable_path(path: &Path, flags: &[&str]) -> String {
    let remap = flags.iter().rev().find_map(|flag| {
        let (local, portable) = flag
            .strip_prefix("--remap-path-prefix=")?
            .rsplit_once('=')?;
        Some((portable, path.strip_prefix(local).ok()?))
    });
    let Some((portable, below)) = remap else {
        return path.to_string_lossy().replace('\\', "/");
    };
    let mut written = portable.to_owned();
    for component in below {
        if !written.is_empty() && !written.ends_with('/') {
            written.push('/');
        }
        written.push_str(&component.to_string_lossy());
    }
    written
}

/// Set each `-C metadata` value among `arguments` to `metadata`, and return
/// whether there was one.
fn replace_metadata(arguments: &mut [OsString], metadata: &str) -> bool {
    let mut replaced = false;
    let mut codegen_option = false;
    for argument in arguments {
        let text = argument.to_str().unwrap_or_default();
        let prefix = if codegen_option {
            Some("metadata=").filter(|prefix| text.starts_with(prefix))
        } else {
            ["-Cmetadata=", "--codegen=metadata="]
                .into_iter()
                .find(|prefix| text.starts_with(prefix))
        };
        codegen_option = matches!(text, "-C" | "--codegen");
        if let Some(prefix) = prefix {
            *argument = format!("{prefix}{metadata}").into();
            replaced = true;
        }
    }
    replaced
}

/// Replace this process with `command`.
#[cfg(unix)]
fn execute(mut command: Command, program: &OsStr) -> i32 {
    use std::os::unix::process::CommandExt;

    let error = command.exec();
    eprintln!("error: failed to run {}: {error}", program.display());
    1
}

/// Run `command`, and return its exit status.
#[cfg(not(unix))]
fn execute(mut command: Command, program: &OsStr) -> i32 {
    match command.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("error: failed to run {}: {error}", program.display());
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn for_target(values: &[&str]) -> bool {
        let args = arguments(values);
        let files = read_response_files(&args);
        compiles_for_target(&expand(&args, &files))
    }

    #[test]
    fn only_compilations_for_the_target_take_the_flags() {
        assert!(for_target(&[
            "rustc",
            "--crate-name",
            "app",
            "--target",
            "wasm32-unknown-unknown",
        ]));
        assert!(for_target(&["rustc", "--target=wasm32-unknown-unknown"]));
        // A build script, a procedural macro, and Cargo's version query.
        assert!(!for_target(&[
            "rustc",
            "--crate-name",
            "build_script_build"
        ]));
        assert!(!for_target(&["rustc", "-vV"]));

        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("arguments");
        fs::write(
            &file,
            "--crate-name\napp\n--target\nwasm32-unknown-unknown\n",
        )
        .unwrap();
        let argument = format!("@{}", file.display());
        assert!(for_target(&["rustc", &argument]));
    }

    #[test]
    fn metadata_is_the_same_wherever_the_build_runs() {
        let compilation = |features: &str| {
            strings(&[
                "--crate-name",
                "serde",
                "--crate-type",
                "lib",
                "--cfg",
                features,
                "-C",
                "metadata=2b331c2f8acacdca",
                "--target",
                "wasm32-unknown-unknown",
            ])
        };
        let macos = ["--remap-path-prefix=/Users/ada/.cargo=/cargo"];
        let linux = ["--remap-path-prefix=/home/runner/.cargo=/cargo"];
        let package = |home: &str, version: &str| {
            Path::new(home).join(format!(
                "registry/src/index.crates.io-1949cf8c6b5b557f/serde-{version}"
            ))
        };
        let std = compilation("feature=\"std\"");
        let metadata = portable_metadata(&std, &package("/Users/ada/.cargo", "1.0.229"), &macos);

        assert_eq!(
            portable_metadata(&std, &package("/home/runner/.cargo", "1.0.229"), &linux),
            metadata
        );
        // Another version or other features make another crate.
        assert_ne!(
            portable_metadata(&std, &package("/Users/ada/.cargo", "1.0.230"), &macos),
            metadata
        );
        assert_ne!(
            portable_metadata(
                &compilation("feature=\"alloc\""),
                &package("/Users/ada/.cargo", "1.0.229"),
                &macos
            ),
            metadata
        );
    }

    #[test]
    fn metadata_is_replaced_on_the_command_line_and_in_argument_files() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("arguments");
        fs::write(
            &file,
            "--crate-name\napp\n-C\nmetadata=0123\n--target\nwasm32-unknown-unknown\n",
        )
        .unwrap();
        let flags = ["--remap-path-prefix=/work/app="];
        let mut command_line =
            arguments(&["rustc", "-Cmetadata=4567", &format!("@{}", file.display())]);
        let files = read_response_files(&command_line);
        let metadata = portable_metadata(
            &expand(&command_line, &files),
            Path::new("/work/app"),
            &flags,
        );
        set_metadata(&mut command_line, &files, &metadata).unwrap();

        assert_eq!(
            command_line[1],
            OsString::from(format!("-Cmetadata={metadata}"))
        );
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            format!(
                "--crate-name\napp\n-C\nmetadata={metadata}\n--target\nwasm32-unknown-unknown\n"
            )
        );
    }

    #[test]
    fn link_target_overrides_match_only_named_link_crates() {
        let overrides = vec![
            LinkTargetOverride {
                package_name: "bimetal-link-aaaa".to_owned(),
                link_args: vec![
                    "-C".to_owned(),
                    "link-arg=-Wl,-install_name,@rpath/native.abi3.so".to_owned(),
                ],
            },
            LinkTargetOverride {
                package_name: "bimetal-link-bbbb".to_owned(),
                link_args: vec!["-C".to_owned(), "strip=none".to_owned()],
            },
        ];
        let encoded = serde_json::to_string(&overrides).unwrap();

        assert_eq!(
            parse_matching_override(&encoded, "bimetal-link-aaaa"),
            Some(overrides[0].clone())
        );
        assert_eq!(
            parse_matching_override(&encoded, "bimetal-link-bbbb"),
            Some(overrides[1].clone())
        );
        assert_eq!(parse_matching_override(&encoded, "serde"), None);
    }
}
