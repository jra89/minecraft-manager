# AGENTS.md

Rules for anyone (human or AI) changing this repository. `README.md` covers
what the app does and how to build, package and troubleshoot it.

## Layout

| Path            | Contents                                                        |
| --------------- | --------------------------------------------------------------- |
| `src/core/`     | Installs, launcher, Java, server process, backups. No UI code   |
| `src/mods/`     | Modrinth and CurseForge clients, link parsing, unified catalog  |
| `src/model/`    | Persisted data: settings and installation manifests             |
| `src/llm/`      | Chat client and the actions the model can call                  |
| `src/ui/`       | egui screens                                                    |
| `src/app.rs`    | App state and the frame loop                                    |
| `src/theme.rs`  | Shared colors, fonts and widgets                                |
| `src/errors.rs` | Maps raw errors to friendly messages                            |
| `build.sh`      | Builds and packages Windows and Linux, offers a release         |
| `installer/`    | Windows (NSIS) and Linux installers                             |
| `tests/`        | Integration tests, recorded API fixtures, `*_live.rs`           |

`core`, `mods`, `model` and `llm` must not depend on `ui` or `app`.

## Workflow

1. Read the code you are changing and its callers first.
2. Make one focused change. Leave unrelated refactors for later.
3. Add or update tests with the change.
4. Run the quality gates below.
5. Update `README.md` when user-visible behavior changes.
6. Raise the version (see Versions and releases).
7. Leave the result uncommitted and report what changed. The owner reviews,
   commits and pushes.

## Quality gates

All three must pass before a change is handed over:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Fix the cause of a failure. Do not delete or `#[ignore]` a test, or add
`#[allow(...)]`, just to get a pass. If a failure was there before your
change, say so and keep its fix separate.

## Code standard

- Follow `rustfmt` and the style of the surrounding code.
- Keep functions small and named for what they do. Prefer early returns to
  deep nesting.
- Use typed errors (`thiserror`) in library modules. No `unwrap()` outside
  tests; use `expect("why this cannot fail")` only for real invariants.
- Never swallow an error: return it, or log it with `tracing` and show it to
  the user.
- Never block the UI thread. Network and disk work goes on the tokio runtime
  and reports back through channels.
- Replace files the app owns atomically (temporary file, then rename).
- Comments explain why, not what. Public items get a short doc comment.
- Add a dependency only when the standard library and existing crates do not
  reasonably cover the need.

### No duplication

- Search for an existing helper before writing a new one.
- Move logic needed in two places into the module that owns the concept.
- Share UI through `src/theme.rs` or a reusable panel such as
  `src/ui/modbrowser.rs`; do not copy screens.
- Keep constants, URLs and version rules in one place.
- Do not force unrelated code into one abstraction because it looks alike.

### No dead code

- Never commit commented-out code. Git keeps the history.
- Delete unused functions, imports, files and debug output.
- No `TODO` without a concrete description of what is missing.

## Tests

- Every feature needs unit tests for normal use, edge cases and failures.
- Every bug fix needs a regression test that fails without the fix.
- Unit tests live in a `#[cfg(test)] mod tests` block in the same file.
- `cargo test` stays offline and deterministic: use the fixtures in
  `tests/fixtures/`, fake sources or a local mock server.
- Tests that need the network go in `tests/*_live.rs` with `#[ignore]`.
- Use temporary directories. Never touch the real `MCManager` data folder.
- Wait for a condition with a deadline, not a fixed sleep.

## Versions and releases

- Every feature, fix or other change to the app raises `version` in
  `Cargo.toml`, once per handed-over change: the minor number for a feature
  (`0.2.0` to `0.3.0`), the patch number for anything else (`0.2.0` to
  `0.2.1`). Run `cargo build` so `Cargo.lock` follows.
- `Cargo.toml` is the only place that holds the version. It must stay
  `MAJOR.MINOR.PATCH`: the installer and the updater compare it.
- The updater finds release files by name. Change the names in `build.sh` and
  `src/core/app_update.rs` together, and keep the old names working for
  copies that are already installed.
- `./build.sh` offers to publish a new version as a GitHub release. Only the
  owner answers that question. AI agents run it with `--no-release`.

## Git

The owner does everything that changes the repository or GitHub.

- AI agents never commit, push, tag, stage, switch branches, rewrite history,
  open pull requests or publish releases, even when a feature is finished.
  Reading (`git status`, `git diff`, `git log`) is fine.
- Suggest a commit message when handing over: an imperative subject of at most
  72 characters, for example `Rebuild wizard catalog when the API key changes`,
  with the why in the body.
- One logical change per commit, with its tests, docs and version.
- Build output (`target/`, `dist/`), `.tools/`, `.venv/`, caches and local data
  never belong in a commit.

## Security

- Never commit, log or print API keys, including the CurseForge key.
- Treat downloads, archives and API responses as untrusted: verify hashes
  when available and reject paths that escape the target folder.
