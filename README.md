<div align="center">
  <img src="extensions/shared/branding/neutron.svg" alt="" width="96" height="96">
  <h1>Neutron</h1>
  <p>A statically typed systems language with explicit ownership and native LLVM code generation.</p>

[![CI][ci-badge]][ci-link]
[![License][license-badge]](LICENSE)
[![Rust][rust-badge]][rust-link]

**[Get started](#getting-started)** ·
[Usage](#usage) ·
[Benchmarks](#benchmarks) ·
[Documentation](#documentation) ·
[Contributing](#contributing)

</div>

The **Neutron Type-Safe Compiler** (`ntsc`) turns a Neutron project into a native executable.
Values move by default. Use `view` to borrow a value or `shared T` to share ownership.
The compiler checks these rules before the program runs. Memory is released when ownership ends.

```ntsc
fun main() {
    var array[int] values = [1, 2, 3, 4]
    var int total = 0
    for (var v in values) {
        total = total + v * v
    }
    say("sum of squares: ${total}")
}
```

Explore [pattern matching](docs/guide/syntax-and-control-flow.md), [generics and traits](docs/reference/language.md),
[async functions](docs/guide/concurrency.md), and [C interop](examples/c_ffi/) in the guides and examples.

## Getting started

Build from source with [stable Rust](https://rustup.rs/). On Linux and macOS,
install LLVM 23 with `llvm-config` and a C toolchain, then run these commands.

```sh
git clone https://github.com/n1sc/ntsc.git
cd ntsc
cargo build --release
export PATH="$PWD/target/release:$PATH"
```

<details>
<summary><strong>Windows x64 setup</strong></summary>

Install Visual Studio C++ Build Tools with the Windows SDK. In x64 Developer
PowerShell, run the following commands.

```powershell
git clone https://github.com/n1sc/ntsc.git
Set-Location ntsc
.\scripts\build-windows.ps1
$env:Path = "$PWD\target\x86_64-pc-windows-msvc\release;$env:Path"
```

The script caches LLVM and places the required DLLs beside the executables.
Set `LLVM_SYS_231_PREFIX` to use an existing LLVM 23 installation.

</details>

<details>
<summary><strong>Installation options and release packages</strong></summary>

The commands above set `PATH` for the current terminal. On Linux and macOS
with `arq` installed, run `arq install` from the repository root to install
in `/usr/local/bin`, or `PREFIX=$HOME/.local arq install` for a per-user installation.

Check [Releases](https://github.com/n1sc/ntsc/releases) for published builds.
For the Linux package commands, replace `<version>` with the downloaded version.

| Platform | Install | Alternative |
| :--- | :--- | :--- |
| macOS | `brew install n1sc/ntsc/ntsc` | Open the `.dmg` and drag `ntsc.app` to Applications |
| Windows | Run the `.msi` installer | `scoop bucket add n1sc https://github.com/n1sc/scoop-ntsc` then `scoop install ntsc` |
| Debian / Ubuntu | `sudo apt install ./ntsc_<version>_amd64.deb` | Portable `.tar.gz` |
| Fedora / RHEL | `sudo dnf install ./ntsc-<version>-1.x86_64.rpm` | Portable `.tar.gz` |
| Arch Linux | `yay -S ntsc-bin` | `yay -S ntsc` to build from source |

The Windows installer and Scoop package include LLVM, the runtime, and a linker.
You can build ordinary Neutron projects without installing Rust or Visual Studio.
Rust adaptors and native C dependencies may require their own toolchains.

On Linux, the Debian and RPM packages use system LLVM 23. The portable archives
and prebuilt Arch package bundle LLVM. See the [packaging guide](.github/packaging/README.md)
for installation layouts and the Arch `PKGBUILD`.

</details>

### Your first project

In the same terminal, change to the directory where you keep your projects.

```sh
ntsc init hello
cd hello
ntsc run
```

The new project prints `Hello, World!`. Replace `src/main.nt` with the example above
and run `ntsc run` again to print `sum of squares: 30`. The project manifest,
`neutron.toml`, sets the entry point, executable name, and compiler version range.

## Benchmarks

[![Median runtime in milliseconds for six single-core workloads across Neutron, GCC, Clang, Go, and Rust](benchmarks/results.svg)](benchmarks/neutron-benchmarks.pdf)

The 192 × 192 matrix product took **3.43 ms** in Neutron, **3.24 ms** in Clang C,
and **4.26 ms** in Rust. Across the six kernels, Neutron took **1.08×** the
fastest time per workload (geometric mean).

The [December 14, 2026 GitHub Actions run](https://github.com/n1sc/ntsc/actions/runs/49235359278)
used an Intel Xeon 6975P-C on Linux. The runner checked every result and
interleaved release executables in randomized order on one logical CPU.
Each median covers seven runs after two warmups, including process startup,
computation, and cleanup. Compilation is excluded.

[Full report with concurrency and startup tests (PDF)](benchmarks/neutron-benchmarks.pdf) ·
[Reproduce the measurements](benchmarks/README.md) ·
[Compare the source code](benchmarks/hard/)

## Usage

| Command | What it does |
| :--- | :--- |
| `ntsc run` | Build and run the current project in debug mode |
| `ntsc build --release` | Write an optimized executable to `build/release/` |
| `ntsc test` | Run the project's `test` blocks |
| `ntsc watch` | Rebuild when a source file changes |
| `ntsc pkg install slug` | Install a package from the [registry](https://github.com/n1sc/registry) |
| `ntsc docs` | Browse the built-in documentation offline |
| `ntsc help build` | Show the options for a command |

[Incremental builds](docs/reference/cli.md#incremental-builds) reuse parsed
files and native objects. A `Fresh` line for the executable means the linker
was skipped. Use `ntsc clean` to remove the project's build artifacts.

The [package manager](docs/guide/packages.md) records dependencies in
`neutron.lock` and vendors them into `.ntsc/`. Packages such as `term` and
`yaml` use the same import syntax as standard library modules.

## Documentation

[Online documentation](https://ntsc.yasakei.dev/docs) ·
[Examples](examples/) · [Editor setup](extensions/README.md) · [Language server](docs/reference/lsp.md)

| Topic | Guides |
| :--- | :--- |
| Start here | [Getting started](docs/guide/getting-started.md) · [Your first program](docs/guide/your-first-program.md) · [Conventions](docs/guide/conventions.md) |
| Language | [Syntax and control flow](docs/guide/syntax-and-control-flow.md) · [Functions](docs/guide/functions.md) · [Classes](docs/guide/classes.md) · [Language reference](docs/reference/language.md) |
| Data | [Arrays and iterators](docs/guide/arrays-and-iterators.md) · [Tuples](docs/guide/tuples.md) · [Standard library](docs/reference/stdlib.md) |
| Memory | [Ownership](docs/guide/ownership.md) · [Shared values](docs/guide/shared-values.md) · [Unsafe code and pointers](docs/guide/unsafe-and-pointers.md) |
| Programs | [Modules](docs/guide/modules.md) · [Packages](docs/guide/packages.md) · [Error handling](docs/guide/error-handling.md) · [Testing](docs/guide/testing.md) |
| Concurrency | [Async functions, goroutines, and channels](docs/guide/concurrency.md) |
| Rust interop | [Rust adaptors](docs/guide/rust-adaptors.md) · [Generation rules](docs/reference/rust-autogen.md) · [Experimental features](docs/reference/experimental.md) |
| Compiler | [CLI reference](docs/reference/cli.md) · [Internals](docs/reference/internals.md) · [Build and test guide](docs/reference/contributing.md) |

## Contributing

[Open an issue](https://github.com/n1sc/ntsc/issues/new) to report a bug or discuss
a change. To submit a fix, create a branch, include a regression test, and open a
pull request. Run `arq list` to see the available tasks and `arq full` for
formatting, Clippy, and workspace tests.

<details>
<summary><strong>Project layout</strong></summary>

```
ntsc/
├── .github/                CI workflows (build/test, release packaging)
├── crates/                 The compiler, split into focused crates
│   ├── ntsc-ast            AST
│   ├── ntsc-lexer          Lexer
│   ├── ntsc-parser         Recursive-descent parser
│   ├── ntsc-typeck         Name resolution, type checking, linting, ownership
│   ├── ntsc-codegen        LLVM IR codegen and linking (inkwell / LLVM 23)
│   ├── ntsc-runtime        Runtime static library
│   ├── ntsc-build          neutron.toml parsing and module loading
│   ├── ntsc-cargo          Rust dependency fetching and generated adaptors
│   ├── ntsc-lsp            Language server
│   ├── ntsc-cli            The `ntsc` binary
│   └── ntsc-diag           Diagnostic rendering
├── benchmarks/             Benchmark sources, runner, and reports
└── docs/                   User guide and reference
```

</details>

## License

[Neutron Permissive License 1.1](LICENSE)

[ci-badge]: https://img.shields.io/github/actions/workflow/status/n1sc/ntsc/ci.yml?branch=main&label=CI&logo=github
[ci-link]: https://github.com/n1sc/ntsc/actions/workflows/ci.yml
[license-badge]: https://img.shields.io/badge/License-NPL--1.1-blue.svg
[rust-badge]: https://img.shields.io/badge/Rust-stable-orange.svg?logo=rust
[rust-link]: https://www.rust-lang.org
