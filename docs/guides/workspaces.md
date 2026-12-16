# Workspaces

`bimetal new` makes a Cargo package that is its own workspace. To add it to an existing one, remove its `[workspace]` table and list the directory in that workspace's `members`. `bimetal.toml` stays beside the package.

## Keeping projects somewhere else

Set `project` to put a host's project anywhere outside the Cargo package, and move its manifest there:

```toml
[python]
project = "../python"
```

A larger application is often laid out this way, with its models in one package of the workspace and its API in another, and the projects at the top, beside `crates/`:

```text
app/
├── Cargo.toml
├── crates/
│   ├── core/
│   └── api/
│       ├── bimetal.toml
│       └── src/
├── python/
└── typescript/
```

```toml
[application]
additional_packages = ["app-core"]

[python]
project = "../../python"

[typescript]
project = "../../typescript"
```

`bimetal build` finds that `bimetal.toml` from `crates/api` and the folders below it, the way Cargo finds `Cargo.toml`. From the top of the workspace, pass `--config`:

```bash
bimetal build --config crates/api/bimetal.toml
```

A project can't be the folder of `bimetal.toml` or one of its parents, can't be inside Cargo's target directory, and can't be another host's project or inside it.

## Linking more packages

`additional_packages` links other packages of the same workspace into one application. Each must be a library, and must depend directly on `bimetal`.

Each package's name, without the `-`-separated prefix that all the packages share, comes first in its namespaces. With `app` and `app-hardware`, the `annotation` module of `app-hardware` becomes `app.hardware.annotation` in Python and `app/hardware/annotation` in TypeScript. Nothing is left of `app`, so the application package's own declarations are at the root.

[`apps/examples/showcase/geometry`](../../apps/examples/showcase/geometry/src/lib.rs) is linked this way, as the `geometry` namespace. Another package's models and errors work in your signatures like your own:

```rust
/// The length of a route. Uses an error declared in the `geometry` namespace.
#[bimetal::export]
pub fn route_length(route: Vec<Point>) -> Result<f64, GeometryError> {
```

A workspace that groups its packages in folders can name the namespaces after the folders instead:

```toml
[application]
name = "xf"
additional_packages = ["xf-core", "xf-trading", "xf-polymarket", "xf-sports"]
namespaces = "folders"
```

Each package is then named after its folder below the base folder, the deepest folder that holds every linked package, the application package's included, one namespace per folder. The application package's declarations are at the root. Here the application is `xf-bindings`, in `packages/bindings`:

```text
packages/
├── bindings/
├── core/
├── trading/
└── sources/
    ├── data/
    │   └── sports/
    └── venues/
        └── polymarket/
```

`packages/` holds them all, so the namespaces are `core`, `trading`, `sources.venues.polymarket` and `sources.data.sports`. The `markets::fees` module of `xf-polymarket` becomes `xf.sources.venues.polymarket.markets.fees` in Python and `xf/sources/venues/polymarket/markets/fees` in TypeScript. `sources`, `sources.venues` and `sources.data` are namespaces too, which hold only the namespaces below them.

Switching the setting can move the application package's own exports. With the default, `"packages"`, its function `greet` is `xf.bindings.greet`, because nothing but `xf` is shared by every name. With `"folders"`, it is `xf.greet`.

The base folder depends on every linked package. Linking a package outside `packages/`, or moving `bindings` out of it, moves the base folder up and renames every namespace.

Every package that declares exports has to be linked, as the application package or in `additional_packages`, which takes only members of the workspace, and has to be inside the workspace's folder. A git or registry dependency that declares exports needs `"packages"`.

A `-` in a folder's name becomes `_` in Python, as in a package's. Bimetal stops when a folder's name can't be a Python module and the Python package is on, when a linked package's folder holds all the others, which would give it the root, and when a module and a folder become the same module of either host.

## Depending on another application

A workspace can hold several applications, and one can use the models and errors of another in its signatures and import them from the other's packages. `dependencies` names the other application by the folder of its `bimetal.toml`, relative to this one's:

```toml
[application]
dependencies = ["../money", "../tax"]
```

[`apps/examples/billing`](../../apps/examples/billing) holds three applications in one workspace: `money`, `tax`, which uses the models of `money`, and `invoices`, which uses those of both. A function of `invoices` takes and returns them like its own:

```rust
/// Tax `amount` at `rate`, as `tax` does.
#[bimetal::export]
pub fn taxed(amount: Money, rate: Rate) -> Result<Taxed, TaxError> {
```

The packages of `invoices` declare none of them, so a `Money` is the same class whichever package returns it, and an error of `money` is `money.MoneyError` in Python and `MoneyError` of the `money` npm package in TypeScript:

```python
invoice = issue(LINES, VAT)
self.assertIsInstance(invoice, Invoice)
self.assertIsInstance(invoice.rate, tax.Rate)
self.assertIsInstance(invoice.total, tax.Taxed)
self.assertIsInstance(invoice.total.gross, money.Money)
```

```ts
assert.throws(
  () => subtotal([LINES[0]!, dollars]),
  (error: unknown) => error instanceof MoneyError && error.code === "currency_mismatch",
);
```

A dependency builds first. Its build records in `[generated.namespaces]` where its packages hold each Cargo package's declarations, and an application that depends on it imports them from there. `bimetal build` stops, and names the command that rebuilds the dependency, when a dependency has never been built or no longer matches its sources, because then that record could be wrong. It never builds a dependency itself.

Cargo turns on, for each build, the features that any package of that build asks for, so a feature that only the dependent application turns on can add a model to a dependency's package, or a field to a model, that the dependency's own packages don't have. The record holds a hash of each model and error that a dependency generated, under `[generated.declarations]`, and the build stops when one that the application imports is missing there or hashes differently. Turn on the same features of that package in both applications.

Each host's package imports from the same host's package of the dependency, so a dependency whose declarations the application uses needs every host table that the application has. `pyproject.toml` depends on the dependency's distribution, and `package.json` lists its npm package in `peerDependencies`, so that an install holds one copy of it, which every package that imports from it shares. The build says which entries are missing. The example's projects find each other's in the repository: `pyproject.toml` through `[tool.uv.sources]`, and `package.json` through `file:` entries in `devDependencies`.

The rules:

- Every application is a member of the same Cargo workspace.
- The dependencies form no cycle. An application imports from the dependencies of its dependencies too, so `invoices` would import `Money` from `money` if it listed only `tax`.
- Each Cargo package belongs to one application. A package that a dependency links can't be linked into this one too, and two dependencies can't link the same package.
- A resource can't cross between applications. It lives in one native library, and each application builds its own, which also holds the Rust code of its dependencies.

## Sharing Cargo features across applications

By default, each application builds through its own link crate, so Cargo resolves features for that application alone. When a workspace holds several applications and one depends on a crate that enables extra features on a shared dependency, Cargo compiles that dependency and `bimetal` again for that application.

To resolve shared features once across the workspace, opt in from the workspace's root `Cargo.toml` and list the Cargo packages that participate:

```toml
[workspace.metadata.bimetal]
features = "workspace"
applications = ["money", "tax", "invoices"]
wasm = ["money", "invoices"]
```

`applications` lists every Bimetal application's primary package and any `additional_packages` it links, which native builds (contract discovery, Python extensions, and Node.js addons) unify across. `wasm` lists the subset linked by at least one WebAssembly application, so a Python-only or Node.js-only application never pulls native features into WebAssembly; a package can be in `wasm` and still be used by native-only applications. Listing both scopes in the root manifest means Bimetal never scans for sibling `bimetal.toml` files, so a partial checkout or Docker stage that has the workspace's `Cargo.toml` files and only some applications still resolves the same features and `source_fingerprint`. Each application checks its own membership when it builds or checks.

Each application's link crate receives unified features only for dependencies it already reaches, so crates that only another application uses stay out of its build. Editing another application's Rust code leaves this application's `source_fingerprint` unchanged, while changing a shared feature in another application's manifest invalidates the affected builds.

## Building, checking, and warming up a workspace

Run one command across the whole workspace, or across selected applications, so Cargo metadata resolves once and dependencies build before dependents:

```bash
bimetal build --workspace
bimetal check --workspace
bimetal build --config crates/core/bimetal.toml --config crates/app/bimetal.toml
```

When `features = "workspace"` is set, applications in the same dependency wave compile through one shared synthetic Cargo workspace per target (`cargo build --lib -p ...`), scheduling all link crates in parallel under one shared jobserver while keeping single-application WebAssembly output reproducible.

During local iteration, pass `--only python` (or `wasm` / `node`) to compile only the host you are testing, or `--fast` to build WebAssembly without LTO into a separate cache. Both leave `[generated]` in `bimetal.toml` unchanged until you run a full `bimetal build`.

In Docker images, pre-compile third-party crates in a dependency layer before copying application sources or `bimetal.toml` files:

```bash
bimetal warmup --locked --only python --package invoices
```

When `[workspace.metadata.bimetal]` sets `features = "workspace"`, `bimetal warmup` resolves unified features from `applications` and `wasm` in the root `Cargo.toml`, compiles only external dependencies with Bimetal's exact wrapper flags, and leaves every workspace crate unbuilt so later `bimetal build --locked` layers hit the cache. Passing `--package` (repeatable) or `--config` narrows the compiled crates to those reachable from the selected packages while keeping the full workspace's unified features; omit both to warm every package in `applications` and `wasm`.

## Moving things later

To move a package, change its `project` and move your own files, such as `pyproject.toml`, there. The next build deletes the generated files from the old project and writes them in the new one.

To rename a package, change `package` in its table, or `name`, and run `bimetal build`. The old package directory goes once nothing but Bimetal's files is left in it.

To stop building a host's package, remove its table. The next build deletes the files Bimetal generated for it.
