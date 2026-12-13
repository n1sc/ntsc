# Rust adaptor autogen standard

This is the contract for Neutron's Rust-crate interop autogen: what
`ntsc cargo install` / `ntsc build` generate, how the compiler consumes
it, and when it rebuilds. The normative schema is the `ExportManifest`
model in `crates/ntsc-cargo/src/metadata.rs`; this document describes
the contract in prose. Producers must emit it; readers must tolerate
it.

> **Note — this is an experimental workflow.** Nothing in this page
> applies until the project opts in with `[experimental]
> rust_modules = true` in `neutron.toml`. Rust crate imports
> (`use @crate`) are disabled by default, and builds fail with a
> "disabled by default" error before any autogen or compilation happens.
> See [Experimental features](experimental.md) for the opt-in and the
> [Rust adaptors guide](../guide/rust-adaptors.md) for day-to-day usage.

## Layout

Per project, under `<project>/.ntsc/<crate>/`:

| File | Contents |
| --- | --- |
| `Cargo.toml` | Package `ntsc-adaptor-<crate>`, `crate-type = ["staticlib"]`, one path dependency on the cached crate source plus `tokio` when async bridges need it. `[package.metadata.ntsc] crate-version` records the source version the adaptor was generated against. |
| `src/lib.rs` | Starts with `#![deny(unsafe_code)]`. One `#[no_mangle]` bridge per exported function (see Naming), private marshaling helpers, the object registry when struct handles cross the boundary, and one `__NtscCb_<Trait>` impl per callback trait. |
| `<crate>.export.json` | The export manifest (see Manifest). |

Heavy artifacts live outside the project in the global cache
(`~/.ntsc/cargo`, or `$NTSC_CARGO_HOME` when set): compressed
`.crate` archives, extracted sources, and compiled artifacts.
Cargo shares intermediate files in `build/shared/<target>/`. Each project
keeps its final archives under `build/bundle/`. Standalone adaptor builds
use `build/<crate>-<version>/<target>-<key>/`.

## Scope and no-binder policy

Autogen is crate-wide. Discovery follows reachable public `pub mod` chains,
public re-exports, enabled feature branches, impl blocks, public fields, and
supported callback traits. One generated adaptor and one manifest cover the
crate; adding a public module does not require a separate binding file.

The project policy is to extend this shared generator rather than introduce
per-crate binders. A supported signature is emitted automatically. A public
item that cannot be represented safely is retained as an explicit manifest
entry with `unsupported`, `conditional`, or `probe_failed` status and a
reason. “All Rust modules” therefore means all reachable public modules, not
that arbitrary Rust lifetimes, unconstrained generics, unsafe contracts, or
process-specific runtime invariants can be inferred at the FFI boundary.

Discovery handles single-arm, zero-argument literal item macros and
attribute-only repeated-item wrappers, including invocation-supplied cfg
predicates. It preserves macro scope and host/default or requested feature
gates; unknown custom build-script flags are disabled, not assumed enabled.
Available path or exactly pinned cached dependency re-exports are scanned
with their forwarded Cargo features. This is not general macro expansion or
a compiler-derived API inventory in the default source scan. Generated
`OUT_DIR` includes can supply Cargo build-script cfgs. With
`experimental.rust_compiler_discovery = true`, a nightly Rust compiler
expands the selected dependency before classification, including procedural
macro outputs. The adaptor still checks which expanded signatures fit its ABI.

### Call-site specialization

An explicit result type on a Rust call or macro invocation requests an
on-demand bridge. Scoped Rust expressions and sessions use the same Cargo
graph. The program sources and generated ABI wrappers live in separate Rust
modules under `.ntsc/.bundle-<digest>/src/`. The digest identifies the
specialized archive. Cargo reuses dependency builds across specializations.
Manifest coverage counts the pregenerated API. See the
[call syntax and ownership rules](../guide/rust-adaptors.md#rust-expressions-and-borrows).

## Performance goals

Autogen must be fast both on a cold dependency and during ordinary edits:

- unchanged dependencies skip source discovery when their input fingerprint
  matches;
- generated files are rewritten only when their bytes change;
- multiple adaptors share one Cargo build graph and compiled artifacts are
  reused from the global cache;
- a change to one path dependency invalidates that dependency without forcing
  unrelated adaptors to rescan.

Performance work should compare cold generation, unchanged warm builds, and
single-dependency edits separately. New coverage should improve the shared
classifier/discovery pipeline, cache keys, or incremental invalidation rather
than adding a manual binder.

## Naming

- Bridge symbol for exported function `f` of crate `foo`:
  `ntsc_adaptor_foo_f`. The `_async` offload alias appends `_async`.
- Hyphenated crate names normalize `-` to `_` in symbols and lib names. The
  same rule keys the manifest tables, so a package `mewsic-tui` reached
  through `use @mewsic_tui` resolves its return types, async flags, and method
  bridges: both spellings find the same entry. Without it, a lookup missed
  the manifest and every call fell back to the string-handle assumption —
  silently mistyping a `bool` return as a handle.
- Name collisions across modules dedup as `name_2`, `name_3`, …
- Callback trait `T` gets struct `__NtscCb_T`, an event queue, and the
  poll family `__NtscCb_T_poll`, `__NtscCb_T_arg_count`,
  `__NtscCb_T_arg`, `__NtscCb_T_arg_str` (same symbol prefix scheme).
- Object retain/release entry points:
  `ntsc_adaptor_<crate>_object_retain` / `_object_release`.

## Crossing with a result

Returns use the manifest label and the payload's ownership-safe handle
representation. The important distinction is between scalar option cells and
nullable handles for values that already have a runtime handle:

| Return | Arrives as | Read it with |
| --- | --- | --- |
| Owned `Struct` | an object handle | generated `Type_field` accessors or method syntax |
| `Option<int>`, `Option<bool>`, `Option<float>` | an option cell handle, `0` for `None` | option operations / nullness checks |
| `Option<String>` / `Option<Vec<T>>` | a nullable string or array handle | test for `0` before using the handle |
| `Option<Struct>` | a nullable object handle | test for `0`, then use object accessors or methods |
| `Result<usize, E>`, `Result<bool, E>`, `Result<f32, E>` and other integer or float widths | an integer, boolean, or float | direct calls and `await` return the success value. Integer overflow raises an exception. |
| `Result<T, E>` | the `Ok` payload representation | `Err` becomes a catchable Neutron exception |

The generated manifest is authoritative for nested and foreign types. Do not
rewrite an API as an out-parameter merely to work around an old binding rule;
if a safe shape is missing, add it to the shared autogen classifier and emitter
so every crate benefits.

### Fixed-size bytes and fluent receiver returns

A parameter `[u8; N]` uses the existing `bytes` label when `N` is a numeric
literal. The bridge copies bytes into owned scratch, uses checked `TryFrom`
to construct the array, and raises an exception on a length mismatch before
calling Rust. Borrowed arrays use that scratch only for the call; successful
mutable calls copy back into the original byte handle. Named and generic
lengths remain unsupported, as do mutable fixed-byte callback arguments.
Method returns of byte arrays retain their existing `array[int]` labels;
fixed-byte public field getters use the existing `bytes` label.

A synchronous method with a borrowed receiver and a direct `&Self` or
`&mut Self` return uses the existing `object[T]` label. When the receiver
is the sole possible source, returning the receiver itself retains its existing handle. Returning a different object of the same
type creates a projection when the object implements `Send + Sync + 'static`.
Signatures with temporary inputs that might back the result can return the
receiver by identity. A different address raises an exception in that case.

A method returning a reference to a different concrete object can produce a
projected handle. Free functions can also project from borrowed object
arguments. The projected handle holds all possible source borrows, including through
`Option` and `Result` returns. A read-only projection permits shared access.
A mutable projection holds the source exclusively until its last release.
Moving a projected value out of the registry fails. The registry releases
nested projections iteratively when their handles go out of scope.

The returned share is owned by the destination slot or expression temporary.
Replacing a slot releases its prior share even if that slot was an argument;
a previously consumed handle releases as a no-op. Keeping an extra share
alive continues to block mutable borrowing under the runtime's uniqueness
check. These additions reuse schema-v3 labels and bump the emitter revision
to invalidate previously generated source.

### Compile-audited boundary corrections

Mutable `String` and `str` parameters use mutable owned scratch and copy their
bytes back into the caller's string handle after a successful call, like mutable
byte parameters. Optional and fallible byte returns borrow their result without
assuming it implements dereferencing, so fixed arrays work too.

Scalar/string arrays returned by manifested Rust calls are fresh owned values,
including direct and method-style calls. Destination slots adopt them, and
discarded results or fresh borrowed call arguments are reclaimed rather than
leaked. This follows the existing Neutron array drop rules.

Concrete standard-library trait arguments made entirely from scope-independent
Rust types use explicit UFCS dispatch. This avoids ambiguous calls such as
`Borrow<[u8]>::borrow` when the receiver also implements reflexive borrowing.
Local and unresolved generic arguments retain the existing conservative rules;
this is not universal trait specialization. Imports rooted in `alloc` bring
that built-in crate into scope.

Explicit imports take precedence over same-named aliases elsewhere in a crate.
Both `std::time::Duration` and `core::time::Duration` parameters use millis.
Structs with known unsized fields cannot receive owned shared-registry handles.
Known non-`Send` field shapes (including `Rc` and raw-pointer markers) also
exclude owned handles, unless the upstream type supplies a `Send` implementation.
The shared registry's `Send + 'static` bound is never weakened.
When the analyzed crate is Tokio itself, the async runtime features are merged
into its source-pinned dependency instead of emitting a duplicate TOML key.
These corrections use emitter revision 4.

### Option-cell ownership across the boundary

Scalar option cells are libc-allocated (`_ntsc_option_cell` /
`_ntsc_option_float_cell`) and always have exactly one owner:

- **Return direction** — the generated bridge returns a cell that Neutron
  codegen adopts; every Neutron drop path (`option_free`) frees it. A `None`
  return is the handle `0` and allocates nothing.
- **Parameter direction** (Rust→Neutron callbacks) — the bridge mallocs a
  cell for each `Option<T>` argument and reads it back with
  `_ntsc_option_scalar` (`std::ptr::read`, no free). The *Neutron callback
  parameter owns the cell*: its standard option drop is the only free. Never
  read a callback's option cell twice, and never free it from the Rust side
  — the paired contract relies on Neutron's slot drop running exactly once.

## Manifest

Top level: `schema_version` (currently 3), `module` (the crate name),
optional `description` from the Cargo package,
`functions` (bridges, async aliases, and poll entries, then
unsupported items), `callbacks` (trait, generated type, methods with
queued argument labels in order). `types`/`enums` are reserved and
empty in v3.

A typed entry carries `name`, `path` (crate-rooted call path),
`status` (`"typed"`), `params` (`[{name, tier, type}]`),
`return` (`{tier, type}`), `symbol`, `async`, and optional `doc`.
Parameter names follow the Rust declaration where available. An optional
`help` string explains argument units or required lengths in Neutron.
An untyped entry carries `name`, `path`, `status` (one of
`"opaque"`, `"conditional"`, `"unsupported"`, `"probe_failed"`),
`reason`, and optional `signature`. Only tier-1 labels appear
(`"string"`, `"bytes"`, `"int"`, `"bool"`, `"float"`, `"void"`,
`"object[T]"`, `"option[…]"`, `"result[…]"`, `"array[…]"`,
`"callback[T]"`).

Version policy: a breaking shape change bumps `schema_version`.
Readers must ignore unknown fields, treat missing sections as empty,
default a missing entry `path` to its `name` and a missing `async`
to `false`, and skip entries they cannot use. A malformed manifest
reads as empty, and Rust calls then fall back to the string-handle
assumption.

## Coverage

`ntsc cargo coverage` reports export-manifest entry counts for every direct
`[rust-deps]` adaptor. Pass a crate name to restrict the report to one adaptor.
The report covers the functions, types, and enums discovered across all active
public modules in that dependency; it is manifest coverage, not Rust source-line
coverage. Treat unsupported counts and reasons as the input list for shared
autogen work, not as a list of binders to maintain. Missing manifests are
reported without failing the command.

The `ntsc-cargo` coverage example can classify cached sources directly without
creating adaptors, copying sources, resolving dependencies, or building the
inspected crates. Its sorted JSON includes exact package versions and rejection
reasons, but source classification is not proof of complete upstream discovery
or bridge compilation. A zero-item scan has an unknown (null) percentage.
See [the cached-crate audit](rust-coverage-audit.md).

## Determinism

Manifest bytes are a pure function of the discovered API: functions
sort by name, unsupported entries sort by name (then path, then
reason), serialization is `serde_json` pretty output in struct field
order. Identical APIs produce identical bytes.

## Freshness

Neutron writes generated files only when their contents change. The CLI
selects bridges from the declarations in the compiled LLVM module and
includes only dependencies from the current manifest. Cargo tracks changes
to the selected bridges, dependency graph, features, and build scripts.

Project paths, compiler identity, host, and profile distinguish final
archives. Scoped Rust expressions also have a specialization key so
concurrent links can use different function bodies. Cache cleanup checks
the last use of each build independently.
