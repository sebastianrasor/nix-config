# nix-config Repository Guide

## Layout
- `flake.nix`: Flake entrypoint (`systems = ["x86_64-linux" "aarch64-linux" "aarch64-darwin"]`; `allowUnfree = true` via `constants.nix`).
- `nixos-configurations/`: 5 NixOS hosts — `azalea`, `carbon` (runs `antigravity-sandbox`, Hydra, llama-cpp), `dahlia`, `nephele`, `sakura`.
- `hjem-configurations/`, `hjem-modules/`, `nixos-modules/`: Shared system and user modules. `nixos-modules/services/antigravity-sandbox.nix` declares the sandbox MicroVM, hooks, settings, and NixOS-managed agent rules.
- `overlays/`: `crane.nix` (`craneLib`) and `packages.nix` (exposes `./packages` on `pkgs`).
- `packages/`: Repo-owned packages (`agy-ws`, `antigravity-customizations`, `cheaters-swear-jar`, `github-app-token`, `ha-monitor`, `hydra-auto-merge`, `iroh-ingress`, `laptop-activity`, `nix-deploy`, `targets`, `www-sebastianrasor-com`).
- `WORKAROUNDS.md`: Persistent tracker of temporary upstream workarounds. Add an entry whenever introducing a temporary workaround (with an `assert` or `--replace-fail` guard where practical); proactively test and remove entries once resolved upstream.

## Flake Inputs & Pins
- Rolling inputs: `nixpkgs` (`nixos-unstable`), `authentik-nix`, `crane`, `disko`, `hjem`, `impermanence`, `microvm` (follows `nixpkgs`), `sops-nix`.
- Intentionally pinned inputs (do not change input URLs without user approval): `nixos-hardware` (`pull/1994/head`), `lanzaboote` (`v1.2.0`).

## Hydra CI (`ci/hydra:required`)
Defined in `hydra-jobs.nix` (evaluates with `allow-import-from-derivation = false`):
- `packages` across all 3 systems (`x86_64-linux`, `aarch64-linux`, `aarch64-darwin`)
- `checks.x86_64-linux`: `formatting` (`nixfmt --check`, excludes `**/hardware-configuration.nix`), `statix`, `antigravity-sandbox-eval`, `deploy-iroh-eval`, `nix-deploy-agent`, plus all `x86_64-linux` packages and their `passthru.checks` (`clippy` with `-D warnings`, `rustfmt`, tests)
- `nixosConfigurations.<host>.config.system.build.toplevel` for all 5 hosts

## Local Verification Commands
Run inside a claimed worktree, always with `--no-link`:
- **Full eval gate** (forces eval of all 5 NixOS hosts, all 3 systems' packages, and all checks):
  `nix eval .#hydraJobs.required.drvPath`
- **Parallel eval gate** (faster; `--workers 2` and excluding `required` avoids OOMing the 8 GiB sandbox VM):
  `nix-eval-jobs --flake .#hydraJobs --select 'j: builtins.removeAttrs j [ "required" ]' --workers 2 --max-memory-size 2048 --no-instantiate --force-recurse --option eval-cache false`
- **Hjem eval:**
  `nix eval --json --apply 'builtins.mapAttrs (_: c: { files = builtins.length c.manifest.files; pkgs = builtins.length c.packages; })' .#hjemConfigurations`
- **Fast checks:**
  `nix build --no-link .#checks.x86_64-linux.formatting .#checks.x86_64-linux.statix .#checks.x86_64-linux.antigravity-sandbox-eval .#checks.x86_64-linux.deploy-iroh-eval`
- **Affected packages / Rust checks:**
  `nix build --no-link --keep-going .#checks.x86_64-linux.<name> ...` (leave full NixOS `toplevel` builds to Hydra unless debugging a host derivation)
- **Format Nix files:** `nix fmt`

## Update Workflow (`nix run .#update`)
Defined in `apps.nix`:
- Runs `nix flake update`, then `nix run .#update-<pkg>` for every package defining `passthru.updateScript` (`antigravity-customizations`, `cheaters-swear-jar`, `github-app-token`, `ha-monitor`, `hydra-auto-merge`, `iroh-ingress`, `laptop-activity`, `nix-deploy`, `www-sebastianrasor-com`; `agy-ws` has no `updateScript`).
- Accepts specific target names (`nix run .#update -- flake ha-monitor`).
- Resolves repo root via `git rev-parse --show-toplevel` (works directly inside claimed `.worktrees/nix-config/slot-N`) and re-evaluates `flake.nix` with the updated `flake.lock` between `flake` and package targets.
- Follow `WORKAROUNDS.md` and the `nix-config-update` skill (`packages/antigravity-customizations/skills/nix-config-update/SKILL.md`), which is also run weekly by the scheduled `nix-config-auto-update` systemd timer in `nixos-modules/services/antigravity-sandbox.nix`.
