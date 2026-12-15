//! The files of the generated npm package: the private runtime, each
//! namespace's modules, and for the Wasm backend wasm-bindgen's loader and
//! module. The runtime starts with the loader of its backend: Wasm's, whose
//! wasm-bindgen output calls into the module through the runtime's guard, or
//! the Node.js addon's, which `bimetal build` installs beside it.

use std::cell::RefCell;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use bimetal_ir::Namespace;
use wasm_bindgen_cli_support::Bindgen;

use crate::contract::{Contract, SchemaTable};
use crate::literal;
use crate::output::StagedHost;

use super::api;
use super::context::TypeScriptContext;
use super::models;
use super::module::{self, Module};
use super::render;

/// The stems of the modules that the package root holds besides `index`:
/// the private runtime, and the Arrow adapters of a package that passes
/// Arrow values.
pub(crate) const RUNTIME_MODULE: &str = "runtime";
pub(super) const ARROW_MODULE: &str = "arrow";
pub(super) const WIRE_MODULE: &str = "wire";

/// The stems of the modules that each namespace's directory holds besides
/// `index`.
pub(super) const API_MODULE: &str = "api";
pub(super) const MODELS_MODULE: &str = "models";

/// The private runtime, which [`typescript_runtime`] starts with a loader and
/// completes with the contract's schemas.
const RUNTIME_SOURCE: &str = include_str!("runtime.js");

/// The loaders of the Wasm module and of the Node.js addon, the declarations
/// of what the runtime exports with each, and what each says of a resource's
/// `close()`.
const WASM_LOADER: &str = include_str!("loader-wasm.js");
const WASM_DECLARATIONS: &str = include_str!("loader-wasm.d.ts");
const WASM_CLOSE: &str = "Releases the Rust value. Later calls throw. Once a trap aborts the WebAssembly module, this does nothing.";
const NODE_LOADER: &str = include_str!("loader-node.js");
const NODE_DECLARATIONS: &str = include_str!("loader-node.d.ts");
const NODE_CLOSE: &str = "Releases the Rust value. Later calls throw.";

/// The directory beside the runtime that holds the native code, and the
/// files there that have no banner: the Wasm module and the Node.js addon.
pub(crate) const NATIVE_DIRECTORY: &str = "native";
pub(crate) const WASM_MODULE: &str = "native_bg.wasm";
pub(crate) const NODE_ADDON: &str = "native.node";

/// The Arrow adapters, which only the generated JavaScript imports.
const ARROW_SOURCE: &str = include_str!("arrow.js");

/// Wasm glue appended after [`bimetal_ir::JS_WIRE_CODEC`] in `wire.js`.
const WASM_WIRE_BINDINGS: &str = "
let wasmMemory = null;
let reserveFn = null;
let codec = null;

export function bindWire(memory, reserve) {
  wasmMemory = memory;
  reserveFn = reserve;
  codec = createWireCodec(
    () => wasmMemory.buffer,
    (len) => reserveFn(len) >>> 0,
  );
}

export function decodeWire(ptr, len) {
  return codec.decode(ptr >>> 0, len >>> 0);
}

export function encodeWire(value) {
  return codec.encode(value);
}

export function finishThrownWire(rethrowId) {
  return codec.finishThrown(rethrowId);
}
";

const TYPESCRIPT_INDEX: &str = "export * from \"./models.js\";\nexport * from \"./api.js\";\n";

/// The promise that resolves once the Rust code is ready, which the package
/// root exports.
pub(crate) const NATIVE_READY: &str = "nativeReady";

/// The backend whose TypeScript loader and declarations [`emit_modules`] emits.
#[derive(Clone, Copy)]
pub(crate) enum Native<'build> {
    /// The WebAssembly backend; [`emit_wasm`] emits wasm-bindgen's files once
    /// the Wasm module finishes compiling.
    Wasm,
    /// The Node.js addon, which `bimetal build` installs as
    /// `native/native.node` for each platform, built from the contract with
    /// this hash.
    Node {
        /// The hash that the addon reports as `__bimetal_contract__`.
        contract_hash: &'build str,
    },
}

/// Emit JavaScript and declarations under `directory`, staged in memory as
/// they go in the npm project. For the Wasm backend, call [`emit_wasm`] once
/// the Wasm module finishes compiling.
pub(crate) fn emit_modules(
    directory: &str,
    contract: &Contract<'_>,
    native: Native<'_>,
) -> Result<StagedHost> {
    let mut staged = StagedHost::default();
    let package = PathBuf::from(directory);
    let (loader, declarations, close) = match native {
        Native::Wasm => {
            staged.write(
                package.join(format!("{WIRE_MODULE}.js")),
                module::generated_typescript(&format!(
                    "{}{WASM_WIRE_BINDINGS}",
                    bimetal_ir::JS_WIRE_CODEC
                )),
            )?;
            (WASM_LOADER.to_owned(), WASM_DECLARATIONS, WASM_CLOSE)
        }
        // The loader checks the addon's contract, as the Python package
        // checks its extension's.
        Native::Node { contract_hash } => (
            format!(
                "{NODE_LOADER}requireContract({});\n",
                literal::quoted(contract_hash)
            ),
            NODE_DECLARATIONS,
            NODE_CLOSE,
        ),
    };
    if contract.uses_arrow() {
        staged.write(
            package.join(format!("{ARROW_MODULE}.js")),
            module::generated_typescript(ARROW_SOURCE),
        )?;
    }
    let schemas = RefCell::new(SchemaTable::default());
    for (namespace, items) in contract.namespaces() {
        let namespace_package = namespace
            .typescript_segments()
            .iter()
            .fold(package.clone(), |path, segment| path.join(segment));
        // Each module imports what its own code uses.
        let models_context = TypeScriptContext::new(contract, namespace, &schemas);
        let api_context = TypeScriptContext::new(contract, namespace, &schemas);
        models::typescript_models(items, &models_context)?.stage(
            &namespace_package,
            MODELS_MODULE,
            &mut staged,
        )?;
        api::typescript_api(items, close, &api_context)?.stage(
            &namespace_package,
            API_MODULE,
            &mut staged,
        )?;
        let mut index = TYPESCRIPT_INDEX.to_owned();
        // The runtime is private, so the root re-exports its one public value.
        if *namespace == Namespace::root() {
            let _ = writeln!(
                index,
                "export {{ {NATIVE_READY} }} from \"./{RUNTIME_MODULE}.js\";"
            );
        }
        Module {
            javascript: index.clone(),
            declarations: index,
        }
        .stage(&namespace_package, "index", &mut staged)?;
    }
    Module {
        javascript: typescript_runtime(&loader, &schemas.borrow()),
        declarations: declarations.to_owned(),
    }
    .stage(&package, RUNTIME_MODULE, &mut staged)?;
    Ok(staged)
}

/// Emit wasm-bindgen's loader, its declarations, and the module itself,
/// built from `wasm`, into `staged` under `<directory>/native`.
pub(crate) fn emit_wasm(directory: &str, wasm: &Path, staged: &mut StagedHost) -> Result<()> {
    let bindgen_output = tempfile::tempdir()?;
    let mut bindgen = Bindgen::new();
    bindgen
        .input_path(wasm)
        .web(true)?
        .typescript(true)
        .omit_default_module_path(false)
        // Debug names and toolchain metadata only enlarge the shipped module.
        .remove_name_section(true)
        .remove_producers_section(true)
        .out_name("native")
        .generate(bindgen_output.path())
        .context("failed to generate TypeScript WebAssembly bindings")?;
    let native = PathBuf::from(directory).join(NATIVE_DIRECTORY);
    let bindings = fs::read_to_string(bindgen_output.path().join("native.js"))?;
    staged.write(
        native.join("native.js"),
        module::generated_typescript(&guard_native_exports(&bindings)?),
    )?;
    let declarations = fs::read_to_string(bindgen_output.path().join("native.d.ts"))?;
    staged.write(
        native.join("native.d.ts"),
        module::generated_typescript(&declarations),
    )?;
    let wasm_bytes = fs::read(bindgen_output.path().join(WASM_MODULE))?;
    staged.write_bytes(native.join(WASM_MODULE), wasm_bytes)?;
    Ok(())
}

/// Render the private runtime: `loader`, [`RUNTIME_SOURCE`], then the
/// compact indexed schemas that the generated API modules reference.
#[must_use]
fn typescript_runtime(loader: &str, schemas: &SchemaTable) -> String {
    let mut source = format!("{loader}\n{RUNTIME_SOURCE}const nativeSchemas = [");
    if !schemas.entries().is_empty() {
        source.push('\n');
        for schema in schemas.entries() {
            source.push_str("  ");
            render::push_spec_literal(&mut source, schema);
            source.push_str(",\n");
        }
    }
    source.push_str("];\n");
    source
}

/// The statement of wasm-bindgen's loader that keeps the module's exports,
/// through which its bindings make every call into the module.
const NATIVE_EXPORTS: &str = "    wasm = instance.exports;\n";

/// What replaces [`NATIVE_EXPORTS`]: the exports through the guard that the
/// runtime installs, which aborts the module at its first trap.
const GUARDED_NATIVE_EXPORTS: &str = "    wasm = __bimetal_guard(instance.exports);\n";

/// The hook, appended to the bindings, with which the runtime installs its
/// guard before it instantiates the module.
const NATIVE_GUARD_HOOK: &str = "
// Bimetal: the runtime routes every call into the module through its guard.
let __bimetal_guard = (exports) => exports;
export function __bimetal_guard_exports(guard) {
    __bimetal_guard = guard;
}
";

/// Route every call that wasm-bindgen's bindings make into the module through
/// the guard of the generated runtime: the wrappers' calls, and the host's
/// calls of the module's closures and finalizers.
fn guard_native_exports(bindings: &str) -> Result<String> {
    anyhow::ensure!(
        bindings.matches(NATIVE_EXPORTS).count() == 1,
        "wasm-bindgen's native.js does not assign the module's exports where Bimetal expects; Bimetal cannot guard the calls into the module"
    );
    Ok(format!(
        "{}{NATIVE_GUARD_HOOK}",
        bindings.replacen(NATIVE_EXPORTS, GUARDED_NATIVE_EXPORTS, 1)
    ))
}

#[cfg(test)]
mod tests {
    use bimetal_ir::discovery;
    use bimetal_ir::typescript_names;
    use bimetal_ir::{BufferElement, TypeRef};

    use crate::fixtures;

    use super::*;

    #[test]
    fn the_loader_checks_the_node_api_that_the_addon_uses() {
        let workspace =
            fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml"))
                .expect("read the workspace manifest");
        let (_, version) = NODE_LOADER
            .split_once("napiVersion >= ")
            .expect("the loader checks the Node-API version");
        let version: String = version.chars().take_while(char::is_ascii_digit).collect();
        assert!(
            workspace.contains(&format!("features = [\"napi{version}\"]")),
            "napi-sys must build the addon for Node-API {version}, which the loader requires"
        );
    }

    #[test]
    fn the_runtime_and_the_loaders_spell_what_rust_and_the_cli_do() {
        let (_, table) = RUNTIME_SOURCE
            .split_once("const bufferConstructors = {")
            .expect("runtime.js defines `bufferConstructors`");
        let (table, _) = table.split_once("};").expect("the table ends");
        let entries: Vec<&str> = table
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .collect();
        let expected: Vec<String> = BufferElement::ALL
            .iter()
            .map(|element| format!("{}: {}", element.numpy_name(), element.typed_array()))
            .collect();
        assert_eq!(entries, expected);
        // The Node.js addon's own argument errors name a typed array alike.
        assert!(RUNTIME_SOURCE.contains("BufferType.name.startsWith(\"I\") ? \"an\" : \"a\""));
        assert!(
            RUNTIME_SOURCE.contains(&format!("error?.{}", typescript_names::ERROR_CODE_PROPERTY))
        );
        assert!(WASM_LOADER.contains(&format!("`{}${{detail}}`", typescript_names::PANIC_PREFIX)));
        assert!(WASM_LOADER.contains(&format!("\"./{NATIVE_DIRECTORY}/native.js\"")));
        assert!(WASM_LOADER.contains(&format!("\"./{NATIVE_DIRECTORY}/{WASM_MODULE}\"")));
        assert!(NODE_LOADER.contains(&format!("\"./{NATIVE_DIRECTORY}/{NODE_ADDON}\"")));
        assert!(NODE_LOADER.contains(&format!(
            "native.{} !== contract",
            discovery::CONTRACT_HASH_ATTRIBUTE
        )));
    }

    #[test]
    fn every_call_into_the_module_goes_through_the_runtime_guard() {
        let bindings = "let wasm;\nfunction __wbg_finalize_init(instance, module) {\n    wasm = instance.exports;\n    wasm.__wbindgen_start();\n}\n";

        let guarded = guard_native_exports(bindings).expect("guard the bindings");

        assert!(guarded.contains(
            "    wasm = __bimetal_guard(instance.exports);\n    wasm.__wbindgen_start();"
        ));
        assert!(guarded.ends_with(NATIVE_GUARD_HOOK));
        let error = guard_native_exports("let wasm;\n")
            .expect_err("bindings without the anchor cannot be guarded")
            .to_string();
        assert!(error.contains("cannot guard the calls"), "{error}");
    }

    #[test]
    fn wasm_guard_rejects_direct_exports_after_abort_and_silences_host_callbacks() {
        assert!(
            WASM_LOADER.contains("if (isHostCallback) return 0;\n    throw nativeUnusable();")
                && WASM_LOADER.contains("if (nativeAborted !== undefined) return rejectAborted();"),
            "guardExport must return 0 only for host callbacks after an abort"
        );
    }

    #[test]
    fn typescript_runtime_emits_only_recorded_schemas() {
        let mut manifest = fixtures::manifest();
        let unused = fixtures::model(
            "Unused",
            vec![fixtures::typed_field("hidden", TypeRef::DateTime)],
        );
        let event = fixtures::model(
            "Event",
            vec![
                fixtures::typed_field("label", TypeRef::String),
                fixtures::typed_field("at", TypeRef::DateTime),
            ],
        );
        let event_id = event.identity();
        manifest.types = vec![unused, event];
        let contract = fixtures::contract(&manifest);
        let empty = SchemaTable::default();
        let runtime_empty = typescript_runtime("", &empty);
        assert!(
            runtime_empty.ends_with("const nativeSchemas = [];\n"),
            "{runtime_empty}"
        );

        let mut recorded = SchemaTable::default();
        let spec = recorded.spec(&TypeRef::Named { identity: event_id }, &contract);
        assert_eq!(spec, serde_json::json!(["named", 0]));
        let runtime_with_event = typescript_runtime("", &recorded);
        let (_, schemas_block) = runtime_with_event
            .split_once("const nativeSchemas = ")
            .expect("runtime declares nativeSchemas");
        assert_eq!(
            schemas_block,
            "[\n  [\"struct\", {__proto__: null, at: [\"date\"]}],\n];\n"
        );
        assert!(!schemas_block.contains("hidden"));
        assert!(!schemas_block.contains("label"));
    }
}
