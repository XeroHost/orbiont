# Tauri updater dependency patch

This directory contains the Rust updater package from
[`modrinth/plugins-workspace@0d30f2aa28ec668ce187d527da1c475da3c01cbc`](https://github.com/modrinth/plugins-workspace/tree/0d30f2aa28ec668ce187d527da1c475da3c01cbc/plugins/updater),
version 2.10.1. Its existing `restart_after_install(false)` support is required
by Orbiont. The Rust sources, build script, global API script, permissions and
original Apache-2.0/MIT license files are preserved byte for byte.

The only functional change is the Windows ZIP dependency, from `4` to `9.0.5`.
This addresses RUSTSEC-2026-0367, RUSTSEC-2026-0368 and RUSTSEC-2026-0369 without
changing Tauri or the updater's restart and signature verification behavior.
ZIP 9 requires Rust 1.88, within Orbiont's existing Rust 1.90 minimum.

The standalone Cargo manifest expands inherited metadata and dependencies
using their exact declarations from the original workspace. Its Rust version
is raised to 1.88 to reflect ZIP's requirement. The package is excluded from
Orbiont workspace membership so that it does not inherit unrelated defaults.
A local rustfmt configuration preserves upstream's Rust 2021 formatting.
JavaScript development files, example applications, tests, artwork and package
management files are not needed to compile the Rust plugin and are omitted.

No dependency advisory exceptions are added. Remove this local package when
a compatible upstream updater release includes the patched ZIP dependency
and the required restart behavior.
