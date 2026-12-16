//! Command-line syntax and argument types.
//!
//! These types describe accepted input only. Execution and reporting remain in
//! `commands`, which keeps parsing independently testable and free of effects.

use std::path::PathBuf;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};

use crate::project::CompileKind;

#[derive(Debug, Parser)]
#[command(
    name = "bimetal",
    version,
    about = "Build one Rust API for Python, TypeScript, and C"
)]
pub(crate) struct Cli {
    /// Print the result as JSON for scripts.
    #[arg(long, global = true)]
    pub(crate) json: bool,
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Create a new application.
    New(NewArgs),
    /// Build the packages that bimetal.toml turns on.
    Build(BuildArgs),
    /// Check that the generated files match the Rust sources.
    Check(CheckArgs),
    /// Pre-compile third-party crates for Bimetal's link crates without
    /// building workspace packages or modifying `bimetal.toml`.
    Warmup(WarmupArgs),
}

/// Host target selectable with `bimetal build --only`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum BuildTarget {
    /// Python CPython extension and generated package.
    Python,
    /// WebAssembly module and generated npm package.
    Wasm,
    /// Native Node.js addon and generated npm package.
    Node,
}

impl BuildTarget {
    /// Convert into the internal [`CompileKind`].
    #[must_use]
    pub(crate) const fn compile_kind(self) -> CompileKind {
        match self {
            Self::Python => CompileKind::Python,
            Self::Wasm => CompileKind::Wasm,
            Self::Node => CompileKind::Native,
        }
    }
}

/// Build target selectable with `bimetal warmup --only`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum WarmupTarget {
    /// Third-party dependencies for Python extensions.
    Python,
    /// Third-party dependencies for WebAssembly modules.
    Wasm,
    /// Third-party dependencies for Node.js addons.
    Node,
    /// Third-party dependencies for contract discovery (`bimetal check`).
    Discovery,
}

impl WarmupTarget {
    /// Convert into the internal [`CompileKind`].
    #[must_use]
    pub(crate) const fn compile_kind(self) -> CompileKind {
        match self {
            Self::Python => CompileKind::Python,
            Self::Wasm => CompileKind::Wasm,
            Self::Node => CompileKind::Native,
            Self::Discovery => CompileKind::Discovery,
        }
    }
}

/// Arguments for commands that operate on one or more applications.
#[derive(Debug, Args)]
pub(crate) struct ProjectArgs {
    /// One or more `bimetal.toml` files, or their directories [default: the
    /// `bimetal.toml` of the current directory or its nearest parent].
    #[arg(long, value_name = "PATH")]
    pub(crate) config: Vec<PathBuf>,
    /// Operate on every Bimetal application in the current Cargo workspace.
    #[arg(long, conflicts_with = "config")]
    pub(crate) workspace: bool,
    /// Fail rather than update Cargo.lock.
    #[arg(long)]
    pub(crate) locked: bool,
    /// Build without the network.
    #[arg(long)]
    pub(crate) offline: bool,
    /// Both `--locked` and `--offline`.
    #[arg(long)]
    pub(crate) frozen: bool,
}

/// Arguments for `bimetal build`.
#[derive(Debug, Args)]
pub(crate) struct BuildArgs {
    #[command(flatten)]
    pub(crate) project: ProjectArgs,
    /// Compile everything even when the fingerprints match.
    #[arg(long)]
    pub(crate) force: bool,
    /// Use fast local optimization (`opt-level = 1`, no LTO) for WebAssembly
    /// without updating `[generated]` in `bimetal.toml`.
    #[arg(long)]
    pub(crate) fast: bool,
    /// Build only the named target(s) (`python`, `wasm`, `node`), leaving
    /// `[generated]` in `bimetal.toml` untouched when an enabled host is
    /// skipped.
    #[arg(long, value_enum, value_name = "TARGET")]
    pub(crate) only: Vec<BuildTarget>,
}

/// Arguments for `bimetal check`.
#[derive(Debug, Args)]
pub(crate) struct CheckArgs {
    #[command(flatten)]
    pub(crate) project: ProjectArgs,
    /// Compile even when the fingerprints match, and compare the result with
    /// every committed generated file.
    #[arg(long)]
    pub(crate) rebuild: bool,
}

/// Arguments for `bimetal warmup`.
#[derive(Debug, Args)]
pub(crate) struct WarmupArgs {
    #[command(flatten)]
    pub(crate) project: ProjectArgs,
    /// Warm only third-party dependencies reachable from the named Cargo
    /// workspace package(s) without requiring `bimetal.toml`. Under
    /// `features = "workspace"`, workspace-unified features are preserved.
    #[arg(
        short = 'p',
        long,
        value_name = "PACKAGE",
        conflicts_with_all = ["config", "workspace"]
    )]
    pub(crate) package: Vec<String>,
    /// Warm only the named target(s) (`python`, `wasm`, `node`, `discovery`).
    #[arg(long, value_enum, value_name = "TARGET")]
    pub(crate) only: Vec<WarmupTarget>,
    /// Warm the `--fast` WebAssembly cache instead of release WebAssembly.
    #[arg(long)]
    pub(crate) fast: bool,
}

/// Arguments for `bimetal new`.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("bimetal").args(["bimetal_path", "bimetal_git"])))]
#[command(group(ArgGroup::new("reference").args(["tag", "branch", "rev"])))]
pub(crate) struct NewArgs {
    /// Directory to create. Its name becomes the application name.
    pub(crate) directory: PathBuf,
    /// Depend on the Bimetal checkout in this directory, not on crates.io.
    #[arg(long, value_name = "DIRECTORY")]
    pub(crate) bimetal_path: Option<PathBuf>,
    /// Depend on Bimetal from this git repository, not on crates.io.
    #[arg(long, value_name = "URL")]
    pub(crate) bimetal_git: Option<String>,
    /// Use this git tag of Bimetal.
    #[arg(long, requires = "bimetal_git", conflicts_with = "bimetal_path")]
    pub(crate) tag: Option<String>,
    /// Use this git branch of Bimetal.
    #[arg(long, requires = "bimetal_git", conflicts_with = "bimetal_path")]
    pub(crate) branch: Option<String>,
    /// Use this git commit of Bimetal.
    #[arg(long, requires = "bimetal_git", conflicts_with = "bimetal_path")]
    pub(crate) rev: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_takes_one_bimetal_source_at_most() {
        assert!(Cli::try_parse_from(["bimetal", "new", "app"]).is_ok());
        assert!(Cli::try_parse_from(["bimetal", "new", "app", "--tag", "v1"]).is_err());
        assert!(
            Cli::try_parse_from([
                "bimetal",
                "new",
                "app",
                "--bimetal-path",
                "../bimetal",
                "--bimetal-git",
                "https://example.com/bimetal"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "bimetal",
                "new",
                "app",
                "--bimetal-path",
                "../bimetal",
                "--tag",
                "v1"
            ])
            .is_err()
        );

        let parsed = Cli::try_parse_from([
            "bimetal",
            "new",
            "app",
            "--bimetal-git",
            "https://example.com/bimetal",
            "--tag",
            "v1.0.0",
        ])
        .expect("parse new");
        let Command::New(args) = parsed.command else {
            panic!("expected new command");
        };
        assert_eq!(args.tag.as_deref(), Some("v1.0.0"));
    }

    #[test]
    fn build_and_check_accept_multiple_configs_or_workspace() {
        let parsed = Cli::try_parse_from([
            "bimetal",
            "check",
            "--config",
            "a/bimetal.toml",
            "--config",
            "b/bimetal.toml",
        ])
        .expect("parse repeated --config");
        let Command::Check(args) = parsed.command else {
            panic!("expected check command");
        };
        assert_eq!(
            args.project.config,
            [
                PathBuf::from("a/bimetal.toml"),
                PathBuf::from("b/bimetal.toml")
            ]
        );
        assert!(
            Cli::try_parse_from([
                "bimetal",
                "build",
                "--workspace",
                "--config",
                "a/bimetal.toml"
            ])
            .is_err()
        );
        let parsed = Cli::try_parse_from([
            "bimetal",
            "build",
            "--workspace",
            "--only",
            "python",
            "--fast",
        ])
        .expect("parse workspace build with --only and --fast");
        let Command::Build(args) = parsed.command else {
            panic!("expected build command");
        };
        assert!(args.project.workspace);
        assert!(args.fast);
        assert_eq!(args.only, [BuildTarget::Python]);
    }

    #[test]
    fn warmup_parses_targets_and_flags() {
        let parsed = Cli::try_parse_from([
            "bimetal", "warmup", "--locked", "--only", "python", "--only", "wasm", "--fast",
        ])
        .expect("parse warmup");
        let Command::Warmup(args) = parsed.command else {
            panic!("expected warmup command");
        };
        assert!(args.project.locked);
        assert!(args.fast);
        assert!(args.package.is_empty());
        assert_eq!(args.only, [WarmupTarget::Python, WarmupTarget::Wasm]);

        let parsed = Cli::try_parse_from([
            "bimetal",
            "warmup",
            "--locked",
            "-p",
            "hub",
            "--package",
            "contracts",
            "--only",
            "python",
        ])
        .expect("parse warmup with --package");
        let Command::Warmup(args) = parsed.command else {
            panic!("expected warmup command");
        };
        assert_eq!(args.package, ["hub", "contracts"]);
        assert_eq!(args.only, [WarmupTarget::Python]);

        assert!(
            Cli::try_parse_from(["bimetal", "warmup", "--package", "hub", "--config", "hub"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["bimetal", "warmup", "--package", "hub", "--workspace"]).is_err()
        );
    }
}
