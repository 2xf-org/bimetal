//! Reading the contract from a native build of the link crate.
//!
//! Contract discovery runs against `CompileKind::Discovery`, the Node.js addon
//! (`CompileKind::Native`), or the Python extension (`CompileKind::Python`).
//! Discovery libraries and Node.js addons carry no unresolved host symbols and
//! load directly through `libloading`; a Python extension carries `Py*`
//! symbols, so Bimetal invokes the host Python interpreter with `ctypes` to
//! read the same C ABI symbols from it.

use std::env;
use std::ffi::{CStr, OsString, c_char};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use bimetal_ir::Manifest;
use bimetal_ir::discovery::{self, DiscoveryResult};
use libloading::{Library, Symbol};

use super::compile::CompileKind;

/// Python helper that loads a compiled Python extension inside CPython (where
/// `libpython` is already present), invokes the discovery C ABI, and writes
/// the little-endian `u32` status followed by the UTF-8 payload to stdout.
const PYTHON_DISCOVERY_SCRIPT: &str = "\
import ctypes, sys
class DiscoveryResult(ctypes.Structure):
    _fields_ = [('status', ctypes.c_uint32), ('payload', ctypes.c_void_p)]
lib = ctypes.CDLL(sys.argv[1])
contract = getattr(lib, sys.argv[2])
contract.restype = DiscoveryResult
free = getattr(lib, sys.argv[3])
free.argtypes = [ctypes.c_void_p]
result = contract()
if not result.payload:
    sys.exit(2)
try:
    payload = ctypes.string_at(result.payload)
finally:
    free(result.payload)
sys.stdout.buffer.write(result.status.to_bytes(4, 'little') + payload)
";

/// A contract that discovery returned.
pub(super) struct DiscoveredContract {
    pub(super) manifest: Manifest,
    /// The hash of the contract JSON, which the Python extension computes
    /// too; see [`discovery::contract_hash`].
    pub(super) hash: String,
}

/// Return a working Python interpreter that supports `ctypes`, cached once per
/// CLI process. Checks `PYO3_PYTHON` first so discovery uses the interpreter
/// PyO3 compiled against, then `python3` and `python`.
#[must_use]
pub(super) fn python_interpreter() -> Option<&'static Path> {
    static INTERPRETER: OnceLock<Option<PathBuf>> = OnceLock::new();
    INTERPRETER
        .get_or_init(detect_python_interpreter)
        .as_deref()
}

/// Probe candidate Python interpreters for `ctypes` availability.
#[must_use]
fn detect_python_interpreter() -> Option<PathBuf> {
    let mut candidates: Vec<OsString> = Vec::new();
    if let Some(pyo3_python) = env::var_os("PYO3_PYTHON")
        && !pyo3_python.is_empty()
    {
        candidates.push(pyo3_python);
    }
    candidates.push(OsString::from("python3"));
    candidates.push(OsString::from("python"));
    for candidate in candidates {
        let ok = Command::new(&candidate)
            .args(["-c", "import ctypes"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if ok {
            return Some(PathBuf::from(candidate));
        }
    }
    None
}

/// Read the contract of `package_name` from a compiled artifact of `kind`.
pub(super) fn read_contract_for_kind(
    kind: CompileKind,
    library_path: &Path,
    package_name: &str,
) -> Result<DiscoveredContract> {
    match kind {
        CompileKind::Discovery | CompileKind::Native => read_contract(library_path, package_name),
        CompileKind::Python => read_contract_via_python(library_path, package_name),
        CompileKind::Wasm => {
            bail!("internal error: WebAssembly artifacts do not carry contract discovery")
        }
    }
}

/// Load a native library without unresolved host symbols (`bimetal-discovery`
/// or the Node.js addon) and deserialize the contract of `package_name`.
pub(super) fn read_contract(library_path: &Path, package_name: &str) -> Result<DiscoveredContract> {
    type ContractFn = unsafe extern "C" fn() -> DiscoveryResult;
    type FreeFn = unsafe extern "C" fn(*mut c_char);

    // SAFETY: the library remains live while both symbols and the returned payload are used.
    let library = unsafe { Library::new(library_path) }
        .with_context(|| format!("failed to load {}", library_path.display()))?;
    let contract_name = format!("{}{package_name}\0", discovery::CONTRACT_SYMBOL_PREFIX);
    let free_name = format!("{}{package_name}\0", discovery::FREE_SYMBOL_PREFIX);
    // SAFETY: the application macro emits these exact ABI signatures.
    let contract: Symbol<'_, ContractFn> = unsafe { library.get(contract_name.as_bytes()) }
        .with_context(|| {
            format!(
                "generated Bimetal link crate is missing `{}`",
                contract_name.trim_end_matches('\0')
            )
        })?;
    // SAFETY: the application macro emits these exact ABI signatures.
    let free: Symbol<'_, FreeFn> = unsafe { library.get(free_name.as_bytes()) }
        .with_context(|| format!("missing `{}`", free_name.trim_end_matches('\0')))?;
    // SAFETY: the loaded function follows the discovery ABI.
    let result = unsafe { contract() };
    if result.payload.is_null() {
        bail!("the generated Bimetal link crate panicked during contract discovery");
    }
    struct PayloadGuard<'lib> {
        payload: *mut c_char,
        free: Symbol<'lib, FreeFn>,
    }
    impl Drop for PayloadGuard<'_> {
        fn drop(&mut self) {
            // SAFETY: the payload came from this library and is freed once.
            unsafe { (self.free)(self.payload) };
        }
    }
    let guard = PayloadGuard {
        payload: result.payload,
        free,
    };
    // SAFETY: the discovery ABI returns a live NUL-terminated string valid
    // until `guard` drops.
    let payload = unsafe { CStr::from_ptr(guard.payload) }.to_bytes();
    decode_result(result.status, payload)
}

/// Read the contract of `package_name` from a compiled Python extension by
/// loading it inside the host Python interpreter.
fn read_contract_via_python(library_path: &Path, package_name: &str) -> Result<DiscoveredContract> {
    let python = python_interpreter().context(
        "cannot read contract from the Python extension because no Python interpreter was found",
    )?;
    let contract_name = format!("{}{package_name}", discovery::CONTRACT_SYMBOL_PREFIX);
    let free_name = format!("{}{package_name}", discovery::FREE_SYMBOL_PREFIX);
    let output = Command::new(python)
        .arg("-c")
        .arg(PYTHON_DISCOVERY_SCRIPT)
        .arg(library_path)
        .arg(&contract_name)
        .arg(&free_name)
        .stdin(Stdio::null())
        .output()
        .with_context(|| {
            format!(
                "failed to run {} for contract discovery on {}",
                python.display(),
                library_path.display()
            )
        })?;
    if output.status.code() == Some(2) {
        bail!("the generated Bimetal link crate panicked during contract discovery");
    }
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "failed to load {} through {}: {}",
            library_path.display(),
            python.display(),
            stderr.trim()
        );
    }
    if output.stdout.len() < 4 {
        bail!(
            "Python contract discovery returned a truncated payload for {}",
            library_path.display()
        );
    }
    let status = u32::from_le_bytes([
        output.stdout[0],
        output.stdout[1],
        output.stdout[2],
        output.stdout[3],
    ]);
    decode_result(status, &output.stdout[4..])
}

/// Decode one discovery status and UTF-8 payload into a [`DiscoveredContract`].
fn decode_result(status: u32, payload: &[u8]) -> Result<DiscoveredContract> {
    match status {
        discovery::SUCCESS => Ok(DiscoveredContract {
            manifest: serde_json::from_slice(payload)?,
            hash: discovery::contract_hash(payload),
        }),
        // The payload lists every problem in the user's words.
        discovery::ERROR => bail!("{}", String::from_utf8_lossy(payload)),
        discovery::PANIC => bail!(
            "the generated Bimetal link crate panicked during contract discovery: {}",
            String::from_utf8_lossy(payload)
        ),
        status => bail!("bimetal discovery returned unknown status {status}"),
    }
}
