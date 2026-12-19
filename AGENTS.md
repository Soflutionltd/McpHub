# macOS release builds

For a Mac build of McpHub, use `make build` (artifact only) or `make install` (local installation and daemon restart). Both use the same signing and notarization checks. Use the verified executable under Cargo's `<target-directory>/<macOS-target>/notarized/`. Never install or distribute the raw Cargo output. If Apple verification fails, keep the current installation intact.

Development checks such as `cargo test` and `cargo check` do not require notarization. Run `python3 -B scripts/test_build_macos.py` when changing the Mac build path.
