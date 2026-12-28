---
name: rust-guidelines
description: >-
  Load once BEFORE proposing non-trivial Rust architecture, editing .rs or Cargo.toml files,
  migrating to Rust 2024, or reviewing Rust code; reload once more after context compaction.
  Enforces idiomatic, concise Rust and crate reuse over hand-rolling, and consults canonical
  open-source Rust guidelines, patterns, Rust 2024 Edition changes, the Rustonomicon, and the
  Rust Book via a local SQLite FTS5 CLI (`rust-docs`) and `TOC.md`.
---

# Canonical Rust Guidelines Corpus

Use the local `rust-docs` CLI, [TOC.md](./references/TOC.md), and the idiomaticity & crate-reuse guidance below to ground non-trivial Rust design, implementation, and review rather than relying on memory alone.

## Required Workflow

Skip only for trivial, mechanical edits (typos, comment wording, formatting-only diffs). For all other Rust work:

1. **Scan `TOC.md` once per session (and again after context compaction):**
   Read [TOC.md](./references/TOC.md) (~300 lines) before the first `.rs`/`Cargo.toml` edit or design proposal to catch "unknown unknowns."
2. **Reuse & dependency check before designing or coding:**
   Before implementing non-trivial infrastructure, check in order: (a) `std`, (b) crates and optional features **already in `Cargo.toml`** (e.g., `clap` `env` feature, `serde` attributes, `tempfile` in `dev-dependencies`, `tokio`/`tokio-util`), and (c) the **Prefer Widely Used Crates** table below. Add a well-maintained crate when it replaces non-trivial or error-prone custom code; keep custom code only when it is ~10–20 lines of straightforward `std` or when a public library crate shouldn't expose a dependency (`C-STABLE`, `M-DONT-LEAK-TYPES`).
3. **Batch-fetch relevant guidelines before writing code:**
   Use the lookup table below (or `rust-docs search`) to pull the exact guidelines for the surfaces you are designing or modifying in a single shell command.
4. **Self-audit the diff before committing/pushing:**
   Read back the actual diff/files (do not audit from memory) and check three things before reporting done, committing, or pushing:
   - **Reinvented wheels:** Can any custom parser, encoder, env/CLI loader, temp-file/locking helper, or OS/daemon plumbing be replaced by `std`, an existing dependency feature, or a widely used crate?
   - **Concision & idiomaticity:** Can manual `Display`/`FromStr`/`From`/`Default` glue become derives/attributes? Can nested `match`/`if let` pyramids flatten with `?`, `let ... else`, Rust 2024 `let` chains, or combinators? Are there speculative traits, premature builders, or library-grade ceremony inside private app code that should be simplified?
   - **API, repo conventions & soundness checks:** Review public APIs (`C-DEBUG`, `C-CUSTOM-TYPE` — avoid adjacent or opaque `bool` args/returns), constructors, error types (log `anyhow` chains with `{err:#}` rather than `%err`), lint suppressions (refactor away before reaching for `#[expect]`), dependency macros/helpers (e.g., `delegate_noop!`), clones, `async` boundaries, and sibling repo `Cargo.toml` lints (`pedantic`/`nursery`) and `[profile.release]` on new crates. Run deterministic verification (`cargo fmt --check`, `cargo clippy --all-targets`, `cargo test`). In implementation/PR/review summaries, briefly list the materially applied guideline IDs and `rust-docs` checks run (never add guideline-audit tables to source docs, per `M-NO-META-DESIGN-DOCUMENTATION`).

> **Why Clippy is not enough:** Even `clippy::pedantic` + `clippy::nursery` with `--deny warnings` will pass code that reinvents `sd-notify`/`tempfile`/`clap` env parsing, over-abstracts internal code with `dyn Trait` or unnecessary builders (`M-DI-HIERARCHY`, `M-RUST-SHAPED`), leaks `Arc<T>` wrappers in public APIs (`M-AVOID-WRAPPERS`), uses `type Err = ()` (`C-GOOD-ERR`), omits `Debug` (`C-DEBUG`), passes `bool`/positional-argument soup (`C-CUSTOM-TYPE`), takes `&Path` instead of `impl AsRef<Path>` (`M-IMPL-ASREF`), uses `#[allow]` instead of `#[expect]` (`M-LINT-OVERRIDE-EXPECT`), or clones collections unnecessarily (`patterns/anti_patterns/borrow_clone`).

## Concision, Idiomaticity & Scope

- **Distinguish application binaries from public libraries:**
  - *New / application binaries (`publish = false`):* Optimize for clarity and minimal code. Default to `anyhow` (`M-APP-ERROR`) with `.context()`/`.with_context()` instead of hand-rolling `Io { context, source }` / `Json { context, source }` wrapper variants. Use small, focused `thiserror` enums only at boundaries where callers branch on specific variants or return structured client-facing errors. Avoid builders, `#[non_exhaustive]`, and heavy newtype trait suites on private/internal structs unless they prevent real bugs.
  - *Public libraries & existing crates:* Use `thiserror` and apply `api-guidelines` (`C-*`) and `ms-guidelines` library UX rules fully on public library APIs, keeping public dependencies minimal and stable (`C-STABLE`, `M-DONT-LEAK-TYPES`). For small edits to an existing crate, match its established error strategy unless refactoring deliberately.
- **Prefer declarative Rust over manual boilerplate:** Reach for `#[derive(...)]` and attributes (`serde` `default`/`rename_all`/`flatten`/`tag`/`try_from`, `clap` `derive` + `env`, `thiserror`, `strum`, `derive_more`) before hand-writing `Display`, `FromStr`, `From`, `Default`, or field-by-field parsing.
- **Prefer flat, idiomatic control flow:** Use `?`, `let ... else`, Rust 2024 `let` chains (`edition-2024/let-chains`), and `std` `Option`/`Result`/iterator combinators (`map`, `and_then`, `filter_map`, `transpose`, `ok_or_else`, `.extend(option)`) over deeply nested `match`/`if let` or manual index/accumulator loops whenever clearer.
- **Avoid speculative abstractions:** Concrete types over generics, generics over `dyn Trait` (`M-DI-HIERARCHY`); free functions over class-like associated functions (`M-REGULAR-FN`); short names free of `*Manager`/`*Service`/`*Factory` (`M-SHORT-NAMES`, `M-WEASEL-WORDS`); macros only as a last resort (`M-MACRO-LAST-RESORT`).

## Prefer Widely Used Crates Over Hand-Rolling

Before writing custom infrastructure, check `std` and existing `Cargo.toml` deps/features first, then reach for mature, widely adopted crates:

| Need | Prefer established crate(s) / features | Avoid hand-rolling |
|---|---|---|
| CLI flags & env-var config | `clap` (`derive`, `env`), `figment` / `envy` | Custom `std::env::var` parsers & usage text |
| Error types & propagation | `anyhow` (apps, `M-APP-ERROR`), `thiserror` (variant branching / libs) | Manual `Display`/`Error`/`From` or `Io { context, source }` wrappers |
| Serialization & transforms | `serde` (`default`, `rename_all`, `flatten`, `tag`), `serde_json`, `toml`, `serde_with` | Manual JSON/TOML/string field parsers |
| Enum strings, derives & flags | `strum`, `derive_more`, `bitflags` (`C-BITFLAG`) | Repetitive `Display`/`FromStr`/bitmask boilerplate |
| Temp files & atomic writes | `tempfile` (`NamedTempFile::persist`, `TempDir`) | `AtomicU64` temp naming + manual rename/cleanup |
| Date, time & durations | `jiff` or `chrono` (match crate), `humantime` | Custom RFC3339 / ISO-8601 / calendar math |
| URLs, encoding & escaping | `url`, `percent-encoding`, `base64`, `hex`, `shlex`, `strip-ansi-escapes` | Ad-hoc encoding/escaping/shell-quoting loops |
| Regex, globs & grammars | `regex`, `globset`, `winnow` / `nom` (non-trivial parsers) | Fragile index-slicing / nested `split` state machines |
| HTTP, WebSockets & templates | `reqwest` (async), `ureq` (sync), `axum`, `tokio-tungstenite`, `askama` | Raw HTTP framing or string-concat HTML |
| Async coordination & retries | `tokio-util` (`CancellationToken`, `TaskTracker`, `codec`), `futures-util`, `backon` | Ad-hoc `watch<bool>` shutdown or backoff loops |
| Systemd, OS & safe Unix calls | `sd-notify`, `rustix`, `dirs` / `etcetera`, `notify` (fs watch) | Raw `NOTIFY_SOCKET` datagrams or `unsafe` `libc` FFI |
| Logging & diagnostics | `tracing`, `tracing-subscriber` (`M-LOG-NOT-PRINT`, `M-LOG-STRUCTURED`) | `eprintln!` / custom timestamped log formatters |
| Multi-step iterator helpers | `std` iterators first; `itertools` when combinators shine | Manual loops for grouping, dedup, join, chunking |

*Dependency hygiene:* Prefer `default-features = false` with explicit features when practical, stay consistent with the crate's existing async/TLS stack (e.g., `rustls` + `ring`), skip adding a crate for ~10–20 lines of trivial `std` code, and keep `Cargo.lock`/Nix packaging in sync when adding dependencies.

## Task → Guideline Lookup Table

| If your change touches… | Fetch with `rust-docs get` / `search` |
|---|---|
| Idiomaticity, simplicity, naming & avoiding over-engineering | `M-RUST-SHAPED` `M-DI-HIERARCHY` `M-SIMPLE-ABSTRACTIONS` `M-REGULAR-FN` `M-SHORT-NAMES` `M-WEASEL-WORDS` `M-MACRO-LAST-RESORT` |
| Concise control flow & `std` idioms | `edition-2024/let-chains` `patterns/idioms/default` `patterns/idioms/option-iter` `patterns/idioms/temporary-mutability` `patterns/idioms/concat-format` |
| Shared state, DB handles, service/client structs | `M-SERVICES-CLONE` `M-AVOID-WRAPPERS` `C-SEND-SYNC` `M-TYPES-SEND` |
| Constructors with >3–4 params or optional config | `M-INIT-BUILDER` `M-BUILD-RESULT` `C-BUILDER` `C-CTOR` |
| Boolean flags, bitflags, magic numbers, or positional args | `C-CUSTOM-TYPE` `C-BITFLAG` `C-NEWTYPE` `M-STRONG-TYPES` `M-STRONG-TYPES-GUARD` |
| Error types, `FromStr`, or fallible boundaries | `C-GOOD-ERR` `M-APP-ERROR` `M-ERRORS-CANONICAL-STRUCTS` `M-FROM-ERROR` |
| Dependencies, crate boundaries & docs hygiene | `C-STABLE` `M-DONT-LEAK-TYPES` `M-NO-META-DESIGN-DOCUMENTATION` |
| Public types, traits, and standard derives | `C-DEBUG` `C-COMMON-TRAITS` `C-CONV-TRAITS` `C-STRUCT-PRIVATE` |
| Path, string, or slice parameters | `M-IMPL-ASREF` `C-GENERIC` `patterns/idioms/coercion-arguments` |
| Ownership, borrowing, or `.clone()` workarounds | `patterns/anti_patterns/borrow_clone` `patterns/idioms/mem-replace` `patterns/patterns/structural/compose-structs` |
| `async` / Tokio actors, `Drop`, panics, shutdown | `M-ASYNC-FN` `M-ASYNC-STACK-SIZE` `C-DTOR-FAIL` `C-DTOR-BLOCK` `M-PANIC-CONTINUATION` |
| Lint suppressions (`#[allow]` vs `#[expect]`) | `M-LINT-OVERRIDE-EXPECT` `patterns/anti_patterns/deny-warnings` |
| Rust 2024 Edition syntax or migrations | `rust-docs toc edition-2024` or `rust-docs search "<topic>" --source edition-2024` |
| `unsafe`, atomics, FFI, or soundness invariants | `M-UNSAFE` `M-UNSOUND` and `rust-docs search "<topic>" --source nomicon` |

## Precedence

1. **Repository conventions & `Cargo.toml` lints** — always match the existing crate's style, MSRV, edition, and error strategy first.
2. **Official Rust API Guidelines (`api-guidelines`) & Rust 2024 Edition Guide (`edition-2024`)** — baseline conventions for public APIs and current language semantics.
3. **Microsoft Pragmatic Rust Guidelines (`ms-guidelines`) & Rust Design Patterns (`patterns`)** — strong engineering guidance; apply opinionated enterprise/Azure items pragmatically rather than dogmatically.
4. **The Rustonomicon (`nomicon`)** — authoritative reference for `unsafe` invariants and soundness.
5. **The Rust Programming Language (`book`)** — down-weighted reference for core fundamentals.

## How to Query

CLI path: `/var/lib/antigravity/home/.gemini/config/skills/rust-guidelines/scripts/rust-docs`

- **Batch-fetch multiple IDs in one command (preferred):**
  ```
  RUST_DOCS=/var/lib/antigravity/home/.gemini/config/skills/rust-guidelines/scripts/rust-docs
  for id in M-SERVICES-CLONE M-AVOID-WRAPPERS M-IMPL-ASREF C-GOOD-ERR; do
    "$RUST_DOCS" get "$id"
  done
  ```
- **Search with BM25** (handles Rust punctuation such as `Arc<Mutex<T>>` or `use<..>` safely):
  ```
  /var/lib/antigravity/home/.gemini/config/skills/rust-guidelines/scripts/rust-docs search "<query>" [--source api-guidelines|ms-guidelines|patterns|edition-2024|nomicon|book] [--limit N] [--full]
  ```
- **Print topic index** (full or single source):
  ```
  /var/lib/antigravity/home/.gemini/config/skills/rust-guidelines/scripts/rust-docs toc [source]
  ```
- **Inspect full chapter context** directly under `./references/sources/` using `read_file` with the file path and line range printed by `search` or `get`.
- **Updating the index:** `index.db` and `TOC.md` are pre-built declaratively by Nix (`packages/antigravity-customizations`). Update pinned sources with `nix run .#update-antigravity-customizations` (or `nix run .#update`); for ad-hoc local builds against custom sources, run:
  ```
  RUST_DOCS_DATA_DIR=<dir> /var/lib/antigravity/home/.gemini/config/skills/rust-guidelines/scripts/rust-docs build
  ```

## Compaction, Plan Handoff & Subagents

- **After context compaction:** Treat `SKILL.md` and `TOC.md` as evicted and reload them before further Rust edits or reviews.
- **Plan → Execute handoff:** Planning turns must embed the relevant guideline IDs, crate/`Cargo.toml` lint invariants, and an explicit diff-audit step in the `exit_plan_mode` plan. Execution turns must **not** treat planning-turn `SKILL.md`/`rust-docs` reads as having completed the skill: run `rust-docs` when making implementation-level signature, error, or idiom choices, read back the actual diff for Step 4's self-audit, and list the materially applied guideline IDs in the summary.
- **When invoking subagents for Rust work:** Include an explicit instruction to load `/var/lib/antigravity/home/.gemini/config/skills/rust-guidelines/SKILL.md`, prefer established crates over hand-rolling, keep code concise/idiomatic, and verify changes against `rust-docs`.
