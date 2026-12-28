# Upstream Workarounds

Every temporary upstream workaround (overlay, `postPatch`, test override, etc.) applied in `nix-config` **must** be recorded here in the same commit, with a loud failure guard (`assert` or `--replace-fail`) where practical.

During `nix-config` updates (both autonomous scheduled runs and interactive updates), every entry under `## Active Workarounds` **must** be proactively tested against the updated inputs and removed—along with its workaround code—once resolved upstream.

## Entry Template

```markdown
### <short-id>: <brief title>
- **Added:** YYYY-MM-DD (PR #<num>)
- **Files:** `path/to/file.nix`
- **Upstream:** <package/input> <version> — <root cause / upstream link>
- **Detection / Guard:** <assert / --replace-fail / manual probe>
- **How to verify fixed:** <exact command or removal test>
- **Removal:** <exact files/hunks to delete or revert>
```

## Active Workarounds

*(None currently tracked on main.)*
