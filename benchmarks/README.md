# Benchmarks

The benchmark runner measures native kernels across Neutron, GCC, Clang, Go,
and Rust. The [full report](neutron-benchmarks.pdf) also compares Neutron and
Go on concurrent workloads, and Neutron and Rust on short process fixtures.

## Reproduce the results

Install GCC, Clang, Go, and stable Rust. From the repository root, run

```bash
python3 -m venv .venv
.venv/bin/python -m pip install -r benchmarks/requirements.txt
.venv/bin/python -B benchmarks/run.py --svg benchmarks/results.svg
```

With `arq` installed, the equivalent command uses the same virtual environment.

```bash
BENCH_FLAGS="--svg benchmarks/results.svg" arq benchmark
```

This updates the README chart and PDF together. The runner saves raw timings,
checksums, source hashes, compiler details, and separate memory and thread
diagnostics to `target/benchmarks/latest/results.json`. Quick checks write to
`target/benchmarks/smoke/` and leave both published reports intact.

## Other runs

```bash
.venv/bin/python -B benchmarks/run.py --suite concurrency --workers 4
.venv/bin/python -B benchmarks/run.py --suite native --suite legacy
.venv/bin/python -B benchmarks/run.py --render-only target/benchmarks/latest/results.json
python3 -B benchmarks/run.py --no-pdf  # standard-library-only measurements
BENCH_FLAGS="--quick --samples 3" arq benchmark
arq test_benchmarks
```

## Reading the numbers

The runner builds the current CLI once,
uses release binaries, validates full checksums and zero exit status on every run,
and takes seven randomized interleaved samples after two warmups. Native kernels and
legacy fixtures use one logical CPU. Concurrency tests use up to four logical
CPUs and a matching `GOMAXPROCS`. Times include startup, allocation, and cleanup.
Compilation is excluded.

Compilers can evaluate parts of the fixed-input legacy fixtures at compile time.
Read them as process timings. The spawn implementations send the same arithmetic
sum, and both HTTP implementations count the response body.

The [README chart](results.svg) highlights the fastest median in each row.
The final row divides each toolchain's time by that row's fastest time, then
takes the geometric mean of those ratios across all six workloads. The PDF
uses Neutron as the baseline in its separate relative performance chart.

`run.py` is the only benchmark script, including the PDF renderer.
`--iterations` aliases `--samples`. `arq benchmark_hard`, `arq benchmark_smoke`,
and the [README SVG](results.svg) remain available. Tests live in `tests/`.
