# Maintenance (SessKit maintainers)

## Rust release

Build the standalone CLI from an exact immutable source commit. The CLI and
core versions live in their `Cargo.toml` files and in `Cargo.lock`; the
`sesskit-stats` crate has an independent version. Use a release tag whose
version matches `sesskit --version` on the built executable.

The [Rust build workflow](../.github/workflows/rust-release.yml) runs locked
workspace lint/tests and a binary smoke test on macOS and glibc Linux, both
ARM64 and x86-64. Run it on the intended source before publication. The
artifact is `sesskit-<target>.tar.gz`, with a `source-commit.txt` and a
`SHA256SUMS` for each target. Download the workflow artifacts, verify their
source identity and recorded digests, then build a combined digest manifest
over only the four `.tar.gz` archives. Upload the verified archives,
manifest, and common source commit without rebuilding. Older run artifacts
record a `dist/` prefix in their digest manifest; verify the original digest
against the downloaded archive basename. The release manifest always uses
basenames and must work in the download directory.

For single-platform local verification independent of CI:

```bash
cargo build --release --locked -p sesskit-cli
./target/release/sesskit --version
./target/release/sesskit describe
```

Repeat verification on a fresh installation from the actual GitHub download.
Keep the native release an opt-in prerelease until the compatibility gate in
[the migration design](RUST_CORE_MIGRATION_DESIGN.md#consumer-cutover-gates)
passes. In particular, do not change the GitHub `latest` pointer while the
published Python upgrader needs a compatible wheel.

## Python source archive

The last Python source is frozen at [tag v0.3.19](https://github.com/x0c/sesskit/tree/v0.3.19).
The corresponding [release](https://github.com/x0c/sesskit/releases/tag/v0.3.19)
retains the wheels, Python source distribution, and their checksums. Use that
immutable tag/release for Python API consumers and differential verification.
Do not copy the retired implementation back into the active Rust tree or
replace pinned wheels with an executable without consumer acceptance.
