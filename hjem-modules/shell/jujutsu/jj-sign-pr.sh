usage() {
  cat <<'EOF'
Usage: jj sign-pr [PR_NUMBER] [--land] [-y|--yes] [--force-unchecked] [--remote NAME]

Fetch a single-commit GitHub PR branch, review its diff, sign it with your
hardware SSH key, and force-push it back to the PR branch. By default this
exits immediately after pushing so carbon's hydra-auto-merge can fast-forward
the base branch once Hydra's cached required check turns green.

Options:
  --land             Wait for ci/hydra:required and fast-forward base branch locally
  -y, --yes          Skip interactive confirmation prompts (fails if CI is not green unless --force-unchecked)
  --force-unchecked  Allow signing even when ci/hydra:required is not success
  --remote NAME      Git remote name (default: origin)
  -h, --help         Show this help message
EOF
}

pr_num=""
land=0
yes_flag=0
force_unchecked=0
remote="origin"

while [ $# -gt 0 ]; do
  case "$1" in
    --land)
      land=1
      shift
      ;;
    -y | --yes)
      yes_flag=1
      shift
      ;;
    --force-unchecked)
      force_unchecked=1
      shift
      ;;
    --remote)
      if [ $# -lt 2 ]; then
        echo "jj-sign-pr: --remote requires a value" >&2
        exit 1
      fi
      remote="$2"
      shift 2
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    -*)
      echo "jj-sign-pr: unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
    *)
      if [ -n "$pr_num" ]; then
        echo "jj-sign-pr: unexpected extra argument: $1" >&2
        exit 1
      fi
      pr_num="$1"
      shift
      ;;
  esac
done

jj --no-pager root >/dev/null

repo="$(gh repo view --json nameWithOwner --jq .nameWithOwner)"

if [ -z "$pr_num" ]; then
  open_prs="$(gh pr list --state open --json number,title,headRefName,isDraft)"
  pr_count="$(jq 'length' <<< "$open_prs")"
  if [ "$pr_count" -eq 1 ]; then
    pr_num="$(jq -r '.[0].number' <<< "$open_prs")"
    pr_title="$(jq -r '.[0].title' <<< "$open_prs")"
    echo "Auto-selected only open PR #$pr_num: $pr_title"
  else
    echo "Found $pr_count open PR(s) in $repo; specify a PR number:" >&2
    jq -r '.[] | "  #\(.number)\(if .isDraft then " [draft]" else "" end) \(.headRefName): \(.title)"' <<< "$open_prs" >&2
    exit 1
  fi
fi

pr_json="$(gh pr view "$pr_num" --json number,title,state,isDraft,baseRefName,headRefName,headRefOid,isCrossRepository,commits,url)"

pr_state="$(jq -r '.state' <<< "$pr_json")"
is_draft="$(jq -r '.isDraft' <<< "$pr_json")"
base_ref="$(jq -r '.baseRefName' <<< "$pr_json")"
head_ref="$(jq -r '.headRefName' <<< "$pr_json")"
head_oid="$(jq -r '.headRefOid' <<< "$pr_json")"
is_cross_repo="$(jq -r '.isCrossRepository' <<< "$pr_json")"
commit_count="$(jq '.commits | length' <<< "$pr_json")"
pr_url="$(jq -r '.url' <<< "$pr_json")"
pr_title="$(jq -r '.title' <<< "$pr_json")"

if [ "$pr_state" != "OPEN" ]; then
  echo "jj-sign-pr: PR #$pr_num is not open (state=$pr_state)" >&2
  exit 1
fi

if [ "$is_cross_repo" != "false" ]; then
  echo "jj-sign-pr: PR #$pr_num is from a fork; refusing to force-push back to an external repository" >&2
  exit 1
fi

if [ "$commit_count" -ne 1 ]; then
  echo "jj-sign-pr: PR #$pr_num must contain exactly 1 commit (found $commit_count):" >&2
  jq -r '.commits[] | "  \(.oid[0:12]) \(.messageHeadline)"' <<< "$pr_json" >&2
  exit 1
fi

ci_state="$(
  gh api "repos/$repo/commits/$head_oid/status" \
    --jq '[.statuses[] | select(.context == "ci/hydra:required") | .state] | if length == 0 then "missing" elif all(. == "success") then "success" else first(.[] | select(. != "success")) end'
)"

if [ "$ci_state" != "success" ] && [ "$force_unchecked" -ne 1 ]; then
  echo "Warning: ci/hydra:required is '$ci_state' on ${head_oid:0:12}." >&2
  if [ "$yes_flag" -eq 1 ]; then
    echo "jj-sign-pr: aborting under --yes; re-run with --force-unchecked to override." >&2
    exit 1
  fi
  read -r -p "Continue anyway? [y/N] " ci_reply
  case "$ci_reply" in
    y | Y | yes | YES) ;;
    *)
      echo "Aborted."
      exit 1
      ;;
  esac
fi

jj --no-pager git fetch --remote "$remote"

remote_head_rev="remote_bookmarks(exact:\"${head_ref}\", exact:\"${remote}\")"
remote_base_rev="remote_bookmarks(exact:\"${base_ref}\", exact:\"${remote}\")"
local_head_rev="bookmarks(exact:\"${head_ref}\")"

fetched_oid="$(jj --no-pager log --no-graph -r "$remote_head_rev" -T 'commit_id' 2>/dev/null || true)"
if [ "$fetched_oid" != "$head_oid" ]; then
  echo "jj-sign-pr: fetched ${head_ref}@${remote} (${fetched_oid:-missing}) does not match PR head ${head_oid}; retry." >&2
  exit 1
fi

had_local_bookmark=0
if jj --no-pager bookmark list -T 'if(present && !remote, name ++ "\n")' | grep -Fxq -- "$head_ref"; then
  had_local_bookmark=1
fi

created_local_bookmark=0
keep_bookmark=0
cleanup() {
  if [ "$created_local_bookmark" -eq 1 ] && [ "$keep_bookmark" -eq 0 ]; then
    jj --no-pager bookmark forget "$head_ref" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

if [ "$had_local_bookmark" -eq 0 ]; then
  jj --no-pager bookmark track "${head_ref}@${remote}"
  created_local_bookmark=1
fi

parent_oid="$(jj --no-pager log --no-graph -r "${local_head_rev}-" -T 'commit_id')"
base_oid="$(jj --no-pager log --no-graph -r "$remote_base_rev" -T 'commit_id')"

rebased=0
if [ "$parent_oid" != "$base_oid" ]; then
  echo "${base_ref}@${remote} moved (${parent_oid:0:12} -> ${base_oid:0:12}); rebasing ${head_ref} onto ${base_ref}@${remote}..."
  jj --no-pager rebase -r "$local_head_rev" -o "$remote_base_rev"
  has_conflict="$(jj --no-pager log --no-graph -r "$local_head_rev" -T 'conflict')"
  if [ "$has_conflict" = "true" ]; then
    echo "jj-sign-pr: rebase produced conflicts on ${head_ref}. Keeping bookmark so you can resolve conflicts." >&2
    keep_bookmark=1
    exit 1
  fi
  rebased=1
fi

is_signed="$(jj --no-pager log --no-graph -r "$local_head_rev" -T 'if(signature, "true", "false")')"

echo
echo "PR #$pr_num: $pr_title"
echo "URL: $pr_url"
echo
jj --no-pager log --no-graph -r "$local_head_rev"
echo
jj --no-pager diff --stat -r "$local_head_rev"
echo

if [ "$yes_flag" -ne 1 ]; then
  while true; do
    read -r -p "[y] Sign & push / [d] Show full diff / [n] Abort: " reply
    case "$reply" in
      y | Y)
        break
        ;;
      d | D)
        jj --no-pager show --git "$local_head_rev"
        ;;
      n | N | "")
        echo "Aborted."
        exit 1
        ;;
      *)
        echo "Please enter y, d, or n."
        ;;
    esac
  done
fi

if [ "$is_signed" = "true" ] && [ "$land" -eq 1 ] && [ "$rebased" -eq 0 ]; then
  signed_sha="$head_oid"
  echo "Commit ${signed_sha:0:12} is already signed; skipping re-sign."
else
  jj --no-pager sign -r "$local_head_rev"
  signed_sha="$(jj --no-pager log --no-graph -r "$local_head_rev" -T 'commit_id')"
  jj --no-pager git push --remote "$remote" --bookmark "$head_ref"
fi

if [ "$is_draft" = "true" ]; then
  gh pr ready "$pr_num"
fi

if [ "$land" -ne 1 ]; then
  if [ "$had_local_bookmark" -eq 0 ]; then
    jj --no-pager bookmark forget "$head_ref"
    created_local_bookmark=0
  fi
  echo "Signed & pushed PR #$pr_num ($signed_sha). Waiting for Hydra cached check & carbon auto-merge."
  exit 0
fi

echo "Waiting for ci/hydra:required on ${signed_sha:0:12}..."
passed=0
for _ in $(seq 1 120); do
  cur_state="$(
    gh api "repos/$repo/commits/$signed_sha/status" \
      --jq '[.statuses[] | select(.context == "ci/hydra:required") | .state] | if length == 0 then "missing" elif all(. == "success") then "success" else first(.[] | select(. != "success")) end'
  )"
  case "$cur_state" in
    success)
      passed=1
      break
      ;;
    failure | error)
      echo "jj-sign-pr: ci/hydra:required reported '$cur_state' on ${signed_sha:0:12}" >&2
      keep_bookmark=1
      exit 1
      ;;
  esac
  sleep 5
done

if [ "$passed" -ne 1 ]; then
  echo "jj-sign-pr: timed out waiting for ci/hydra:required on ${signed_sha:0:12}" >&2
  keep_bookmark=1
  exit 1
fi

jj --no-pager bookmark set "$base_ref" -r "$local_head_rev"
jj --no-pager git push --remote "$remote" --bookmark "$base_ref"
sleep 5
jj --no-pager git fetch --remote "$remote"
if [ "$had_local_bookmark" -eq 0 ]; then
  jj --no-pager bookmark forget "$head_ref"
  created_local_bookmark=0
fi
echo "Landed PR #$pr_num onto $base_ref ($signed_sha)."
