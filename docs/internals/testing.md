# Testing

Bimetal's promises are about what happens on the far side of a boundary, so most of its tests build real packages and call them from real hosts.

## The commands

[Mise](https://mise.jdx.dev) installs the pinned Python, Node.js and uv, and sets `PYO3_PYTHON`, and `rust-toolchain.toml` pins Rust for rustup. Run these once:

```bash
mise trust
```

```bash
mise install
```

Without Mise, set `PYO3_PYTHON` to a Python interpreter that [the requirements](../reference/limits.md#requirements) allow, and run the commands of each task in `mise.toml`.

The examples commit their generated packages, so after you change the CLI, the macros or the runtime, regenerate them and run every host:

```bash
mise run example
```

For a change inside one crate, its own tests are quicker:

```bash
cargo test --locked -p bimetal-cli
```

Before you hand off, run all four:

| Command | Covers |
| --- | --- |
| `mise run lint` | rustfmt, and Clippy with warnings as errors, for combinations of the `python`, `node` and `arrow` features and for `wasm32`, then for each example |
| `mise run test` | Unit tests of every crate, then discovery, the Python boundary, which embeds CPython, and `fork`, with each version of Arrow, then the runtime's unit tests with the `node` feature |
| `mise run example` | Every example from end to end, as [the examples](#the-examples) describes |
| `mise run check-examples` | The same, but it verifies the committed outputs instead of rewriting them |

`check-examples` compares against what git holds, so stage or commit first. `mise run lab` times every crossing on each host, as [the crossing lab](#the-crossing-lab) says. `mise run bench` measures build times, peak memory and artifact sizes on this machine, and writes them to `target/bench/report.md`. CI doesn't run it.

## The layers

| Layer | Runs | Proves |
| --- | --- | --- |
| Unit tests | `cargo test` in each crate | The rules in isolation: naming, fingerprints, publication, validation |
| Macro diagnostics | `packages/macros/tests/diagnostics` | A bad signature gives a clear compile error, not a confusing one |
| The runtime's tests | `packages/runtime/tests/contract.rs`, `python.rs` and `fork.rs` | Discovery, and the Python boundary, embedding CPython and driving async calls with asyncio |
| Examples | `mise run example` | Every feature, called from Python, Wasm and the addon |
| The check | `mise run check-examples` | Each machine rebuilds the committed output, byte for byte |
| The crossing lab | `mise run lab` | The time of each crossing, against another version of Bimetal or against the gate's limits |
| Benchmarks | `mise run bench` | Build times, and copies against what each boundary should make |

`fork.rs` is alone in its binary because `fork` copies only the calling thread.

## The examples

`mise run example` builds each example, and takes its hosts and their projects from `bimetal check --json`, so a project may lie anywhere. An example may hold several applications, as `apps/examples/billing` does, and each builds after those that its `dependencies` names. For each application, it runs:

- the Python tests, then `mypy --strict` and strict pyright on the generated package;
- the TypeScript tests, which also type-check against the generated declarations.

Then, for the whole example, `apps/examples/check-packages.py` checks that each wheel and npm tarball holds every file of its package, this platform's native artifacts among them, and installs each host's packages together into a new project outside the repository, which imports every one, so a package finds the packages it imports from.

After the examples, it runs the showcase's TypeScript suite again on the Node.js backend, from the copy `apps/examples/showcase_node.py` builds in `target/examples/showcase-node`, at the showcase's depth in the checkout. Every test file runs there unless `apps/examples/run` lists it as Wasm-only, so a new file can't go untested on the addon. Last, `bimetal new` scaffolds an application outside the repository, so that the repository's `rust-toolchain.toml` and `.gitignore` don't apply, builds it, and calls it from Python and from TypeScript.

The tutorial and the guides' samples are in those tests, in `test_tutorial.py`, `tutorial.test.ts`, `test_guides.py` and `guides.test.ts`.

A new feature goes in `apps/examples/showcase`, with tests on every host. A bug gets a test in the showcase, so that it stays found.

## The crossing lab

`apps/benchmark/lab.py` times each kind of crossing on each host, so that a change to the runtime, the macros or the CLI can be measured against the version before it. It copies the probe (`apps/benchmark/probe`), an application with one export for each kind of value and call, into `target/lab`, builds it there with this checkout's CLI, and runs `lab_python.py` on the Python package and `lab_node.mjs` on the npm package, once on the Wasm module and once on the addon. No generated file lands in the checkout.

```bash
mise run lab -- --hosts python,node --base main
```

With `--base`, the lab extracts that git ref into `target/lab/base`, builds it as well, and runs the two builds in turns, one process of each per round, in an order that alternates. A change in the machine's load then reaches both, and the report gives each case's ratio between them with its spread across rounds. A later run against the same commit reuses the base's builds.

Each case is the median, over rounds, of the median time per call of its samples. A case named `<name>-raw` calls the native function that the wrapper of `<name>` calls, with the arguments that the wrapper passes, so the difference is the wrapper's share, and a case named `floor-*` makes no call into Rust: it is the least that the same kind of crossing costs in the host itself, such as handing a future to a Python thread and back. `wait-32` makes 32 calls that wait at once, `wait-32-contended` does so while another Python thread competes for the interpreter lock, and `spin-async-32` makes 32 calls at once that each work for about 170 µs without waiting.

CI runs the gate on Linux x86_64: `--gate apps/benchmark/lab-gate.json` fails when a case exceeds its limit, which is a multiple of `noop-raw` in the same process, or of another case for a key such as `spin-async-32/spin`. A multiple holds across machines better than a time does, and each limit leaves two to three times the room that a run on an Apple M5 needs, and four to five times for calls that wait, whose time varies most between machines, so the gate catches a lost optimization rather than noise.

## The docs

`apps/cli/tests/docs.rs` holds the docs to what they describe: every Rust, Python and TypeScript sample in the README and in `docs/` has its lines, in order, in a program in `apps/examples/` or `apps/trials/`, every relative link goes somewhere, and the prose has none of the dashes the style rules out.

## CI

`.github/workflows/ci.yml` runs this matrix:

| Job | Lint | `mise run test` | Examples | Byte check |
| --- | --- | --- | --- | --- |
| Linux x86_64 (`ubuntu-latest`) | Yes | Yes | `check-examples` | Yes |
| Linux arm64 (`ubuntu-24.04-arm`) | | Yes | `check-examples` | Yes |
| macOS arm64 (`macos-latest`) | | Yes | `check-examples` | Yes |
| Windows x86_64 (`windows-latest`) | | Yes | `example`, on `main` only | Reported, on `main` only |

Pull requests run Linux x86_64 and macOS, and on Windows only the tests, while `main` runs every row in full. Linux x86_64 also runs [the crossing lab's gate](#the-crossing-lab). A final step loads the bank's Python package on Python 3.13, and on the oldest Node.js allowed, the bank's npm package, which uses the addon, and the showcase's, which uses the Wasm module. Every job starts with the setup steps in `.github/actions/setup`. No job of this workflow reads a secret, and its token can only read the repository, so a pull request from a fork has nothing to take. Each action is named by a commit, which Dependabot updates.

On Windows, mise runs a task through `cmd.exe`, so the `test` task has plain commands for it, and Git Bash runs `apps/examples/run`. On `main`, before it builds anything, it runs `bimetal check` on each example in the fresh clone, which fails the job if the committed fingerprints don't hold there, and then `bimetal check --rebuild`. That comparison doesn't stop the job, because the Wasm module can differ there, as [Reproducible output](reproducible.md#windows) says. Then it runs `example` rather than `check-examples`.

The Python boundary tests need the `python` feature, and the test binary must find libpython when it starts. `mise run test` adds an rpath to the interpreter's library directory, because macOS removes `DYLD_*` variables from child processes. Windows finds the interpreter's DLL on `PATH` instead.

## Which test guards what

| Promise | Test |
| --- | --- |
| A native call doesn't hold the interpreter lock | `functions_run_without_the_interpreter_lock` |
| Rust checks field rules on arguments and on returns | `rust_checks_the_field_rules_of_arguments`, `rust_checks_the_field_rules_of_returns` |
| Bad arguments name the function and the parameter | `argument_errors_name_the_callable_and_the_parameter` |
| A buffer crosses only in native byte order | `buffers_cross_only_in_the_native_byte_order` |
| An interrupt while reading arguments isn't lost | `interrupts_while_reading_arguments_propagate` |
| The extension records its contract's hash | `the_module_records_the_hash_of_its_contract` |
| An async call keeps its value from the call until it finishes | `async_calls_hold_the_value_from_the_call_until_they_finish` |
| A waiting call's result reaches its own loop, also on a loop without readers, on two loops at once and while another thread competes for the interpreter lock, and a closed loop leaves no socket open | `waiting_calls_reach_their_own_loop` |
| An async export that works long starts its calls on workers, and comes back once it works briefly | `async_calls_that_work_long_start_on_workers`, and the unit tests of `bimetal/src/runtime/pace.rs` |
| An async call takes its lock when it's made | `async_calls_take_the_lock_when_they_are_made` |
| Taking a value fails while a call holds it | `taking_a_value_closes_the_resource_unless_a_call_holds_it` |
| Arrow crosses through the PyCapsule interface | `arrow_values_cross_through_the_pycapsule_interface` |
| A stream crosses one batch at a time both ways, and no pull waits holding the interpreter lock | `streams_cross_one_batch_at_a_time` |
| pyarrow, DuckDB and Polars read a returned stream and pass one, which stops when they stop | `apps/examples/streams/python/tests/test_streams.py` |
| A stream crosses lazily to TypeScript on both backends, and a `break` closes its source | the `arrow streams` suite of `apps/examples/showcase/typescript/tests/showcase.test.ts` |
| A callback can't deadlock on the resource whose call it's inside | `test_a_function_cannot_change_the_resource_it_was_called_from`, and its neighbours in `test_shelf.py` and `shelf.test.ts` |
| A panic raises `PanicException` with its message | `panics_raise_the_panic_exception_with_their_message` |
| Async calls work in a forked child, and the parent's streams fail there | `async_calls_run_in_a_forked_child` |
| A sync constructor can spawn tasks | `sync_constructors_can_spawn_tasks` |
| A build keeps your files and removes stale generated ones | `reconciliation_preserves_user_files_and_removes_stale_generated_files` |
| A build refuses to overwrite your files, before it changes anything | `reconciliation_rejects_user_owned_collisions_before_mutating` |
| A moved project leaves nothing behind and keeps your new files | `a_moved_project_leaves_no_old_files_and_keeps_the_users_new_ones` |
| An interrupted publication is reported, then finished | `an_interrupted_publication_is_reported_and_then_finished` |
| A panic ends the Wasm module, and later calls say so | `apps/examples/showcase/typescript/tests/panic.test.ts`, `async-panic.test.ts` |
| A trap without a panic ends the module the same way | `apps/examples/showcase/typescript/tests/trap.test.ts` |
| A trap inside a host callback is still a trap | `apps/examples/showcase/typescript/tests/callback-trap.test.ts` |
| A package works in a browser, through a loader, and through Vite | `browser.test.ts`, `vite.test.ts` |
| Each host holds up under load | `apps/examples/bank` |
| An application's packages import the models and errors of the applications it depends on, whose classes stay the same, on both TypeScript backends | `apps/examples/billing` |
| A build stops on a dependency that has not been built, is out of date, is in a cycle or lies outside the workspace, and on a Cargo package that two applications link, and a dependency shares the build's Cargo context only when its folder adds nothing to it | the tests of `project/external.rs` |
| A build stops on a model or error that it imports from a dependency when the dependency's build left it out or generated it differently, as different Cargo features would | `imported_declarations_match_what_their_dependency_generated` |
| A change elsewhere in the workspace leaves an application's fingerprint alone | `the_rest_of_the_workspace_leaves_the_fingerprint_alone` |

## What's not tested

This list is as of 10 November 2026, and should shrink.

- **Windows and Linux arm64, for the newest features.** Resources across calls, callbacks, protocols, error details and Arrow streams have run on macOS arm64 and Linux x86_64 only, and the five trials on macOS arm64 only, with Python 3.11 and Node.js 24. The matrix above covers the other two platforms from its first run on the public repository.
- **The addon's courier during shutdown.** Its slot closes the use-after-free window that a review found in the thread-safe functions it replaced, and it has no regression test. It was checked by reading.
- **The Polars bridge.** It uses `transmute` between two versions of `repr(C)` structs. Tests exercise it, and nobody has reviewed it independently.
- **Memory.** No test runs under a sanitizer or Miri, or checks for leaks across long runs.
- **Bundlers other than Vite, and browsers other than headless Chrome.**
- **Publishing.** Wheels and tarballs are built and installed locally. None has gone to PyPI or npm.
