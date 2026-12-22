# Contributing to frame-rust

Contributions, bug reports, and rendering fixes are welcome.

## Development Setup

- **OS:** Windows 10 or Windows 11 (x64)
- **Toolchain:** Stable Rust (edition 2024) + MSVC Build Tools
- **Run checks:**

```powershell
cargo xtask ci
```

`cargo xtask ci` runs formatting (`cargo fmt --all -- --check`), strict Clippy (`--workspace --all-targets -- -D warnings`), and the full workspace test suite (`cargo test --workspace`). Pull requests should pass all three checks.

For Linux development, see [Linux setup](docs/linux.md).
On Linux, `cargo xtask ci` runs the same checks on the whole workspace using the committed lockfile (`--locked`).

## Pull Request Workflow

- **Fork and branch:** Fork this repository and open a dedicated feature branch (`fix/...` or `feat/...`) in your fork rather than committing directly to `main`.
- **Coordinate larger changes:** Comment on the relevant issue before starting substantial work so two people do not duplicate effort.
- **Stay up to date:** Rebase or merge the latest `main` and run `cargo xtask ci` before opening or updating a PR.
- **Allow maintainer edits:** Keep *"Allow edits by maintainers"* checked on your PR so small merge conflicts can be resolved cleanly.

## Important Rules

- **License (`GPL-3.0-only`):** `frame-rust` is licensed under the GNU General Public License v3.0 (`GPL-3.0-only`). By submitting a pull request, you agree that your contributions will be licensed under `GPL-3.0-only`.
- **Clean-room implementations only:** Write implementations independently from format notes and documentation rather than copying third-party code verbatim or disassembling/patching proprietary binaries.
- **No copyrighted assets:** Never commit Wallpaper Engine assets, default shaders, Workshop wallpapers, or proprietary SDK binaries to git. Keep local test fixtures inside gitignored directories.
- **Unsafe & Win32 hygiene:** Every `unsafe` block must include a `// SAFETY:` comment explaining its invariants (enforced by Clippy). Wrap Win32/COM handles in RAII types with `Drop`.
- **Keep PRs focused:** One fix or feature per PR makes review much faster. For visual or UI changes, include a before/after screenshot if possible.
