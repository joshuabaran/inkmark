# Contributing to inkmark

inkmark is a fast, local Markdown editor for Linux and Wayland. Plain `.md` files on disk are the only source of truth, with no accounts, sync, or plugins.

## Reporting bugs

Run `inkmark --bug-report` in a terminal, review the output, and redact any private file names or paths before pasting it into the [bug report form](https://github.com/joshuabaran/inkmark/issues/new?template=bug_report.yml). Include exact steps to reproduce the issue and a minimal Markdown sample when one applies.

Do not report security vulnerabilities in public issues. Follow [SECURITY.md](SECURITY.md) instead.

## Development setup

You need the following tools to build and test inkmark locally:

- Rust stable with the `rustfmt` and `clippy` components (`rustup component add rustfmt clippy`).
- Linux with a Wayland compositor or X11 and a Vulkan driver. On machines without working Vulkan, build with `--features glow` and run with `INKMARK_RENDERER=glow` to use OpenGL.
- `fonts-dejavu-core` and `fonts-noto-core`, or your distribution's DejaVu and Noto font packages, so layout tests shape text against the same fonts that CI uses.

## Workspace layout

The Cargo workspace contains nine crates under `crates/`:

| Crate | Purpose |
|---|---|
| `inkmark` | Desktop binary, CLI flags, config and theme loading, window lifecycle, and session state |
| `inkmark-buffer` | Rope text buffer, edits, undo history, and atomic file I/O |
| `inkmark-export` | Standalone HTML export, HTML fragment copy, and paginated PDF export |
| `inkmark-files` | Folder tree, file listing, and filesystem watching |
| `inkmark-minimap` | Per-pane minimap sampling and painting |
| `inkmark-parse` | `pulldown-cmark` parser seam, block tree, and source map |
| `inkmark-text` | `cosmic-text` layout and glyph atlas |
| `inkmark-view` | Code pane, live pane, key bindings, and folder sidebar |
| `inkmark-bench` | Benchmark fixture generator and report writer |

## Checks before opening a pull request

Run the same checks that `.github/workflows/ci.yml` runs:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p inkmark --features glow --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
cargo test --workspace --locked
```

When you change performance-sensitive code, also run `scripts/bench.sh quick` or compare against the baseline in [docs/perf/FINDINGS.md](docs/perf/FINDINGS.md).

## Pull requests

- Target the `master` branch.
- Keep each pull request focused on one change.
- Add or update tests for any behavior change. If you change default key bindings, update the shortcut table in [README.md](README.md) so the `inkmark-view` table test passes.
- All contributions are dual-licensed under [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at the user's option.
