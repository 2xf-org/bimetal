//! The host packages that generated code imports, which the user's
//! manifests must declare and `bimetal.toml` records.

mod floor;

use std::borrow::Cow;
use std::collections::BTreeSet;

use anyhow::Result;
use floor::Floor;

use crate::config::Host;
use crate::contract::Contract;
use crate::project::ExternalApplication;

/// A host package that generated code imports, with the requirement that a
/// new project declares for it. The requirement's lowest version is the
/// oldest that the generated code works with. The package of another Bimetal
/// application has no requirement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostDependency {
    pub(crate) name: Cow<'static, str>,
    pub(crate) requirement: Option<&'static str>,
}

impl HostDependency {
    /// Return the dependency on `name`, which `requirement` constrains.
    const fn library(name: &'static str, requirement: &'static str) -> Self {
        Self {
            name: Cow::Borrowed(name),
            requirement: Some(requirement),
        }
    }

    /// Return the dependency on `name`, the package of another Bimetal
    /// application.
    #[must_use]
    pub(crate) fn application(name: String) -> Self {
        Self {
            name: Cow::Owned(name),
            requirement: None,
        }
    }

    /// Return the requirement, or the name of a package without one.
    #[must_use]
    pub(crate) fn display_requirement(&self) -> &str {
        self.requirement.unwrap_or(&self.name)
    }

    /// Return whether `declared`, the requirement for this package in the
    /// manifest of `host`'s package, allows a version older than the
    /// generated code needs.
    #[must_use]
    pub(crate) fn allows_older(&self, host: Host, declared: &str) -> bool {
        let Some(requirement) = self.requirement else {
            return false;
        };
        let floor = match host {
            Host::Python => Floor::python,
            Host::TypeScript => Floor::npm,
        };
        floor(declared).below(&floor(requirement))
    }
}

pub(crate) const PYDANTIC: HostDependency = HostDependency::library(
    "pydantic",
    // 2.7 added the context that a dump passes to its serializers, which
    // tells a JSON value that it crosses into Rust.
    "pydantic>=2.7,<3",
);
pub(crate) const NUMPY: HostDependency = HostDependency::library("numpy", "numpy>=2,<3");
/// pyarrow 14 reads and writes the Arrow PyCapsule interface, but pyarrow 16
/// is the first that allows NumPy 2, which buffers need.
pub(crate) const PYARROW: HostDependency = HostDependency::library("pyarrow", "pyarrow>=16");
pub(crate) const APACHE_ARROW: HostDependency = HostDependency::library("apache-arrow", "^21.2.0");

/// The packages that each host's generated code imports, which the user's
/// manifests must declare.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HostDependencies {
    /// The dependencies of the Python package.
    pub(crate) python: Vec<HostDependency>,
    /// The peer dependencies of the npm package.
    pub(crate) typescript: Vec<HostDependency>,
}

impl HostDependencies {
    /// Return the packages that the generated packages of `contract` import:
    /// Pydantic always, NumPy for buffers, an Arrow library for Arrow values,
    /// and the packages of the applications in `dependencies` whose
    /// declarations the contract uses. Python needs those of their
    /// dependencies too, as the extension makes their classes, while
    /// TypeScript needs only the packages that the generated code imports.
    pub(crate) fn new(contract: &Contract<'_>) -> Result<Self> {
        let arrow = contract.uses_arrow();
        let buffer = contract.uses_buffer()?;
        let referenced = contract.referenced_externals()?;
        let mut python_external = BTreeSet::new();
        for index in referenced.direct.iter().chain(&referenced.transitive) {
            if let Some(python) = &contract.external_app(*index).python {
                python_external.insert(python.distribution.clone());
            }
        }
        let mut typescript_external = BTreeSet::new();
        for index in &referenced.direct {
            if let Some(typescript) = &contract.external_app(*index).typescript {
                typescript_external.insert(typescript.clone());
            }
        }
        Ok(Self {
            python: [PYDANTIC]
                .into_iter()
                .chain(buffer.then_some(NUMPY))
                .chain(arrow.then_some(PYARROW))
                .chain(python_external.into_iter().map(HostDependency::application))
                .collect(),
            typescript: arrow
                .then_some(APACHE_ARROW)
                .into_iter()
                .chain(
                    typescript_external
                        .into_iter()
                        .map(HostDependency::application),
                )
                .collect(),
        })
    }

    /// Return the dependencies with the names that `bimetal.toml` records, or
    /// `None` if one is not a package that generated code imports.
    #[must_use]
    pub(crate) fn named(
        python: &[String],
        typescript: &[String],
        external_apps: &[ExternalApplication],
    ) -> Option<Self> {
        let known_python: BTreeSet<&str> = external_apps
            .iter()
            .filter_map(|app| {
                app.python
                    .as_ref()
                    .map(|python| python.distribution.as_str())
            })
            .collect();
        let known_typescript: BTreeSet<&str> = external_apps
            .iter()
            .filter_map(|app| app.typescript.as_deref())
            .collect();
        let resolve = |names: &[String], known_external: &BTreeSet<&str>| {
            names
                .iter()
                .map(|name| {
                    [PYDANTIC, NUMPY, PYARROW, APACHE_ARROW]
                        .into_iter()
                        .find(|dependency| dependency.name == name.as_str())
                        .or_else(|| {
                            known_external
                                .contains(name.as_str())
                                .then(|| HostDependency::application(name.clone()))
                        })
                })
                .collect::<Option<Vec<_>>>()
        };
        Some(Self {
            python: resolve(python, &known_python)?,
            typescript: resolve(typescript, &known_typescript)?,
        })
    }

    /// Return the dependencies of `host`'s package.
    #[must_use]
    pub(crate) fn of(&self, host: Host) -> &[HostDependency] {
        match host {
            Host::Python => &self.python,
            Host::TypeScript => &self.typescript,
        }
    }

    /// Return the names of dependencies, as `bimetal.toml` records them.
    #[must_use]
    pub(crate) fn names(dependencies: &[HostDependency]) -> Vec<String> {
        dependencies
            .iter()
            .map(|dependency| dependency.name.to_string())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_dependency_names_round_trip() {
        let dependencies = HostDependencies {
            python: vec![PYDANTIC, NUMPY, PYARROW],
            typescript: vec![APACHE_ARROW],
        };
        let python = HostDependencies::names(&dependencies.python);
        let typescript = HostDependencies::names(&dependencies.typescript);

        assert_eq!(python, ["pydantic", "numpy", "pyarrow"]);
        assert_eq!(
            HostDependencies::named(&python, &typescript, &[]),
            Some(dependencies)
        );
        assert_eq!(
            HostDependencies::named(&["leftpad".to_owned()], &[], &[]),
            None
        );
    }
}
