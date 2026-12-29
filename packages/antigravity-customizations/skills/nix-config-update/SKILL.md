---
name: nix-config-update
description: >-
  Run and verify a full nix-config update (`nix run .#update`), audit and
  clean up WORKAROUNDS.md, resolve autonomous issues, attach dix closure diffs
  and upstream changelog notes to a single-commit PR, wait for green Hydra CI,
  and (in scheduled mode) archive the conversation on success or leave it open
  on failure/needs_human_input.
---

# `nix-config` Update Workflow

Follow this procedure for both autonomous scheduled updates and interactive update requests in `nix-config`. Always honor `nix-config.md`, `github-pr-workflow.md`, `deploy-and-hydra-logs.md`, `rust-guidelines` (when touching `.rs` or `Cargo.toml`), and `wisdom` (Jujutsu guardrails).

## 1. Claim Workspace and Run Updates

1. Claim an isolated workspace:
   ```bash
   agy-ws claim nix-config
   ```
   Do all edits and `jj` commands inside the returned slot path `<slot>`.
2. Confirm `@` is clean and empty atop `main@origin` (`jj --no-pager st`).
3. Run `nix run .#update` inside `<slot>`.
4. Inspect `jj --no-pager st` and `jj --no-pager diff --stat`.

## 2. Audit `WORKAROUNDS.md`

1. Read `<slot>/WORKAROUNDS.md`.
2. For every entry under `## Active Workarounds`, execute its **How to verify fixed** probe against the updated flake inputs.
3. If an upstream issue is fixed:
   - Remove the workaround files/hunks described in **Removal**.
   - Remove the entry from `WORKAROUNDS.md` (restore `*(None currently tracked on main.)*` if no entries remain).
   - Record the removed workaround ID in `workarounds_removed`.
4. If `nix run .#update` made no changes **and** no active workarounds could be removed:
   - Park `@` on `main@origin` (`jj --no-pager new main@origin`) and release with `agy-ws release nix-config`.
   - In autonomous scheduled mode, archive the conversation:
     ```bash
     agy-conversation-annotation --title "nix-config update (YYYY-MM-DD) — up to date" --archive
     ```
     and return `status: "up_to_date"`, `archived: true`.

## 3. Verify Locally and Triage Issues

Run all checks with `--no-link --option allow-import-from-derivation false`:

1. Bounded parallel Hydra eval gate (keeps evaluation memory bounded inside the 8 GiB sandbox VM while evaluating all hosts, packages, and checks with IFD disabled):
   ```bash
   nix-eval-jobs --flake .#hydraJobs --select 'j: builtins.removeAttrs j [ "required" ]' --workers 2 --max-memory-size 2048 --no-instantiate --force-recurse --option eval-cache false --option allow-import-from-derivation false
   ```
2. Hjem eval gate: `nix eval --option allow-import-from-derivation false --json --apply 'builtins.mapAttrs (_: c: { files = builtins.length c.manifest.files; pkgs = builtins.length c.packages; })' .#hjemConfigurations`
3. All `checks.x86_64-linux.*` with `--keep-going`.

### Autonomous fixes vs. human input
- **Resolve autonomously:** `nixfmt` / `statix` issues, Clippy/Rust lint fixes (load `rust-guidelines`, query `rust-docs`, audit diff), unambiguous 1:1 config migrations, and narrow upstream packaging workarounds guarded with `assert` or `--replace-fail` where practical. **Every new temporary workaround MUST be added to `WORKAROUNDS.md` in the same commit** and listed in `workarounds_added`.
- **Stop for human input** (do **not** merge, submit a broken/unsafe PR, or archive the conversation):
  - Changing intentionally pinned `flake.nix` URLs (`nixos-hardware`, `lanzaboote`).
  - Editing `sops` secrets or keys.
  - Dropping user services/features or wholesale disabling test suites.
  - Manual stateful/database migrations or irreversible data changes.
  - Ambiguous architectural/policy choices.

If stopped for human input, keep `<slot>` leased (or park cleanly only if no WIP edits need resuming), leave the conversation **unarchived**, in scheduled mode set a clear title without `--archive`:
```bash
agy-conversation-annotation --title "nix-config update (YYYY-MM-DD) — needs input"
```
and return `status: "needs_human_input"`, `archived: false`, with concrete `blockers`.

## 4. Push Single-Commit PR and Iterate with Hydra CI

1. Keep the PR strictly **1 commit** atop `main@origin` on the configured branch (default `agy/update`).
2. Follow `wisdom`: describe `@` with `-m`, create/set the bookmark, run `jj --no-pager git push --remote origin --bookmark <branch> --dry-run` before the real push, and verify tracked status.
3. Open the PR with `gh pr create --base main --head <branch> --title "..." --body "..."`.
4. Poll Hydra CI (`ci/hydra:required`) using `schedule` timers (90–120s intervals; never shell `sleep`).
5. On failure, inspect `$HYDRA_READONLY_URL` raw step logs. Apply autonomous fixes (recording any new temporary workaround in `WORKAROUNDS.md`), re-verify locally, amend the single commit, push, and re-poll until **all** Hydra checks are green.

## 5. `dix` Closure Diffs and Upstream Changelog Search

After **all** Hydra checks on the PR are green:

1. Generate per-host `dix` closure diffs (splitting into overflow comments if needed so GitHub's 65,536-byte body limit is never exceeded, and creating/updating/pruning marked overflow comments idempotently on reruns):
   ```bash
   tmpdir="$(mktemp -d)"
   nix-config-dix-diff <PR#> --split-dir "$tmpdir" --sync-comments
   nix-config-dix-diff <PR#> --mode notable
   ```
2. Check upstream changelogs / release notes (inspecting `/nix/store` docs where present, plus `search_web` or `gh api` release notes) for every updated flake input and every notably bumped stateful, auth, or core service surfaced by `--mode notable` (e.g., `authentik`, `immich`, `jellyfin`, `paperless`, `vaultwarden`, `headscale`, `postgresql`, `redis`/`valkey`, `llama-cpp`, `radicale`, `homebox`, `tranquil-pds`, `actual`, `age-plugin-tpm`, `pam_u2f`, `pam_rssh`, `btrfs-progs`, `linux`, `lanzaboote`, `jujutsu`, `nix`, `tailscale`, `cosmic-*`, `antigravity-cli`, `v86`).
3. If an upstream changelog reveals:
   - A **safe autonomous config fix** (e.g., a newly required option with an unambiguous value): apply it, re-verify locally, amend `@`, push, wait for Hydra green again, and re-run `nix-config-dix-diff <PR#> --split-dir "$tmpdir" --sync-comments`.
   - A **manual migration or breaking change requiring human input**: warn clearly on the PR, do **not** archive the conversation, title it `"nix-config update (YYYY-MM-DD) — needs input"`, and return `status: "needs_human_input"`, `archived: false`.
   - **Notable caveats that did not surface during automated builds/evals** (e.g., automatic migration write locks, deprecated flags, behavioral shifts, security notices): capture them concisely under `### Upstream Changelog Notes`.
4. Update the PR body via `gh pr edit <PR#> --body-file ...` with:
   - Flake input and package dependency summary
   - Issues resolved and workarounds added/removed (`WORKAROUNDS.md`)
   - `### Upstream Changelog Notes` (include a compact **Stateful & Auth Service Bumps** bullet listing any bumped stateful/auth/boot components — `authentik`, `immich`, `jellyfin`, `paperless`, `vaultwarden`, `headscale`, `postgresql`, `redis`/`valkey`, `radicale`, `homebox`, `tranquil-pds`, `actual`, `age-plugin-tpm`, `pam_u2f`, `pam_rssh`, `lanzaboote` — and whether their changelogs mention schema, on-disk format, or auth changes)
   - `### Closure Diffs (dix)` (contents of `"$tmpdir/body.md"`)
   - Local and Hydra verification summary
5. Overflow diff comments (`"$tmpdir"/comment-*.md`) are already synced idempotently by `--sync-comments` in Step 5.1 using HTML markers (`<!-- nix-config-dix-diff:comment-N -->`); confirm the sync summary stderr line reported no errors.
6. Remove `"$tmpdir"`.

## 6. Finalize

1. Never push to `main` and never merge the PR — leave it ready for YubiKey signing (or closing).
2. Park `@` on `main@origin` (`jj --no-pager new main@origin`) and release the workspace with `agy-ws release nix-config`.
3. **In autonomous scheduled mode:**
   - On success (`pr_ready` or `up_to_date`):
     ```bash
     agy-conversation-annotation --title "nix-config update (YYYY-MM-DD) — PR #<N>" --archive
     ```
     Verify the command exits 0 and confirm `archived: true` in your structured output.
   - On failure or `needs_human_input`: **never archive** — leave the conversation open in Antigravity so it serves as the notification, and return `archived: false`.
4. In interactive mode, do not auto-archive unless explicitly asked.
