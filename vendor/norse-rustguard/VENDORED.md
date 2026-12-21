# Norse RustGuard (vendored copy)

A copy of the crate `norse-rustguard` from Norse RustGuard, another project of Norse Software. It is
built as an ordinary member of this workspace and has no dependencies.

* **Source:** Norse RustGuard, `crates/norse-rustguard`, version `0.0.1` (before `0.1.0-alpha`).
* **Checksum of the source files:** `7b4610963b73e2c67b63cbc2d45f71b888285bb0e2c90faabfbb1bc1810baffe`
* **Date:** 11 December 2026.
* **Licence:** `MIT OR Apache-2.0` (`LICENSE-MIT`, `LICENSE-APACHE`), compatible with GPL-3.0-or-later.

Everything in `src/` is included except `src/*_tests.rs`, which belong to the source repository. Its
`tests/`, `examples/`, `conformance/` and documentation are left out, and the optional integrations
(`tracing`, `log`, `clap`) are switched off. `Cargo.toml` was written again without the source's
workspace settings; the source code is otherwise unchanged.

The checksum is made like this:

```sh
cd vendor/norse-rustguard/src
find . -name '*.rs' ! -name '*_tests.rs' | sort | xargs sha256sum | sha256sum
```
