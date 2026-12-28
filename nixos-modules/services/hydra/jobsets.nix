{
  pulls,
  system ? "x86_64-linux",
  ...
}:
let
  prs = builtins.fromJSON (builtins.readFile pulls);
  mkFlakeJobset = enabled: checkinterval: description: flake: {
    inherit
      enabled
      checkinterval
      description
      flake
      ;
    type = 1;
    hidden = false;
    keepnr = 3;
    schedulingshares = 100;
    enableemail = false;
    emailoverride = "";
  };
  isSameRepo =
    pr:
    let
      repo = pr.head.repo or null;
    in
    repo != null && (repo.full_name or null) == "sebastianrasor/nix-config";
  prFlake =
    num: pr:
    let
      ref = if isSameRepo pr && (pr.head.ref or null) != null then pr.head.ref else "pull/${num}/head";
    in
    "github:sebastianrasor/nix-config/${ref}";
in
{
  jobsets = derivation {
    name = "nix-config-jobsets";
    inherit system;
    builder = "/bin/sh";
    preferLocalBuild = true;
    allowSubstitutes = false;
    json = builtins.toJSON (
      {
        main = mkFlakeJobset 1 60 "main branch" "github:sebastianrasor/nix-config/main";
      }
      // builtins.listToAttrs (
        map (num: {
          name = "pr-${num}";
          value = mkFlakeJobset (
            if isSameRepo prs.${num} then 1 else 0
          ) 60 "PR #${num}: ${prs.${num}.title}" (prFlake num prs.${num});
        }) (builtins.attrNames prs)
      )
    );
    args = [
      "-c"
      "printf '%s\\n' \"$json\" > \"$out\""
    ];
  };
}
