{
  lib,
  fetchgit,
  jq,
  nix-prefetch-git,
  python3,
  runCommand,
  stdenvNoCC,
  writeShellApplication,
}:
let
  sources = lib.importJSON ./sources.json;
  pluginSources = lib.mapAttrs (_: fetchgit) sources.plugins;
  rustDocSources = lib.mapAttrs (_: fetchgit) sources.rustDocs;

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./rules
      ./skills
      ./plugins
    ];
  };

  updateScript = writeShellApplication {
    name = "update-antigravity-customizations";
    runtimeInputs = [
      jq
      nix-prefetch-git
    ];
    text = ''
      sources_file="packages/antigravity-customizations/sources.json"
      if [ ! -f "$sources_file" ]; then
        echo "Run from the repository root containing $sources_file" >&2
        exit 1
      fi

      prefetch_group() {
        local group="$1"
        local entry_json="{}"
        local name url prefetched
        while IFS=$'\t' read -r name url; do
          prefetched="$(nix-prefetch-git --quiet "$url" | jq '{ url, rev, hash }')"
          entry_json="$(jq --arg name "$name" --argjson val "$prefetched" '.[$name] = $val' <<<"$entry_json")"
        done < <(jq -r --arg group "$group" '.[$group] | to_entries[] | [.key, .value.url] | @tsv' "$sources_file")
        printf '%s\n' "$entry_json"
      }

      plugins_json="$(prefetch_group plugins)"
      rust_docs_json="$(prefetch_group rustDocs)"

      tmp="$(mktemp "$(dirname "$sources_file")/sources.json.XXXXXX")"
      trap 'rm -f "$tmp"' EXIT
      jq -n \
        --argjson plugins "$plugins_json" \
        --argjson rustDocs "$rust_docs_json" \
        '{ plugins: $plugins, rustDocs: $rustDocs }' > "$tmp"
      chmod 0644 "$tmp"
      mv "$tmp" "$sources_file"
    '';
  };
in
stdenvNoCC.mkDerivation (finalAttrs: {
  pname = "antigravity-customizations";
  version = "0.1.0";

  inherit src;

  nativeBuildInputs = [
    jq
    python3
  ];
  buildInputs = [ python3 ];

  dontBuild = true;

  installPhase = ''
    runHook preInstall

    install -Dm644 rules/home-assistant.md "$out/rules/home-assistant.md"
    install -Dm644 rules/rust-guidelines.md "$out/rules/rust-guidelines.md"
    install -Dm644 rules/fish-shell.md "$out/rules/fish-shell.md"

    install -Dm644 skills/rust-guidelines/SKILL.md "$out/skills/rust-guidelines/SKILL.md"
    install -Dm755 skills/rust-guidelines/scripts/rust-docs "$out/skills/rust-guidelines/scripts/rust-docs"
    mkdir -p "$out/bin"
    ln -s ../skills/rust-guidelines/scripts/rust-docs "$out/bin/rust-docs"

    install -Dm644 skills/nix-config-update/SKILL.md "$out/skills/nix-config-update/SKILL.md"
    install -Dm755 skills/nix-config-update/scripts/nix-config-dix-diff "$out/skills/nix-config-update/scripts/nix-config-dix-diff"
    install -Dm755 skills/nix-config-update/scripts/agy-conversation-annotation "$out/skills/nix-config-update/scripts/agy-conversation-annotation"

    mkdir -p "$out/bin"
    ln -s ../skills/nix-config-update/scripts/nix-config-dix-diff "$out/bin/nix-config-dix-diff"
    ln -s ../skills/nix-config-update/scripts/agy-conversation-annotation "$out/bin/agy-conversation-annotation"

    install -Dm644 plugins/rust-guidelines-guard/plugin.json "$out/plugins/rust-guidelines-guard/plugin.json"
    install -Dm644 plugins/rust-guidelines-guard/hooks.json "$out/plugins/rust-guidelines-guard/hooks.json"
    install -Dm755 plugins/rust-guidelines-guard/hooks/stop_audit.py "$out/plugins/rust-guidelines-guard/hooks/stop_audit.py"

    ln -s ${pluginSources.egm} "$out/plugins/egm"

    # Assemble jj-sensei keeping skills and PreToolUse safety guard while disabling hooks
    # that always no-op in the non-jj umbrella workspace (/var/lib/antigravity/home/workspace).
    mkdir -p "$out/plugins/jj-sensei"
    for entry in ${pluginSources.jj-sensei}/* ${pluginSources.jj-sensei}/.[!.]* ${pluginSources.jj-sensei}/..?*; do
      [ -e "$entry" ] || continue
      name="$(basename "$entry")"
      if [ "$name" = "hooks.json" ]; then
        continue
      fi
      ln -s "$entry" "$out/plugins/jj-sensei/$name"
    done
    jq '
      if has("jj-sensei-context") then .["jj-sensei-context"].enabled = false else . end
      | if has("jj-sensei-status") then .["jj-sensei-status"].enabled = false else . end
    ' "${pluginSources.jj-sensei}/hooks.json" > "$out/plugins/jj-sensei/hooks.json"

    mkdir -p "$out/share/rust-docs/sources" "$out/skills/rust-guidelines/references"
    ${lib.concatStringsSep "\n" (
      lib.mapAttrsToList (
        name: drv: "ln -s ${drv} \"$out/share/rust-docs/sources/${name}\""
      ) rustDocSources
    )}

    RUST_DOCS_DATA_DIR="$out/share/rust-docs" \
      python3 "$out/skills/rust-guidelines/scripts/rust-docs" build

    ln -s ../../../share/rust-docs/TOC.md "$out/skills/rust-guidelines/references/TOC.md"
    ln -s ../../../share/rust-docs/sources "$out/skills/rust-guidelines/references/sources"

    runHook postInstall
  '';

  passthru = {
    inherit updateScript;
    checks = {
      rust-guidelines-guard =
        runCommand "check-rust-guidelines-guard"
          {
            nativeBuildInputs = [ python3 ];
          }
          ''
            python3 -B -m unittest discover -s ${src}/plugins/rust-guidelines-guard/tests -v
            touch "$out"
          '';

      rust-docs =
        runCommand "check-rust-docs"
          {
            nativeBuildInputs = [
              jq
              python3
            ];
          }
          ''
            rust_docs="${finalAttrs.finalPackage}/bin/rust-docs"
            test -x "$rust_docs"

            # Verify bundled data discovery works through the bin/ symlink without RUST_DOCS_DATA_DIR.
            "$rust_docs" stats > stats.txt
            cat stats.txt
            python3 - stats.txt <<'EOF'
            import re, sys
            text = open(sys.argv[1], encoding="utf-8").read()
            expected = ("edition-2024", "api-guidelines", "ms-guidelines", "patterns", "nomicon", "book")
            for src in expected:
                m = re.search(rf"^\s*{re.escape(src)}\s+(\d+)\s+sections", text, re.MULTILINE)
                assert m and int(m.group(1)) > 0, f"missing or empty source: {src}"
            EOF

            "$rust_docs" get C-DEBUG > c_debug.txt
            file_ref="$(awk '/^File:  /{print $2}' c_debug.txt | cut -d: -f1)"
            test -n "$file_ref" && test -f "$file_ref"

            "$rust_docs" get M-APP-ERROR >/dev/null
            "$rust_docs" search "anyhow" >/dev/null
            "$rust_docs" toc api-guidelines >/dev/null

            test -r "${finalAttrs.finalPackage}/skills/rust-guidelines/references/TOC.md"
            test -f "${finalAttrs.finalPackage}/plugins/jj-sensei/hooks.json"
            test -r "${finalAttrs.finalPackage}/plugins/jj-sensei/skills/wisdom/SKILL.md"
            jq -e '
              .["jj-sensei-context"].enabled == false
              and .["jj-sensei-status"].enabled == false
              and (.["jj-sensei-guard"].enabled // true) == true
            ' "${finalAttrs.finalPackage}/plugins/jj-sensei/hooks.json" >/dev/null
            test -f "${finalAttrs.finalPackage}/plugins/egm/plugin.json"

            touch "$out"
          '';

      nix-config-update =
        runCommand "check-nix-config-update"
          {
            nativeBuildInputs = [ python3 ];
          }
          ''
            python3 -B -m unittest discover -s ${src}/skills/nix-config-update/tests -v

            test -r "${finalAttrs.finalPackage}/skills/nix-config-update/SKILL.md"
            test -x "${finalAttrs.finalPackage}/bin/nix-config-dix-diff"
            test -x "${finalAttrs.finalPackage}/bin/agy-conversation-annotation"

            touch "$out"
          '';
    };
  };

  meta = {
    description = "Declarative Antigravity sandbox rules, skills, plugins, and Rust docs index";
    platforms = [ "x86_64-linux" ];
  };
})
