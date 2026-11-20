# Fuzzing

[cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html) targets for the
code that parses bytes a guest controls. This crate has a workspace of its own,
so `cargo build --workspace` and CI don't build it. Nothing runs these in CI:
a useful run takes minutes to hours, and the targets pull in Cranelift.

| Target | What it feeds |
| --- | --- |
| `abi_decode` | Arbitrary headers and buffers to `pocket_abi::buffers::decode` as `Request`, `Reply` and `Vec<Request>`: the `pocket_v1` wire format. Whatever decodes must encode and decode again to the same value. |
| `wasi_preview1` | Arbitrary calls with arbitrary arguments and memory to every WASI preview1 import that `pocket-wasi` serves, from a generated guest module, on a sandbox with a few files. An import may return any errno but must not panic. |

## Running

You need a nightly toolchain and cargo-fuzz:

```sh
rustup toolchain install nightly
cargo install cargo-fuzz
```

From the repository root:

```sh
cargo +nightly fuzz run --fuzz-dir fuzz abi_decode
cargo +nightly fuzz run --fuzz-dir fuzz wasi_preview1 -- -max_total_time=300
```

Arguments after `--` go to libFuzzer. `-max_total_time=<seconds>` ends a run,
and `-jobs=4 -workers=4` runs in parallel. The first build of `wasi_preview1`
compiles Cranelift and takes several minutes.

Corpora and crashes go to `fuzz/corpus/<target>` and `fuzz/artifacts/<target>`,
which are not committed. A crash leaves a file in `artifacts`; replay it with:

```sh
cargo +nightly fuzz run --fuzz-dir fuzz wasi_preview1 fuzz/artifacts/wasi_preview1/crash-<hash>
```

`cargo +nightly fuzz tmin` shrinks it. To keep a crash as a regression test,
turn it into a unit test in the crate it found the bug in.

## Without nightly

The targets also build and run on stable, without coverage feedback, which
makes them blind fuzzers but is enough to check they still work:

```sh
cargo run --release --manifest-path fuzz/Cargo.toml --bin abi_decode -- -runs=100000
```

## Adding a target

Add a file to `fuzz/fuzz_targets/`, a `[[bin]]` entry for it to
`fuzz/Cargo.toml`, and a row to the table above.
