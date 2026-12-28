{ pulls, ... }:
let
  prs = builtins.fromJSON (builtins.readFile pulls);
  mkFlakeJobset = checkinterval: description: flake: {
    inherit checkinterval description flake;
    enabled = 1;
    type = 1;
    hidden = false;
    keepnr = 3;
    schedulingshares = 100;
    enableemail = false;
    emailoverride = "";
  };
  prFlake =
    num: pr:
    let
      repo = pr.head.repo or null;
      sameRepo = repo != null && (repo.full_name or null) == "sebastianrasor/nix-config";
      ref = if sameRepo && (pr.head.ref or null) != null then pr.head.ref else "pull/${num}/head";
    in
    "github:sebastianrasor/nix-config/${ref}";
in
{
  jobsets = derivation {
    name = "nix-config-jobsets";
    system = "x86_64-linux";
    builder = "/bin/sh";
    preferLocalBuild = true;
    allowSubstitutes = false;
    json = builtins.toJSON (
      {
        main = mkFlakeJobset 60 "main branch" "github:sebastianrasor/nix-config/main";
      }
      // builtins.listToAttrs (
        map (num: {
          name = "pr-${num}";
          value = mkFlakeJobset 60 "PR #${num}: ${prs.${num}.title}" (prFlake num prs.${num});
        }) (builtins.attrNames prs)
      )
    );
    args = [
      "-c"
      "printf '%s\\n' \"$json\" > \"$out\""
    ];
  };
}
