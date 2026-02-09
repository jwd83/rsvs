# rsvs

Rust port of the Python `pysvsim` core simulator for faster parsing/evaluation.

## What It Supports

- Module parsing: `module (...)` headers, `input/output`, `wire/logic/reg`
- Combinational logic: `assign`, bitwise/logical/arithmetic operators, literals
- Buses: bit select (`a[3]`), slices (`a[7:4]`), concatenation, replication
- Hierarchy: module instantiation with named port connections
- Sequential logic: `always_ff @(posedge/negedge ...)`, `if/else`, `case/default`
- Assignment semantics: blocking (`=`) and nonblocking (`<=`)
- Memory arrays: `reg/logic [W] mem [D]` reads/writes with ROM/RAM bindings
- Test JSON compatibility with the existing Python formats

## Usage

```bash
cargo run -- --file parts/and_gate.sv --test parts/and_gate.json
cargo run -- --file testing/memory_cpu_stub.sv --test testing/memory_cpu_stub.json
```

If `--test` is omitted, it auto-detects `<module>.json`, `<module>_test.json`, or `<module>_tests.json`.

## Quick Performance Snapshot

On `parts/adder_cs_64bit.sv` + `parts/adder_cs_64bit.json` in this workspace:

- Rust (`./target/debug/rsvs`): `real 3.83s`
- Python (`uv run pysvsim.py`): `real 87.01s`

These were single-run wall-clock timings in the same environment.

## Notes

- This port currently focuses on simulation + testing (not PNG truth table/waveform rendering).
- Output formatting is intentionally simple for CLI automation.
