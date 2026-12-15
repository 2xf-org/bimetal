//! The names that the generated Python package's modules and classes define,
//! and the imports between its modules.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use bimetal_ir::python_names;
use bimetal_ir::{Namespace, TypeRef};

use crate::contract::{
    self, ARROW_ARRAY_PROTOCOL, ARROW_SCHEMA_PROTOCOL, ARROW_STREAM_PROTOCOL, Contract,
    NamespaceCallable, NamespaceItems,
};
use crate::namespaces::NamespaceRule;
use crate::python;

use super::contract::{Export, Packages, Source};
use super::names;

/// Report Cargo packages, folders, and Rust modules whose names cannot be
/// Python modules.
pub(super) fn validate_modules(
    contract: &Contract<'_>,
    packages: &Packages<'_>,
    problems: &mut Vec<String>,
) {
    let rule = contract.rule();
    for (owner, rust_module) in contract.origins() {
        let namespace = contract.namespace(owner, rust_module);
        if let NamespaceRule::Packages(_) = rule {
            for package in &namespace.package {
                let segment = package.replace('-', "_");
                if let Some(reason) = names::python_name_problem(&segment) {
                    problems.push(format!(
                        "Cargo package `{owner}` becomes the Python module `{}`, but `{segment}` is {reason}; rename the package",
                        packages.python_module(&namespace)
                    ));
                }
            }
        }
        // The first segment is the crate, which the package segment names.
        for segment in rust_module.split("::").skip(1) {
            if let Some(reason) = names::python_name_problem(segment) {
                problems.push(format!(
                    "Rust module `{rust_module}` becomes the Python module `{}`, but `{segment}` is {reason}; rename the module",
                    packages.python_module(&namespace)
                ));
            }
        }
    }
    if let NamespaceRule::Folders(folders) = rule {
        // Each namespace without modules is one folder's, named by its last
        // segment, so a folder that holds several packages is reported once.
        for namespace in contract.namespaces().keys() {
            let segments = namespace.python_segments();
            if let Some(segment) = segments.last()
                && namespace.modules.is_empty()
                && let Some(reason) = names::python_name_problem(segment)
            {
                problems.push(format!(
                    "the folder `{}` becomes the Python module `{}`, but `{segment}` is {reason}; rename the folder",
                    folders.folder(&namespace.package),
                    packages.python_module(namespace)
                ));
            }
        }
    }
}

/// Report exports that the generated module cannot define, and exports that
/// collide.
pub(super) fn validate_exports(
    namespace: &Namespace,
    exports: &[Export],
    contract: &Contract<'_>,
    packages: &Packages<'_>,
    problems: &mut Vec<String>,
) {
    let module = packages.python_module(namespace);
    let child_modules = contract.python_direct_children(namespace);
    let root = *namespace == Namespace::root();
    // The names that the package root defines itself, beside those that
    // every module does: the runtime and the extension, and what the root
    // exports from the runtime.
    let root_name = |name: &str| {
        root && [
            python_names::RUNTIME_MODULE,
            python_names::NATIVE_MODULE,
            python_names::PANIC_EXCEPTION,
            ARROW_ARRAY_PROTOCOL,
            ARROW_SCHEMA_PROTOCOL,
            ARROW_STREAM_PROTOCOL,
        ]
        .contains(&name)
    };
    let leaf = |name: &str| [python::API_MODULE, python::MODELS_MODULE].contains(&name);
    let generated = |name: &str| leaf(name) || root_name(name) || python_names::is_reserved(name);
    for (name, child) in child_modules {
        if leaf(name) || root_name(name) {
            let source = Source::of(contract, child);
            problems.push(format!(
                "{source} becomes the Python module `{module}.{name}`, which Bimetal generates itself; rename {}",
                source.renamed()
            ));
        }
    }
    let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
    for export in exports {
        let name = export.python.as_str();
        let item = &export.item;
        if let Some(reason) = names::python_name_problem(name) {
            problems.push(format!(
                "{item} cannot be exported to Python, because `{name}` is {reason}; rename it"
            ));
        } else if generated(name) {
            problems.push(format!(
                "{item} becomes `{module}.{name}`, which the generated module defines itself; rename it"
            ));
        } else if let Some(child) = child_modules.get(name) {
            let source = Source::of(contract, child);
            problems.push(format!(
                "{item} and {source} both become `{module}.{name}`; rename one"
            ));
        } else if let Some(other) = seen.insert(name, item) {
            problems.push(format!(
                "{other} and {item} both become `{module}.{name}`; rename one"
            ));
        }
    }
}

/// Report resource methods and factories whose names collide with the
/// members that the generated classes define, or that a class cannot have.
pub(super) fn validate_resource_members(items: &NamespaceItems<'_>, problems: &mut Vec<String>) {
    for resource in &items.resources {
        let class = &resource.name;
        // Python methods and factories keep their Rust names, in one class
        // namespace with the generated members.
        let python_members = resource
            .factories
            .iter()
            .map(|factory| factory.rust_name.as_str())
            .chain(
                resource
                    .methods
                    .iter()
                    .map(|method| method.callable.rust_name.as_str()),
            );
        let mut python = BTreeSet::new();
        for name in python_members {
            if !python.insert(name) {
                problems.push(format!(
                    "methods and constructors of resource `{class}` collide at the Python name `{name}`; rename one"
                ));
            } else if python::RESOURCE_MEMBERS.contains(&name) {
                problems.push(format!(
                    "Rust method `{name}` of resource `{class}` collides with the member `{name}` of the generated Python class; rename the method"
                ));
            } else if python_names::IMPORTED_MODULES.contains(&name) {
                problems.push(format!(
                    "Rust method `{name}` of resource `{class}` would hide the module `{name}`, which the generated Python class uses; rename the method"
                ));
            } else if name.starts_with("__") && name.ends_with("__") {
                problems.push(format!(
                    "Rust method `{name}` of resource `{class}` has a Python special method name, which the generated Python class reserves for its own protocols; rename the method"
                ));
            } else if name.starts_with("__") {
                // Python mangles `__name` inside a class body, also in the
                // wrapper's call to the extension.
                problems.push(format!(
                    "Rust method `{name}` of resource `{class}` starts with `__`, which Python mangles inside a class; rename the method"
                ));
            } else if python_names::is_keyword(name) {
                problems.push(format!(
                    "Rust method `{name}` of resource `{class}` is a Python keyword, so the generated Python class cannot define it; rename the method"
                ));
            }
        }
    }
}

/// Require the parameters of each callable to keep distinct names, after
/// Python renames the ones that it reserves, and to leave the module's models
/// and errors visible to the wrapper, which uses them.
pub(super) fn validate_parameters(
    items: &NamespaceItems<'_>,
    callables: &[NamespaceCallable<'_>],
    problems: &mut Vec<String>,
) {
    let wrapper_names: BTreeSet<String> = python::python_model_names(items)
        .into_iter()
        .chain(items.errors.iter().map(|error| error.name.clone()))
        .collect();
    for callable in callables {
        let params = &callable.callable.params;
        let mut names = BTreeSet::new();
        for (param, name) in params.iter().zip(python::python_param_names(params)) {
            if wrapper_names.contains(&name) {
                problems.push(format!(
                    "parameter `{}` of {} hides the Python model or error `{name}`, which the generated wrapper uses; rename the parameter",
                    param.rust_name, callable.item
                ));
            }
            if !names.insert(name.clone()) {
                problems.push(format!(
                    "parameters of {} collide at the Python name `{name}`; rename one",
                    callable.item
                ));
            }
        }
    }
}

/// Depth-first traversal state for cycle detection over namespace indices.
#[derive(Clone, Copy, PartialEq, Eq)]
enum VisitState {
    Unvisited,
    Active,
    Complete,
}

/// Report cross-namespace model cycles that Python cannot import eagerly.
pub(super) fn validate_model_namespace_cycles(
    contract: &Contract<'_>,
    packages: &Packages<'_>,
    problems: &mut Vec<String>,
) -> Result<()> {
    let namespaces: Vec<&Namespace> = contract.namespaces().keys().collect();
    let count = namespaces.len();
    let mut graph = vec![BTreeSet::new(); count];
    let mut has_models = vec![false; count];
    for definition in &contract.manifest.types {
        if contract.is_external(&definition.owner) {
            continue;
        }
        let source = contract
            .namespace_index(&contract.namespace(&definition.owner, &definition.rust_module));
        has_models[source] = true;
        for node in definition.type_refs().flat_map(contract::nodes) {
            if let TypeRef::Named { identity } = node {
                let target = contract.type_definition(identity)?;
                if let contract::TargetNamespace::Local(target) =
                    contract.target_namespace(&target.owner, &target.rust_module)
                {
                    let target_index = contract.namespace_index(&target);
                    if target_index != source {
                        graph[source].insert(target_index);
                    }
                }
            }
        }
    }
    let mut states = vec![VisitState::Unvisited; count];
    let mut stack = Vec::new();
    for (index, &has_model) in has_models.iter().enumerate() {
        if !has_model {
            continue;
        }
        if let Some(cycle) = namespace_cycle(index, &graph, &mut states, &mut stack) {
            let path: Vec<String> = cycle
                .iter()
                .map(|&namespace_index| packages.python_module(namespaces[namespace_index]))
                .collect();
            problems.push(format!(
                "the models of the Python modules {} import each other in a cycle; move the declarations into one Rust module or remove the cyclic type reference",
                path.join(" -> ")
            ));
            // One cycle explains the problem; the others usually share it.
            break;
        }
    }
    Ok(())
}

/// Find one cycle reachable from `namespace` using depth-first traversal.
fn namespace_cycle(
    namespace: usize,
    graph: &[BTreeSet<usize>],
    states: &mut [VisitState],
    stack: &mut Vec<usize>,
) -> Option<Vec<usize>> {
    match states[namespace] {
        VisitState::Complete => return None,
        VisitState::Active => {
            let start = stack
                .iter()
                .position(|&item| item == namespace)
                .unwrap_or(0);
            let mut cycle = stack[start..].to_vec();
            cycle.push(namespace);
            return Some(cycle);
        }
        VisitState::Unvisited => {}
    }
    states[namespace] = VisitState::Active;
    stack.push(namespace);
    for &target in &graph[namespace] {
        if let Some(cycle) = namespace_cycle(target, graph, states, stack) {
            return Some(cycle);
        }
    }
    stack.pop();
    states[namespace] = VisitState::Complete;
    None
}
