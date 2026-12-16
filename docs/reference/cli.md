# Commands

| Command | Use |
| --- | --- |
| `bimetal new <directory>` | Create an application |
| `bimetal build` | Compile one or more applications and write the package of each enabled host |
| `bimetal check` | Make sure the committed generated files match the Rust sources |
| `bimetal warmup` | Pre-compile third-party crates for Bimetal's link crates without building workspace packages |

## What every command does

`build` and `check` read the `bimetal.toml` of the current directory, or of the nearest parent directory that has one, the way Cargo finds `Cargo.toml`. Pass `--config <path>` (repeatable) to select one or more applications by their `bimetal.toml` file or directory, or pass `--workspace` to operate on every Bimetal application in the current Cargo workspace. Multi-application commands resolve workspace Cargo metadata once, order builds by `[application] dependencies`, and share one GNU Make jobserver across concurrent Cargo subprocesses.

Each command prints its result as text. Add `--json` to print it as one JSON object for scripts. While it compiles, a command prints progress to stderr, and says when it waits for another `bimetal` command building the same application, or for another Cargo command, such as rust-analyzer or `cargo test`, that holds the lock of a build directory.

On failure, a command prints `error: ...` to stderr and exits with status 1. With `--json`, it also prints `{"status": "error", "error": "..."}` to stdout. Invalid arguments exit with status 2 and print usage.

## How it runs Cargo

Cargo runs in the directory of `bimetal.toml`, so the `.cargo/config.toml` files there and in its parents apply wherever you start `bimetal`. Your `rustflags`, `RUSTFLAGS` and `RUSTC_WRAPPER`, such as sccache, apply as they do for `cargo build`. `--locked`, `--offline` and `--frozen` pass on to Cargo as they are, and `CARGO_NET_OFFLINE` works as it does for Cargo. Concurrent Cargo builds share one GNU Make jobserver (`CARGO_MAKEFLAGS`) bounded by `CARGO_BUILD_JOBS`, `build.jobs`, or the machine's CPU count, and inherit an outer jobserver when one is already set.

A configured `build.target` or `CARGO_BUILD_TARGET` changes none of the builds, which name their targets. `build` and `warmup` may update `Cargo.lock`, as `cargo build` does, unless `--locked` or `--frozen` is passed. `check` never updates `Cargo.lock`, as if you passed `--locked`, and says so when `Cargo.lock` is missing or out of date.

A command shows the compiler's warnings about your code once each, though each build compiles it, in colour when stderr is a terminal. Warnings and errors show your files' real paths.

## `bimetal new`

```text
bimetal new <directory> [--bimetal-path <checkout> | --bimetal-git <url> [--tag <tag> | --branch <branch> | --rev <commit>]]
```

Creates the directory with the files of a new application. The directory must not exist, or must be empty, like `.` in a new directory, and Bimetal creates it and its missing parents. All of these files are yours:

| File | Contents |
| --- | --- |
| `Cargo.toml` | The Rust package, with `bimetal` and `serde` as dependencies. It is its own Cargo workspace |
| `src/lib.rs` | A sample contract: one model and one function |
| `bimetal.toml` | A `[python]` and a `[typescript]` table, which turn on both packages |
| `python/pyproject.toml` | The Python project |
| `python/pdm_build.py` | The build hook that tags wheels for the stable ABI and the extension's platform |
| `typescript/package.json` | The npm package |
| `.gitignore` | Build output and the platform-specific native artifacts |
| `.gitattributes` | Keeps Git from converting the line endings of generated files |

The directory's name becomes the application name: the Cargo package and npm package `my-app`, and the Python package `my_app`. It uses lower-case letters, digits and single hyphens. Its Python package can't be a Python keyword, the name of a standard-library module such as `test` or `email`, or the name of a package the generated code imports, such as `pydantic` or `numpy`, which it would hide.

The application depends on the `bimetal` crate of the command's own version on crates.io. `--bimetal-path` writes a path dependency on a checkout of Bimetal instead, relative, with `/` between its parts on every platform, when the application and the checkout share a parent directory. `--bimetal-git` writes a git dependency.

With `--json`:

```json
{
  "status": "ok",
  "application": "my-app",
  "directory": "/path/to/my-app",
  "files": ["Cargo.toml", "src/lib.rs", "bimetal.toml", "…"]
}
```

## `bimetal build`

```text
bimetal build [--config <path>...] [--workspace] [--force] [--only <python|wasm|node>...] [--fast]
```

```text
Compiling bank: contract discovery, Python extension, Node.js addon
  Compiled the contract discovery in …s
  Compiled the Python extension in …s
  Compiled the Node.js addon in …s
Built bank 0.1.0.
  Python package bank in python
  npm package bank in typescript
```

A build compiles what the enabled hosts need: the WebAssembly module for a `[typescript]` table with the Wasm backend, the Python extension for `[python]`, and the addon for the Node.js backend. When a Node.js addon or Python extension is already being built and yields the same checkout `inputs` as `bimetal check --rebuild`, Bimetal reads the contract directly from that artifact instead of running a separate contract discovery build. For a Python extension, Bimetal uses the same Python interpreter lookup as PyO3 (`PYO3_PYTHON`, then `VIRTUAL_ENV` or `CONDA_PREFIX`, then `python` and `python3` on `PATH`), and falls back to the separate contract discovery build if loading the extension fails. It installs the native artifacts after it writes the generated files.

If the sources and the generated files both match the fingerprints in `bimetal.toml`, and nothing that only this machine's last build read changed, the command compiles nothing and prints `bank 0.1.0 is up to date.` In a fresh clone, where only this platform's native artifacts are missing, it compiles only those. `--force` compiles everything and writes the packages again.

`--only <target>` (repeatable: `python`, `wasm`, `node`) restricts the build to the named host targets for faster local iteration. With `--workspace`, applications that enable none of the requested targets are skipped; with a single application or explicit `--config`, requesting a target that an application does not enable is an error. `--fast` compiles WebAssembly with `opt-level = 1`, no LTO, and 256 codegen units into a separate `target/bimetal/wasm-fast-2` cache so release caches stay intact. Whenever `--fast` is set or `--only` skips an enabled host, `build` updates only the selected host files and leaves `[generated]` in `bimetal.toml` unchanged (printing `partial` in text and `"partial": true` in JSON), so `bimetal check` still reports the package out of sync until a full `bimetal build` runs.

With `--json` for one application:

```json
{
  "status": "ok",
  "application": "bank",
  "version": "0.1.0",
  "hosts": [
    {
      "host": "python",
      "package": "bank",
      "directory": "/path/to/bank/python",
      "files": ["bank/__init__.py", "bank/api.py", "…", "bank/native.abi3.so"]
    },
    {
      "host": "typescript",
      "package": "bank",
      "directory": "/path/to/bank/typescript",
      "files": ["bank/api.d.ts", "bank/api.js", "…", "bank/native/native.node"]
    }
  ]
}
```

With `--workspace` or multiple `--config` flags, `--json` returns `{"status": "ok" | "unchanged", "applications": [...]}` where each element is one application report in the order requested.

`status` is `"unchanged"` when nothing was compiled. `hosts` lists the enabled hosts, in the order `python`, `typescript`, each with its package, the project that holds it, and the package's files relative to the project: the generated files, and then this platform's native artifacts.

### What a build checks

Before it compiles, a build stops if an application in `dependencies` has not been built, or no longer matches its sources, and names the command that builds it. When `--workspace` or multiple `--config` flags include both a dependency and its dependent, Bimetal builds the dependency first automatically. After discovery, it stops if a model or error that the application imports from a dependency is missing from what that dependency generated, or differs from it, as when the two applications turn on different Cargo features of its package. It also stops if a package of the application isn't a Rust library: its `[lib] crate-type` may list only `lib` or `rlib`. Remove `cdylib`, because Bimetal builds the native libraries and the WebAssembly module itself.

After the WebAssembly build, it stops if the module lacks a function, resource or method of the contract, or has one the contract lacks, as when `#[cfg(target_arch = "wasm32")]`, or its negation, is on an export. It also stops if the module imports a symbol nothing defines, and names it.

Every build checks the files you own, even one that compiles nothing, and reports every problem in one error, together with any problem in the contract. It does so before it writes any file, and only for the enabled hosts:

- `Cargo.toml`, `pyproject.toml` and `package.json` declare the same version.
- `package.json` declares a `name`, the npm package name, and `"type": "module"`. Its root export points into `<name>/`, and `files`, if present, includes `<name>`, so `npm pack` contains the generated package.
- `pyproject.toml` depends on `pydantic` 2.7 or later, also on `numpy` 2 or later if the contract uses buffers, and on `pyarrow` 16 or later if it uses Arrow values, and allows no older version. With `pdm-backend`, `[tool.pdm.build]` sets `is-purelib = false`, and its `includes` cover the Python package, so wheels are platform-specific and contain it.
- `package.json` lists `apache-arrow` 21.2 or later in `peerDependencies` if the contract uses Arrow values, and allows no older version.
- For each application in `dependencies` whose declarations the contract uses, `pyproject.toml` depends on its distribution, and `package.json` lists its npm package in `peerDependencies`.

## `bimetal check`

```text
bimetal check [--config <path>...] [--workspace] [--rebuild]
```

`check` checks the files you own as `build` does, and then succeeds without compiling if the fingerprints match. Otherwise, or with `--rebuild`, it compiles contract discovery and, with the Wasm backend, the WebAssembly module, generates the packages, compares the result with the files on disk, and lists each missing, changed or stale file on its own line, relative to `bimetal.toml`:

```text
error: the generated files are not in sync with the Rust sources; run `bimetal build`
  changed: python/bank/api.py
  stale: typescript/bank/old/index.js
```

It never writes generated files or `Cargo.lock`. Native artifacts are no part of the check, because each platform builds its own, and `check` compiles none. [Keeping packages current](../guides/current.md) says when to use each form.

With `--json`, a passing single-application check prints `"status": "ok"` and the same `application`, `version` and `hosts` as `build`; a multi-application check prints `{"status": "ok", "applications": [...]}`. A check that finds files out of sync lists them beside `error`:

```json
{
  "status": "error",
  "error": "the generated files are not in sync with the Rust sources; run `bimetal build`\n  changed: python/bank/api.py",
  "missing": [],
  "changed": ["python/bank/api.py"],
  "stale": []
}
```

## `bimetal warmup`

```text
bimetal warmup [--config <path>...] [--workspace] [--package <name>...] [--only <python|wasm|node|discovery>...] [--fast] [--locked] [--offline] [--frozen]
```

Pre-compiles third-party crates (`bimetal`, `pyo3`, and all reachable non-workspace dependencies and build dependencies) using the exact path remaps, rustc wrapper, profile settings, and unified features that `bimetal build` uses, while leaving workspace crates unbuilt and `bimetal.toml` untouched.

When the workspace's root `Cargo.toml` configures `[workspace.metadata.bimetal]` with `features = "workspace"`, `bimetal warmup` resolves unified features from `applications` and `wasm` without needing any `bimetal.toml` files on disk. Passing `--config` or `-p`/`--package` (repeatable) narrows the compiled crates to those reachable from the selected applications or packages while keeping the full workspace's unified features, which lets a service Docker image cache only the crates it uses before copying application sources or `bimetal.toml` files. Otherwise, pass `--config`, `--workspace`, or `--package`, or run inside an application directory.

With `--json`:

```json
{
  "status": "ok",
  "targets": ["python", "wasm"],
  "packages": 42
}
```
