//! Command execution and user-visible reporting.
//!
//! This module is the orchestration boundary between parsed arguments and the
//! build pipeline. A command prints one result: readable text by default, or
//! JSON with `--json`, which reports a failure as JSON too.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::{env, fmt, fs};

use anyhow::{Context, Error, Result};
use serde::Serialize;

use crate::cargo::Resolution;
use crate::cli::{BuildArgs, CheckArgs, Cli, Command, ProjectArgs, WarmupArgs};
use crate::config::{Config, Host, WorkspaceFeatures, WorkspaceSettings};
use crate::output::OutOfSync;
use crate::project::{
    self, BuildOptions, BuildReport, BuildStatus, CheckReport, HostReport, Project,
    TargetFilterMode, WarmupOptions, WarmupReport, WorkspaceSession,
};
use crate::scaffold::{self, NewReport};

/// Run one parsed command, and with `--json` also print a failure on
/// `stdout` as `{"status": "error", "error": "..."}`. The error is returned
/// either way, so the process reports it on stderr and exits with status 1.
pub(crate) fn run(cli: Cli, stdout: &mut dyn Write) -> Result<()> {
    let json = cli.json;
    let result = execute(cli, stdout);
    if json && let Err(error) = &result {
        write_json(stdout, &ErrorReport::new(error))?;
    }
    result
}

/// Execute one parsed command using an explicit output stream.
fn execute(cli: Cli, stdout: &mut dyn Write) -> Result<()> {
    let json = cli.json;
    match cli.command {
        Command::New(args) => report(stdout, json, &scaffold::create(&args)?),
        Command::Build(args) => execute_build(args, json, stdout),
        Command::Check(args) => execute_check(args, json, stdout),
        Command::Warmup(args) => execute_warmup(args, json, stdout),
    }
}

/// Execute `bimetal build` for one or multiple applications.
fn execute_build(args: BuildArgs, json: bool, stdout: &mut dyn Write) -> Result<()> {
    let options = BuildOptions {
        force: args.force,
        fast: args.fast,
        only: args
            .only
            .iter()
            .map(|target| target.compile_kind())
            .collect(),
    };
    let resolution = resolution(&args.project);
    if is_multi_app(&args.project) {
        let (mut session, configs) = open_multi_session(&args.project, resolution)?;
        let filter_mode = if args.project.workspace {
            TargetFilterMode::Workspace
        } else {
            TargetFilterMode::Strict
        };
        let applications = project::build_many(&mut session, configs, &options, filter_mode)?;
        report(stdout, json, &MultiBuildReport::new(applications))
    } else {
        let application = read_single_project(&args.project, resolution)?;
        report(stdout, json, &project::build(&application, &options)?)
    }
}

/// Execute `bimetal check` for one or multiple applications.
fn execute_check(args: CheckArgs, json: bool, stdout: &mut dyn Write) -> Result<()> {
    // A check writes nothing, Cargo.lock included.
    let resolution = Resolution {
        locked: true,
        ..resolution(&args.project)
    };
    if is_multi_app(&args.project) {
        let (mut session, configs) = open_multi_session(&args.project, resolution)?;
        let applications = project::check_many(&mut session, configs, args.rebuild)?;
        report(stdout, json, &MultiCheckReport { applications })
    } else {
        let application = read_single_project(&args.project, resolution)?;
        report(stdout, json, &project::check(&application, args.rebuild)?)
    }
}

/// Execute `bimetal warmup` to pre-compile third-party dependencies.
fn execute_warmup(args: WarmupArgs, json: bool, stdout: &mut dyn Write) -> Result<()> {
    let resolution = resolution(&args.project);
    let options = WarmupOptions {
        packages: args.package,
        only: args
            .only
            .iter()
            .map(|target| target.compile_kind())
            .collect(),
        fast: args.fast,
    };
    let (mut session, configs) = if !options.packages.is_empty() {
        let cwd = env::current_dir().context("cannot determine current directory")?;
        let session = WorkspaceSession::open_in_directory(&cwd, resolution)?;
        (session, Vec::new())
    } else if args.project.workspace || !args.project.config.is_empty() {
        open_multi_session(&args.project, resolution)?
    } else {
        // Without `--package`, `--config`, or `--workspace`, warm directly from
        // `[workspace.metadata.bimetal]` when workspace features are enabled
        // (supporting Docker dependency layers with no `bimetal.toml` copied),
        // or else locate the nearest `bimetal.toml`.
        let cwd = env::current_dir().context("cannot determine current directory")?;
        let session = WorkspaceSession::open_in_directory(&cwd, resolution)?;
        let configs = if workspace_uses_unified_features(&cwd)? {
            Vec::new()
        } else {
            vec![Config::read(&Config::find(None)?)?]
        };
        (session, configs)
    };
    let warmed = project::warmup(&mut session, &configs, &options)?;
    report(stdout, json, &warmed)
}

/// Return whether the nearest workspace root `Cargo.toml` sets
/// `[workspace.metadata.bimetal]` `features = "workspace"`.
fn workspace_uses_unified_features(start: &Path) -> Result<bool> {
    let mut current = Some(start);
    let mut found = None;
    while let Some(dir) = current {
        let manifest = dir.join("Cargo.toml");
        if manifest.is_file() {
            let source = fs::read_to_string(&manifest)
                .with_context(|| format!("failed to read {}", manifest.display()))?;
            let table: toml::Table = toml::from_str(&source)
                .with_context(|| format!("failed to parse {}", manifest.display()))?;
            if table.contains_key("workspace") {
                found = Some((dir.to_path_buf(), table));
                break;
            }
        }
        current = dir.parent();
    }
    let Some((root, table)) = found else {
        return Ok(false);
    };
    let settings = WorkspaceSettings::from_manifest(&root, &table)?;
    Ok(settings.features == WorkspaceFeatures::Workspace)
}

/// Return whether `args` requests multi-application execution.
#[must_use]
fn is_multi_app(args: &ProjectArgs) -> bool {
    args.workspace || args.config.len() > 1
}

/// Open a shared [`WorkspaceSession`] and read all requested `Config` files.
fn open_multi_session(
    args: &ProjectArgs,
    resolution: Resolution,
) -> Result<(WorkspaceSession, Vec<Config>)> {
    if args.workspace {
        let cwd = env::current_dir().context("cannot determine current directory")?;
        let session = WorkspaceSession::open_in_directory(&cwd, resolution)?;
        let paths = session.discover_workspace_configs()?;
        let configs = read_configs(&paths)?;
        Ok((session, configs))
    } else {
        let paths: Vec<PathBuf> = args
            .config
            .iter()
            .map(|path| Config::find(Some(path)))
            .collect::<Result<_>>()?;
        let configs = read_configs(&paths)?;
        let first = configs
            .first()
            .context("expected at least one --config path")?;
        let session = WorkspaceSession::open_for_config(first, resolution)?;
        Ok((session, configs))
    }
}

/// Parse every `bimetal.toml` at `paths`.
fn read_configs(paths: &[PathBuf]) -> Result<Vec<Config>> {
    paths.iter().map(|path| Config::read(path)).collect()
}

/// The result of a command that failed.
#[derive(Debug, Serialize)]
struct ErrorReport<'error> {
    status: &'static str,
    /// The error and its causes, as the process prints them on stderr.
    error: String,
    /// The generated files that a failed check found out of sync.
    #[serde(flatten)]
    out_of_sync: Option<&'error OutOfSync>,
}

impl<'error> ErrorReport<'error> {
    #[must_use]
    fn new(error: &'error Error) -> Self {
        Self {
            status: "error",
            error: format!("{error:#}"),
            out_of_sync: error.downcast_ref(),
        }
    }
}

/// Multi-application build report.
#[derive(Debug, Serialize)]
struct MultiBuildReport {
    status: BuildStatus,
    applications: Vec<BuildReport>,
}

impl MultiBuildReport {
    #[must_use]
    fn new(applications: Vec<BuildReport>) -> Self {
        let status = if applications
            .iter()
            .all(|report| report.status == BuildStatus::Unchanged)
        {
            BuildStatus::Unchanged
        } else {
            BuildStatus::Ok
        };
        Self {
            status,
            applications,
        }
    }
}

/// Multi-application check report, which says `"status": "ok"` in JSON.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename = "ok")]
struct MultiCheckReport {
    applications: Vec<CheckReport>,
}

impl fmt::Display for NewReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let directory = display_path(&self.directory);
        writeln!(formatter, "Created {} in {directory}:", self.application)?;
        for file in &self.files {
            writeln!(formatter, "  {}", file.display())?;
        }
        write!(
            formatter,
            "Next, run `bimetal build` in {directory} to generate the packages."
        )
    }
}

impl fmt::Display for BuildReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            BuildStatus::Unchanged => write!(
                formatter,
                "{} {} is up to date.",
                self.application, self.version
            ),
            BuildStatus::Ok => {
                if self.partial {
                    write!(
                        formatter,
                        "Built {} {} (partial; bimetal.toml not updated).",
                        self.application, self.version
                    )?;
                } else {
                    write!(formatter, "Built {} {}.", self.application, self.version)?;
                }
                write_hosts(formatter, &self.hosts)
            }
        }
    }
}

impl fmt::Display for MultiBuildReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, report) in self.applications.iter().enumerate() {
            if index > 0 {
                writeln!(formatter)?;
            }
            write!(formatter, "{report}")?;
        }
        Ok(())
    }
}

impl fmt::Display for CheckReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "The generated files of {} {} match the Rust sources.",
            self.application, self.version
        )?;
        write_hosts(formatter, &self.hosts)
    }
}

impl fmt::Display for MultiCheckReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, report) in self.applications.iter().enumerate() {
            if index > 0 {
                writeln!(formatter)?;
            }
            write!(formatter, "{report}")?;
        }
        Ok(())
    }
}

impl fmt::Display for WarmupReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Warmed {} third-party crates for {}.",
            self.packages,
            self.targets.join(", ")
        )
    }
}

/// Write one line for each host's package.
fn write_hosts(formatter: &mut fmt::Formatter<'_>, hosts: &[HostReport]) -> fmt::Result {
    for host in hosts {
        let kind = match host.host {
            Host::Python => "Python package",
            Host::TypeScript => "npm package",
        };
        write!(
            formatter,
            "\n  {kind} {} in {}",
            host.package,
            display_path(&host.directory)
        )?;
    }
    Ok(())
}

/// Resolve a single project from a command's configuration path.
fn read_single_project(args: &ProjectArgs, resolution: Resolution) -> Result<Project> {
    let config = args.config.first().map(PathBuf::as_path);
    Project::read(&Config::find(config)?, resolution)
}

/// Return how Cargo may resolve the application's dependencies, from the
/// command's `--locked`, `--offline`, and `--frozen` flags.
#[must_use]
fn resolution(args: &ProjectArgs) -> Resolution {
    Resolution {
        locked: args.locked || args.frozen,
        offline: args.offline || args.frozen,
    }
}

/// Print one result as text, or as pretty JSON with `--json`.
fn report(
    output: &mut dyn Write,
    json: bool,
    value: &(impl Serialize + fmt::Display),
) -> Result<()> {
    if json {
        return write_json(output, value);
    }
    writeln!(output, "{value}")?;
    Ok(())
}

/// Print one result as pretty JSON.
fn write_json(output: &mut dyn Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer_pretty(&mut *output, value)?;
    writeln!(output)?;
    Ok(())
}

/// Show a path relative to the current directory when it is inside it.
#[must_use]
fn display_path(path: &Path) -> String {
    let relative = env::current_dir()
        .ok()
        .and_then(|current| path.strip_prefix(current).ok().map(Path::to_path_buf));
    match relative {
        Some(relative) if relative.as_os_str().is_empty() => ".".to_owned(),
        Some(relative) => relative.display().to_string(),
        None => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    fn run_with(args: &[&str]) -> (Result<()>, String) {
        let cli = Cli::try_parse_from(args).expect("parse arguments");
        let mut stdout = Vec::new();
        let result = run(cli, &mut stdout);
        (result, String::from_utf8(stdout).expect("UTF-8 output"))
    }

    #[test]
    fn json_failures_print_an_error_object() {
        let missing = tempfile::tempdir().expect("temporary directory");
        let config = missing.path().join("absent").join("bimetal.toml");
        let config = config.to_str().expect("UTF-8 path");

        let (result, stdout) = run_with(&["bimetal", "--json", "check", "--config", config]);

        let error = result.expect_err("a missing configuration fails");
        let report: serde_json::Value = serde_json::from_str(&stdout).expect("JSON on stdout");
        assert_eq!(report["status"], "error");
        assert_eq!(report["error"], format!("{error:#}"));
        assert!(
            report["error"]
                .as_str()
                .is_some_and(|message| message.contains("cannot find Bimetal configuration")),
            "{stdout}"
        );
        assert!(report.get("missing").is_none(), "{stdout}");
    }

    #[test]
    fn json_check_failures_list_the_files() {
        let error = Error::new(OutOfSync {
            missing: vec!["python/app/api.py".to_owned()],
            changed: Vec::new(),
            stale: vec!["typescript/app/old.js".to_owned()],
        })
        .context("the check failed");

        let report = serde_json::to_value(ErrorReport::new(&error)).expect("JSON report");

        assert_eq!(report["missing"], serde_json::json!(["python/app/api.py"]));
        assert_eq!(report["changed"], serde_json::json!([]));
        assert_eq!(
            report["stale"],
            serde_json::json!(["typescript/app/old.js"])
        );
        assert!(
            report["error"]
                .as_str()
                .is_some_and(|message| message.contains("\n  stale: typescript/app/old.js")),
            "{report}"
        );
    }

    #[test]
    fn reports_list_every_enabled_host() {
        let hosts = || {
            vec![
                HostReport {
                    host: Host::TypeScript,
                    package: "@acme/app".to_owned(),
                    directory: PathBuf::from("/work/web"),
                    files: vec!["@acme/app/index.js".to_owned()],
                },
                HostReport {
                    host: Host::Python,
                    package: "app".to_owned(),
                    directory: PathBuf::from("/work/app/python"),
                    files: vec!["app/api.py".to_owned(), "app/_native.abi3.so".to_owned()],
                },
            ]
        };
        let build = BuildReport {
            status: BuildStatus::Ok,
            application: "app".to_owned(),
            version: "1.0.0".to_owned(),
            partial: false,
            hosts: hosts(),
        };
        let check = CheckReport {
            application: "app".to_owned(),
            version: "1.0.0".to_owned(),
            hosts: hosts(),
        };
        let expected_hosts = serde_json::json!([
            {"host": "typescript", "package": "@acme/app", "directory": "/work/web", "files": ["@acme/app/index.js"]},
            {"host": "python", "package": "app", "directory": "/work/app/python", "files": ["app/api.py", "app/_native.abi3.so"]},
        ]);

        assert_eq!(
            serde_json::to_value(&build).unwrap(),
            serde_json::json!({"status": "ok", "application": "app", "version": "1.0.0", "hosts": expected_hosts})
        );
        assert_eq!(
            serde_json::to_value(&check).unwrap(),
            serde_json::json!({"status": "ok", "application": "app", "version": "1.0.0", "hosts": expected_hosts})
        );
        let lines =
            "\n  npm package @acme/app in /work/web\n  Python package app in /work/app/python";
        assert_eq!(build.to_string(), format!("Built app 1.0.0.{lines}"));
        assert_eq!(
            check.to_string(),
            format!("The generated files of app 1.0.0 match the Rust sources.{lines}")
        );
    }

    #[test]
    fn text_failures_leave_stdout_empty() {
        let missing = tempfile::tempdir().expect("temporary directory");
        let config = missing.path().join("bimetal.toml");
        let config = config.to_str().expect("UTF-8 path");

        let (result, stdout) = run_with(&["bimetal", "build", "--config", config]);

        assert!(result.is_err());
        assert_eq!(stdout, "");
    }
}
