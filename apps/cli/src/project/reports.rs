//! The reports that the build, `check`, and `warmup` steps return.

use std::path::PathBuf;

use anyhow::Result;
use serde::Serialize;

use crate::config::{GeneratedState, Host};
use crate::paths;

use super::Project;

/// Whether a build compiled the application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum BuildStatus {
    /// Bimetal compiled the application and published the outputs.
    Ok,
    /// The recorded fingerprints matched, so Bimetal compiled nothing.
    Unchanged,
}

/// The result of `bimetal build` for one application.
#[derive(Debug, Serialize)]
pub(crate) struct BuildReport {
    pub(crate) status: BuildStatus,
    pub(crate) application: String,
    pub(crate) version: String,
    /// True when `--only` skipped an enabled host or `--fast` was used, so
    /// `[generated]` in `bimetal.toml` was not updated.
    #[serde(skip_serializing_if = "is_false")]
    pub(crate) partial: bool,
    pub(crate) hosts: Vec<HostReport>,
}

impl BuildReport {
    /// Report a build that left the packages that `generated` records.
    pub(super) fn new(
        project: &Project,
        status: BuildStatus,
        partial: bool,
        generated: &GeneratedState,
    ) -> Result<Self> {
        Ok(Self {
            status,
            application: project.package_name.clone(),
            version: project.package_version.clone(),
            partial,
            hosts: host_reports(project, generated)?,
        })
    }
}

/// The result of `bimetal check` for one application, which says
/// `"status": "ok"` in JSON.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename = "ok")]
pub(crate) struct CheckReport {
    pub(crate) application: String,
    pub(crate) version: String,
    pub(crate) hosts: Vec<HostReport>,
}

/// The result of `bimetal warmup`, which says `"status": "ok"` in JSON.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename = "ok")]
pub(crate) struct WarmupReport {
    /// Build targets warmed (e.g. `["python", "wasm"]`).
    pub(crate) targets: Vec<&'static str>,
    /// Number of distinct external Cargo crates included in the warmup.
    pub(crate) packages: usize,
}

/// One host's package in a report.
#[derive(Debug, Serialize)]
pub(crate) struct HostReport {
    pub(crate) host: Host,
    /// The Python import package, or the npm package name.
    pub(crate) package: String,
    /// The project that holds the package.
    pub(crate) directory: PathBuf,
    /// The package's files, relative to the project with `/` separators:
    /// the generated files, then this platform's native artifacts, which
    /// `bimetal build` installs.
    pub(crate) files: Vec<String>,
}

/// Return the report of every enabled host, whose generated files
/// `generated` records.
pub(super) fn host_reports(
    project: &Project,
    generated: &GeneratedState,
) -> Result<Vec<HostReport>> {
    let native = project.native_artifacts();
    let mut reports = Vec::new();
    for package in project.hosts() {
        let mut files = generated
            .record(package.host)
            .map(|record| record.files.clone())
            .unwrap_or_default();
        for artifact in &native {
            // No project holds another, so each artifact is in one.
            if let Ok(relative) = artifact.destination.strip_prefix(&package.project) {
                files.push(paths::portable(relative)?);
            }
        }
        reports.push(HostReport {
            host: package.host,
            package: package.package.clone(),
            directory: package.project.clone(),
            files,
        });
    }
    Ok(reports)
}

/// Serde skip predicate for optional boolean flags.
#[must_use]
const fn is_false(value: &bool) -> bool {
    !*value
}
