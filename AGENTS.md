# Repository Guidelines

## Project Structure & Module Organization
RillSQL is a Rust database workbench. The GPUI application lives in `src-tauri/src/` (`app`, `connections`, `catalog`, `query`, `grid`, `structure` via `ddl`, `export`, `history` via `query`). `src-tauri/src/main.rs` starts `app::run()`. Icons and the cargo-packager metadata live under `src-tauri/`. Tests sit beside their features. `docker/` contains development databases and seed SQL. `docs/verification/` stores reports and screenshots. Treat `src-tauri/target/` as generated output.

## Build, Test, and Development Commands
Run commands from the repository root. The workspace manifest is `src-tauri/Cargo.toml`. The desktop crate owns GPUI, shortcuts and packaging. The four internal packages use existing source paths under `src-tauri/src` to keep source checks, fixtures and platform scripts working.

For a local edit, start with the affected package. For example, `cargo test --manifest-path src-tauri/Cargo.toml --locked -p rillsql-engine --lib query::` runs query tests without linking the desktop UI. On Windows, `pwsh -File scripts/test-local.ps1 -Scope engine -Filter query::` runs the same tests from a temporary copy so the linker can write the next build. The script isolates temporary files and reports compilation and execution time separately.

On a busy machine, add `-Jobs 2` to limit compilation for that invocation. Without `-Jobs`, Cargo uses its configured concurrency. Tests run with two threads by default. Add `-Threads 1` only when you want serial execution. A package's first isolated build may need to compile a different dependency feature set from the workspace. Subsequent runs with the same scope reuse it.

| Scope | Cargo package | Covers |
| --- | --- | --- |
| desktop | rillsql | Workbench, views, keybindings, updater and cross-layer tests |
| engine | rillsql-engine | Drivers, connections, queries, schema, grids, history and file workflows |
| transaction | rillsql-transaction | Transaction state machine and SQL dialect contracts |
| formats | rillsql-formats | CSV, JSON and XLSX codecs |
| i18n | rillsql-i18n | Localized text and locale handling |

For repeated desktop runs on Windows, use `pwsh -File scripts/test-local.ps1 -Scope desktop -OptimizeUi -Filter history_`. Omit the filter for the full desktop library suite. The first invocation recompiles the rendering dependencies at optimization level 2. Subsequent runs reuse them. The option leaves application code incremental and does not change the user’s Cargo configuration. Use the same option across runs to avoid building both dependency variants.

The unfiltered commands cover all default workspace members. Run the complete suite for changes across boundaries.

- `cargo run --manifest-path src-tauri/Cargo.toml --bin rillsql`: launch the GPUI desktop app. Requires Rust 1.90+.
- `cargo test --manifest-path src-tauri/Cargo.toml --locked`: run the Rust test suite.
- `cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets --locked`: lint the Rust crate.
- `cargo build --release --locked --manifest-path src-tauri/Cargo.toml --bin rillsql` then `cargo run --manifest-path src-tauri/Cargo.toml --bin rillsql-package --features packager --locked -- --formats nsis`: package with cargo-packager 0.11.8. Do not start the second command until the first exits; it must not call cargo while the target directory lock is held. Windows can produce NSIS. macOS app/DMG and Linux DEB/AppImage are configured, but a release is complete only when all four installers and the signed updater manifest exist.
- `docker compose -f docker/compose.yaml up -d`: start local PostgreSQL, MySQL, and MariaDB fixtures.
- `scripts/macos-install-app.sh [--dock]`: macOS only. Builds the release binary, assembles an ad-hoc signed `RillSQL.app` in `~/Applications` (override with `APP_DIR`), and with `--dock` pins it to the Dock. Use this for local launches from Launchpad, Spotlight, or the Dock. Release installers still come from `rillsql-package`.

## Coding Style & Naming Conventions
Match existing code: four-space indentation in Rust, snake_case functions and modules. Keep the crate free of a crate-level `allow` that would hide Clippy warnings. No dedicated frontend formatter is part of the product build.

## Testing Guidelines
Rust tests typically live in feature `tests.rs` modules. Add focused regression tests for behavior changes; no coverage threshold is configured. UI behavior is covered by the GPUI application and Rust tests. A release still needs native startup evidence on each platform.

## Privacy
Never commit the user's real data or identifiers anywhere in the repository: code, tests, fixtures, seed SQL, docs, verification reports, screenshots, commit messages, or release notes. This includes connection names, hosts, accounts and passwords; database, schema, table, column, procedure and Redis key names; table structures; and row data taken from the user's environments or from screenshots they share. When you reproduce a reported issue, rebuild it with generic names (for example `shop`, `orders`, `demo-uat`, `demo_user`) in the `docker/` fixtures. Capture native screenshots only against those generic fixtures. Before you commit, check every image and text file for leaked names. If private data has already landed in unpushed commits, rewrite those commits before pushing, so the data never reaches the remote.

## Commit & Pull Request Guidelines
Recent history commonly uses `feat:`, `fix:`, and `docs:` prefixes with short English or Chinese descriptions. Follow that pattern. PRs should describe the behavior change, link relevant issues, list validation performed, and include screenshots for visual changes. Identify whether evidence comes from Rust tests or the native application.

## CI
`.github/workflows/ci.yml` runs on pull requests and pushes to `main`: release-metadata checks, then Rust tests plus Clippy on Windows, macOS, and Linux. Main pushes also seed release-profile Rust dependency caches on cache misses. `.github/workflows/package-rust.yml` is a manual packaging check and does not publish.

## Release Process
Versions follow SemVer. `.github/workflows/release.yml` runs when a `v*` tag is pushed: it requires successful main CI for that exact commit, creates a draft release with notes generated from commit subjects, builds the Windows (NSIS), macOS ARM64 (DMG), and Linux (DEB, AppImage) installers with cargo-packager, verifies their exact version/architecture filenames and nonempty uploads, then publishes the draft. Every checkout and draft is bound to the verified commit SHA; publication checks the tag has not moved. Updater packages are signed with a dedicated RillSQL key and published with a complete `latest.json` after all platform builds finish. A missing platform installer blocks publication. Windows installers are not platform code-signed. See `.github/README.md` for cache and retry details.

1. On an up-to-date `main`, set the same version in both places; `node .github/scripts/release.mjs check` fails on any mismatch:
   - `src-tauri/Cargo.toml`
   - `src-tauri/Cargo.lock` (the `rillsql` package)
2. Validate locally: `cargo test --manifest-path src-tauri/Cargo.toml --locked`, `node --test .github/scripts/release.test.mjs`.
3. Commit as `chore: 发布 vX.Y.Z` on `main` and push it: `git push origin main`. GitHub only registers a workflow once it exists on the default branch; a tag pushed before that starts nothing and reports no error.
4. Wait for CI on `main` to pass: `gh run watch`. The release job depends on the same CI, so a failure here would stop the release anyway.
5. Create and push an annotated tag: `git tag -a vX.Y.Z -m "RillSQL vX.Y.Z"`, then `git push origin vX.Y.Z`. `release.mjs check vX.Y.Z` rejects a tag that does not match the version.
6. Follow the run with `gh run watch` and confirm the release with `gh release view vX.Y.Z`.

For infrastructure failures, rerun the failed jobs on the same tag and commit; the workflow resumes only a matching draft. If code must change, use a new patch version and tag. Do not move a pushed release tag or reuse a published version. A tag containing `-` (for example `v0.2.1-rc.1`) is published as a pre-release.
