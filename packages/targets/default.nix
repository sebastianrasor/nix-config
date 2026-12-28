{
  lib,
  atkinson-hyperlegible-next,
  chromium,
  qpdf,
  stdenvNoCC,
  writeShellApplication,
}:
let
  svg2pdf = writeShellApplication {
    name = "svg2pdf";

    runtimeInputs = [
      chromium
      qpdf
    ];

    text = ''
      temp_dir="$(mktemp -d)"
      trap 'rm -rf "$temp_dir"' EXIT
      temp_pdf="$temp_dir/page.pdf"

      for svg
      do
        chromium --headless --print-to-pdf="$temp_pdf" --no-pdf-header-footer "$svg"
        qpdf --empty --pages "$temp_pdf" 1-z -- --deterministic-id "''${svg%.svg}.pdf"
        rm -f "$temp_pdf"
      done
    '';
  };

in
stdenvNoCC.mkDerivation {
  pname = "targets";
  version = "1.0.0";

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.fileFilter (file: file.hasExt "svg") ./.;
  };

  nativeBuildInputs = [
    atkinson-hyperlegible-next
    svg2pdf
  ];

  buildPhase = ''
    runHook preBuild

    export HOME=$(mktemp -d)

    svg2pdf *.svg

    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall

    install -Dm644 -t "$out" *.pdf

    runHook postInstall
  '';

  meta = {
    description = "Printable shooting targets rendered from SVG templates";
    platforms = [ "x86_64-linux" ];
  };
}
