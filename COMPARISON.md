# Rust vs Blood: Overgit Engineering Comparison

This report compares the production Rust implementation of Overgit (`src/`) against a full-parity Blood implementation (`blood/src/`). Both binaries were verified against the same 380-test real-Git black-box integration suite, differential byte-for-byte replay, and official release performance harness.

## Environment & Reproducibility

- **Host:** macOS arm64 (`Darwin 27.2.0`, Apple M5 Pro, 15 cores, 24 GiB RAM)
- **Toolchains:** `rustc 1.92.0` / `cargo 1.92.0`, `blood 0.0.24` (`store vintage #e480e909`), `git 2.54.0`

```sh
# Rust verification & release build
mise run check
cargo gc build --release

# Blood verification & release build
(cd blood && blood check && blood lint && blood test && blood build)

# Shared black-box integration suite (380 real-Git tests) against Blood binary
OVERGIT_BIN="$PWD/blood/target/overgit" cargo gc test --tests

# Differential byte-for-byte replay & release performance harness
cargo gc test --test performance_equivalence -- --ignored
cargo gc test --release --test performance -- --ignored
```

## Parity & Correctness

| Verification Suite | Rust (`target/release/overgit`) | Blood (`blood/target/overgit`) | Notes |
| --- | --- | --- | --- |
| Native checks & unit tests | 422/422 passed (`mise run check`: `fmt`, `test`, `clippy`) | `ok: check`, 0 errors / 0 warnings, 86/86 passed | 28 pure Blood tests auto-cached by effect system; 58 effectful tests run |
| Shared real-Git integration suite | 380/380 passed (`100%`), 49.80s | 380/380 passed (`100%`), 50.79s | 0 failed, 0 timeouts, 0 process leaks via `OVERGIT_BIN` |
| Differential byte-for-byte replay (`tests/performance_equivalence.rs`) | Baseline | 9/9 valid tests identical | Exact match across worktree files, Git index, refs, modes, excludes, stdout/stderr, porcelain JSON; 10th ignored test (`late_fsmonitor_observations`) fails identically on Rust-vs-Rust |
| Release performance harness (`tests/performance.rs`) | 5/5 passed | 5/5 passed | Git process counts: `apply_git_processes` 15 vs 15, `doctor` 13 vs 13, `detach` 20 vs 20, `attach` 24 vs 25, `filter_floor` 4 vs 4 smudge filters |

## Codebase Size & Dependencies

| Metric | Rust (`src/`) | Blood (`blood/src/`) | Ratio / Delta |
| --- | --- | --- | --- |
| Source files | 18 (`src/*.rs`, `src/doctor/*.rs`) | 21 (`blood/src/*.blood`) | +3 files |
| Total LOC | 16,822 | 34,586 | 2.06x |
| Production LOC | 15,054 | 31,061 (incl. 877-LOC generated Unicode tables) | 2.06x (2.01x hand-written) |
| Inline test LOC | 1,768 | 3,525 | 1.99x |
| Direct runtime dependencies | 9 (`anyhow`, `base64`, `clap`, `once_cell`, `serde`, `serde_json`, `sha2`, `tempfile`, `unicode-normalization`) | 0 | -9 |
| Dev / transitive crates (`Cargo.lock`) | 2 dev / 57 external total | 0 / 0 | -57 |
| Low-level / capability surface | `unsafe_code = "forbid"` + `std::os::unix::*` | 0 FFI; declared caps `[.Fs, .Process, .Env, .Stdio, .Clock, .Tty, .Random]` | Explicit effect boundary |

### Why Blood Is ~2.06x LOC

The extra ~17.8k LOC in Blood is mostly ecosystem substitution rather than core Git logic:

1. **CLI parsing & help (`cli.blood`, 3,169 LOC):** Hand-rolled lossless CLI parser and exact `clap`-compatible `--help` formatting instead of `clap` derive macros.
2. **Strict JSON codecs:** Manual serializers/deserializers enforcing sorted keys, `deny_unknown_fields`, and duplicate-key rejection instead of `serde` / `serde_json` derives.
3. **Unicode normalization (`unicode.blood`, 1,216 LOC):** Pure-Blood NFC/NFD implementation including 877 lines of generated Unicode 17.0.0 tables instead of `unicode-normalization`.
4. **Explicit resource & state plumbing:** Manual linear-value consumption and explicit mutability threading in place of Rust's implicit RAII `Drop` and `OnceCell`.

<details>
<summary>Exact per-module LOC breakdown (18 Rust files / 16,822 LOC vs 21 Blood files / 34,586 LOC)</summary>

| Module | Rust LOC | Blood LOC | Ratio |
| --- | ---: | ---: | ---: |
| `repo` | 2,571 | 4,403 | 1.71x |
| `pull` | 1,969 | 3,746 | 1.90x |
| `doctor` | 1,617 | 2,250 | 1.39x |
| `ops` | 1,370 | 2,088 | 1.52x |
| `sync` | 1,103 | 2,590 | 2.35x |
| `format` | 1,053 | 1,129 | 1.07x |
| `bootstrap` | 972 | 1,598 | 1.64x |
| `worktree` | 949 | 1,027 | 1.08x |
| `inspection` | 866 | 1,757 | 2.03x |
| `commit` | 668 | 1,035 | 1.55x |
| `model` | 604 | 1,214 | 2.01x |
| `inspect` | 590 | 1,248 | 2.12x |
| `mutation` | 587 | 1,267 | 2.16x |
| `base` | 529 | 1,472 | 2.78x |
| `main` | 505 | 306 | 0.61x |
| `git` | 331 | 793 | 2.40x |
| `update` | 323 | 923 | 2.86x |
| `doctor/findings` (`doctor_findings`) | 215 | 575 | 2.67x |
| `cli` *(replaces `clap` derive)* | — | 3,169 | — |
| `unicode` *(incl. 877-LOC Unicode 17.0.0 tables)* | — | 1,216 | — |
| `sys` *(OS/process/lock helpers)* | — | 780 | — |
| **Total** | **16,822** | **34,586** | **2.06x** |

</details>

## Binary Size (macOS arm64)

| Artifact | Size | Dynamic Libraries | vs Stripped Rust |
| --- | --- | --- | --- |
| Rust release (unstripped) | 3.44 MiB (3,606,304 B) | `libiconv.2.dylib`, `libSystem.B.dylib` | +18% |
| Rust release (stripped) | 2.92 MiB | `libiconv.2.dylib`, `libSystem.B.dylib` | baseline |
| Blood default release (pre-stripped) | 2.74 MiB (2,874,244 B) | `libSystem.B.dylib` | **-6%** (-20% vs unstripped) |
| Blood `--opt s --lto thin` (pre-stripped) | 1.95 MiB | `libSystem.B.dylib` | **-33%** |

## Compile & Dev-Loop Speed

| Operation | Rust (`cargo`) | Blood (`blood`) | Blood Speedup |
| --- | --- | --- | --- |
| Cold clean `check` | 3.64 s | 0.75 s | **4.9x faster** |
| Warm no-op `check` | 44.3 ms | 4.6 ms | **9.6x faster** |
| Incremental 1-line `check` | 317–336 ms | 18–34 ms | **10–18x faster** |
| Cold clean release `build` | 7.60 s | 1.12–1.37 s (`--opt s --lto thin`: 3.59 s) | **5.5–6.8x faster** |
| Release rebuild (1-line comment edit) | 4.25 s | 52 ms | **81.8x faster** (content-addressed IR) |
| Release rebuild (1-line code edit) | 4.24–4.37 s | 0.68–1.17 s | **3.7–6.4x faster** |
| Unit tests (warm) | 0.51 s (38 tests) | 6.08 s (86 tests: 28 cached, 58 real-Git effectful) | — (different test scope) |

## Runtime Benchmarks

Speed ratios below are `Rust latency / Blood latency` (`1.00x` = parity, `>1.00x` = Blood faster, `<1.00x` = Rust faster).

### Release Performance Suite (`tests/performance.rs`, `owned=256, unowned=2048`)

| Scenario | Blood Speed vs Rust | Scenario | Blood Speed vs Rust |
| --- | --- | --- | --- |
| `base --version` | **1.03x** | `doctor` | 0.92x |
| `base piped input` | 0.99x | `status` | 0.88x |
| `detach` | 0.98x | `which` | 0.86x |
| `attach` | 0.98x | `submodule_queries` | 0.85x |
| `filter_floor` | 0.95x | `list` | 0.82x |
| `add one` | 0.94x | `sync preview` | 0.77x |
| `attach clean` | 0.94x | | |

### Smoke Latencies

| Command | Blood Speed vs Rust | Rust vs Blood Latency |
| --- | --- | --- |
| `--help` | **1.05x** | 2.30 ms vs 2.20 ms |
| `--version` | **1.03x** | 2.43 ms vs 2.37 ms |
| `doctor` | 0.97x | 80.6 ms vs 83.3 ms |
| `list` | 0.96x | — |
| `init` | 0.96x | — |
| `which` | 0.95x | — |
| `status --porcelain` | 0.87x | 96.1 ms vs 111.1 ms |
| `status` | 0.84x | 96.4 ms vs 114.2 ms |

Startup and subprocess-bound Git commands (`--help`, `--version`, `base`, `detach`, `attach`, `add`, `doctor`, `filter_floor`) land within ~5–8% of parity (with Blood edging ahead on cold CLI startup). CPU-heavy parsing, path matching, and allocation (`status`, `which`, `list`, `sync preview`) favor Rust by ~12–23%.

## Language, Safety & Architecture Trade-Offs

### Where Blood Shines

- **Compile-time capability & effect tracking:** `needs` clauses and the package capability manifest explicitly bound filesystem, process, environment, clock, stdio, TTY, and randomness access—and let `blood test` safely auto-cache 28/86 pure tests.
- **Static leak-freedom via `linear struct`:** Handles such as `ReadCache`, `BlobStream`, `OverlayReader`, `RefTransaction`, `FileLock`, `GitIndexLock`, and `IoChild` must be explicitly consumed before scope exit, delivering 0 resource/process leaks across 380 integration tests without implicit RAII `Drop`.
- **Simpler ownership & process I/O:** Zero lifetime parameters across 34.6k LOC, and Blood's built-in `IoChild` non-blocking poll loop replaces Rust's scoped-thread pipe-draining boilerplate.
- **Zero-dependency batteries-included toolchain:** Zero FFI, zero external packages, single `libSystem.B.dylib` link dependency, smaller binaries, and 5x–82x faster compile/incremental turnaround.

### Where Rust Shines

- **Conciseness & ecosystem leverage:** Mature proc-macro derives (`clap`, `serde`) and crates (`unicode-normalization`, `tempfile`, `anyhow`) cut codebase size roughly in half.
- **Production maturity & audited cryptography:** Stable toolchain and audited `sha2` vs Blood pre-alpha `0.0.24` (pre-1.0 stability guarantees, unaudited `std.crypto`, no `std.unicode` NFC/NFD).
- **OS integration & ergonomics:** `std::os::unix::process::CommandExt::exec` lets `overgit base` replace the process via `execvp`, whereas Blood currently lacks pure `execvp` and must wait on a child process; RAII `Drop` and `OnceCell` also cut cleanup boilerplate.
- **CPU-side throughput:** Rust's LLVM-optimized collections and parsing stay ~5–23% faster on heavy inspection/sync paths.

## Verdict

- **Pick Rust** for shipping and maintaining Overgit in production today: half the code to maintain, audited crypto, true `execvp` passthrough, mature stability guarantees, and faster CPU-bound inspection (`list`, `which`, `sync preview`).
- **Pick Blood** when fast edit-check-build loops, zero-dependency/zero-FFI builds, smaller binaries, compile-time capability isolation, and static linear resource safety outweigh pre-alpha toolchain risk and manual stdlib/codec code.
