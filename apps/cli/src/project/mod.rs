//! Cargo project resolution, link crate compilation, and package generation.
//!
//! A [`Project`] is an immutable snapshot of Cargo metadata and application
//! settings for one command invocation. Builds use synthetic `cdylib` link
//! crates outside the source tree to link selected packages, sharing one
//! synthetic Cargo workspace across applications when workspace feature
//! unification is enabled. Builds share one GNU Make jobserver and reuse
//! native host libraries for contract discovery whenever doing so preserves
//! reproducible inputs.
//!
//! - `snapshot` resolves [`Project`], [`WorkspaceSession`], hosts, and native
//!   artifacts;
//! - `packages` selects the Cargo packages and the `bimetal` source, and the
//!   folders that name the packages when `namespaces` asks for them;
//! - `checkout` computes the source fingerprint, and splits what the builds
//!   read into the checkout's files and this machine's;
//! - `link` writes standalone and shared link crates, and `compile` compiles
//!   their targets;
//! - `discovery` reads the contract from discovery, Node.js, or Python builds;
//! - `exports` checks that the Wasm module exports what the contract describes;
//! - `validation` checks names for every enabled host, and the hosts'
//!   manifests;
//! - `pipeline` runs the build and `check` steps, `warmup` pre-compiles
//!   third-party dependencies, and `reports` holds what they return.

mod checkout;
mod compile;
mod discovery;
mod exports;
mod external;
mod link;
mod packages;
mod pipeline;
mod reports;
mod snapshot;
mod unify;
mod validation;
mod warmup;

pub(crate) use compile::CompileKind;
pub(crate) use external::ExternalApplication;
#[cfg(test)]
pub(crate) use external::ExternalPython;
pub(crate) use packages::{BimetalDependency, GitReference, LockPackageKey, SourceRoot};
pub(crate) use pipeline::{BuildOptions, TargetFilterMode, build, build_many, check, check_many};
pub(crate) use reports::{BuildReport, BuildStatus, CheckReport, HostReport, WarmupReport};
pub(crate) use snapshot::{Project, WorkspaceSession};
pub(crate) use validation::{
    validate_application_name, validate_python_package, validate_typescript_package,
};
pub(crate) use warmup::{WarmupOptions, warmup};
