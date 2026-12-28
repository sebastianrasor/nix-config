usage() {
  cat <<'EOF'
Usage: jj sign-pr [PR_NUMBER] [--land] [-y|--yes] [--force-unchecked] [--remote NAME]

Fetch a single-commit GitHub PR (or an entire stack of single-commit PRs from
PR_NUMBER down to the default branch), review diffs, sign bottom-to-top with
your hardware SSH key, and push the signed branch(es). By default this exits
immediately after pushing so carbon's hydra-auto-merge can fast-forward the
default branch through each signed layer once Hydra's cached required check
turns green.

Stacked PRs:
  - Pass the bottom PR number to sign and submit only that layer.
  - Pass the top PR number (or any upper layer) to walk baseRefName down to
    the default branch, sign bottom-to-top (1 YubiKey touch per commit, with
    jj auto-rebasing upper layers), and push all stack branches together.

Options:
  --land             Wait for ci/hydra:required and fast-forward default branch locally
  -y, --yes          Skip interactive confirmation prompts (fails if CI is not green unless --force-unchecked)
  --force-unchecked  Allow signing even when ci/hydra:required is not success
  --remote NAME      Git remote name (default: origin)
  -h, --help         Show this help message
EOF
}

get_ci_state() {
  local sha="$1"
  local pages
  pages="$(gh api --paginate "repos/$repo/commits/$sha/status?per_page=100")"
  jq -sr '[.[].statuses[] | select(.context == "ci/hydra:required") | .state] | if length == 0 then "missing" elif all(. == "success") then "success" else first(.[] | select(. != "success")) end' <<< "$pages"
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

repo_info="$(gh repo view --json nameWithOwner,defaultBranchRef)"
repo="$(jq -r '.nameWithOwner' <<< "$repo_info")"
default_branch="$(jq -r '.defaultBranchRef.name' <<< "$repo_info")"

open_prs="$(gh pr list --state open --limit 100 --json number,title,headRefName,baseRefName,isDraft,isCrossRepository)"

if [ -z "$pr_num" ]; then
  pr_count="$(jq 'length' <<< "$open_prs")"
  if [ "$pr_count" -eq 1 ]; then
    pr_num="$(jq -r '.[0].number' <<< "$open_prs")"
    pr_title="$(jq -r '.[0].title' <<< "$open_prs")"
    echo "Auto-selected only open PR #$pr_num: $pr_title"
  else
    echo "Found $pr_count open PR(s) in $repo; specify a PR number:" >&2
    jq -r '.[] | "  #\(.number)\(if .isDraft then " [draft]" else "" end) (\(.headRefName) -> \(.baseRefName)): \(.title)"' <<< "$open_prs" >&2
    exit 1
  fi
fi

# Walk from requested PR down to default_branch (collected top-to-bottom).
rev_pr_nums=()
rev_pr_titles=()
rev_pr_urls=()
rev_is_drafts=()
rev_base_refs=()
rev_head_refs=()
rev_head_oids=()

seen_prs=" "
cur_pr="$pr_num"
depth=0
max_depth=20

while true; do
  depth=$((depth + 1))
  if [ "$depth" -gt "$max_depth" ]; then
    echo "jj-sign-pr: PR stack exceeded max depth of $max_depth" >&2
    exit 1
  fi

  case "$seen_prs" in
    *" $cur_pr "*)
      echo "jj-sign-pr: detected cycle in PR stack at PR #$cur_pr" >&2
      exit 1
      ;;
  esac
  seen_prs="${seen_prs}${cur_pr} "

  pr_json="$(gh pr view "$cur_pr" --json number,title,state,isDraft,baseRefName,headRefName,headRefOid,isCrossRepository,commits,url)"

  pr_state="$(jq -r '.state' <<< "$pr_json")"
  cur_draft="$(jq -r '.isDraft' <<< "$pr_json")"
  cur_base="$(jq -r '.baseRefName' <<< "$pr_json")"
  cur_head="$(jq -r '.headRefName' <<< "$pr_json")"
  cur_oid="$(jq -r '.headRefOid' <<< "$pr_json")"
  is_cross_repo="$(jq -r '.isCrossRepository' <<< "$pr_json")"
  commit_count="$(jq '.commits | length' <<< "$pr_json")"
  cur_url="$(jq -r '.url' <<< "$pr_json")"
  cur_title="$(jq -r '.title' <<< "$pr_json")"

  if [ "$pr_state" != "OPEN" ]; then
    echo "jj-sign-pr: PR #$cur_pr is not open (state=$pr_state)" >&2
    exit 1
  fi

  if [ "$is_cross_repo" != "false" ]; then
    echo "jj-sign-pr: PR #$cur_pr is from a fork; refusing to force-push back to an external repository" >&2
    exit 1
  fi

  if [ "$commit_count" -ne 1 ]; then
    echo "jj-sign-pr: PR #$cur_pr must contain exactly 1 commit (found $commit_count):" >&2
    jq -r '.commits[] | "  \(.oid[0:12]) \(.messageHeadline)"' <<< "$pr_json" >&2
    echo "If a lower PR in the stack was just signed separately, rebase upper PR(s) first or sign the stack together from the top PR." >&2
    exit 1
  fi

  rev_pr_nums+=("$cur_pr")
  rev_pr_titles+=("$cur_title")
  rev_pr_urls+=("$cur_url")
  rev_is_drafts+=("$cur_draft")
  rev_base_refs+=("$cur_base")
  rev_head_refs+=("$cur_head")
  rev_head_oids+=("$cur_oid")

  if [ "$cur_base" = "$default_branch" ]; then
    break
  fi

  parent_matches="$(jq --arg ref "$cur_base" '[.[] | select(.isCrossRepository == false and .headRefName == $ref)]' <<< "$open_prs")"
  parent_count="$(jq 'length' <<< "$parent_matches")"
  if [ "$parent_count" -ne 1 ]; then
    echo "jj-sign-pr: PR #$cur_pr targets '$cur_base', expected 1 open same-repo parent PR (found $parent_count)" >&2
    exit 1
  fi
  cur_pr="$(jq -r '.[0].number' <<< "$parent_matches")"
done

# Reverse arrays so index 0 is the bottom PR targeting default_branch.
pr_nums=()
pr_titles=()
pr_urls=()
is_drafts=()
base_refs=()
head_refs=()
head_oids=()

for ((idx = ${#rev_pr_nums[@]} - 1; idx >= 0; idx--)); do
  pr_nums+=("${rev_pr_nums[$idx]}")
  pr_titles+=("${rev_pr_titles[$idx]}")
  pr_urls+=("${rev_pr_urls[$idx]}")
  is_drafts+=("${rev_is_drafts[$idx]}")
  base_refs+=("${rev_base_refs[$idx]}")
  head_refs+=("${rev_head_refs[$idx]}")
  head_oids+=("${rev_head_oids[$idx]}")
done

stack_len="${#pr_nums[@]}"

# Check ci/hydra:required across every layer in the stack.
unchecked_msgs=()
for i in "${!pr_nums[@]}"; do
  ci_state="$(get_ci_state "${head_oids[$i]}")"
  if [ "$ci_state" != "success" ]; then
    unchecked_msgs+=("  PR #${pr_nums[$i]} (${head_oids[$i]:0:12}): ci/hydra:required is '$ci_state'")
  fi
done

if [ "${#unchecked_msgs[@]}" -gt 0 ] && [ "$force_unchecked" -ne 1 ]; then
  echo "Warning: required CI is not green on all layer(s):" >&2
  for msg in "${unchecked_msgs[@]}"; do
    echo "$msg" >&2
  done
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

# Verify every fetched remote bookmark matches its PR headRefOid.
for i in "${!head_refs[@]}"; do
  remote_head_rev="remote_bookmarks(exact:\"${head_refs[$i]}\", exact:\"${remote}\")"
  fetched_oid="$(jj --no-pager log --no-graph -r "$remote_head_rev" -T 'commit_id' 2>/dev/null || true)"
  if [ "$fetched_oid" != "${head_oids[$i]}" ]; then
    echo "jj-sign-pr: fetched ${head_refs[$i]}@${remote} (${fetched_oid:-missing}) does not match PR #${pr_nums[$i]} head ${head_oids[$i]}; retry." >&2
    exit 1
  fi
done

# Track bookmarks that do not already exist locally, and clean them up on exit unless told to keep.
local_bookmarks="$(jj --no-pager bookmark list -T 'if(present && !remote, name ++ "\n")')"
created_bookmarks=()
keep_bookmarks=0
cleanup() {
  if [ "$keep_bookmarks" -eq 0 ] && [ "${#created_bookmarks[@]}" -gt 0 ]; then
    local bm
    for bm in "${created_bookmarks[@]}"; do
      jj --no-pager bookmark forget "$bm" >/dev/null 2>&1 || true
    done
  fi
}
trap cleanup EXIT

for i in "${!head_refs[@]}"; do
  if ! grep -Fxq -- "${head_refs[$i]}" <<< "$local_bookmarks"; then
    jj --no-pager bookmark track "${head_refs[$i]}@${remote}"
    created_bookmarks+=("${head_refs[$i]}")
  fi
done

# Verify stack linearity before mutating history.
for ((i = 1; i < stack_len; i++)); do
  cur_rev="bookmarks(exact:\"${head_refs[$i]}\")"
  prev_rev="bookmarks(exact:\"${head_refs[$((i - 1))]}\")"
  cur_parent="$(jj --no-pager log --no-graph -r "${cur_rev}-" -T 'commit_id')"
  prev_oid="$(jj --no-pager log --no-graph -r "$prev_rev" -T 'commit_id')"
  if [ "$cur_parent" != "$prev_oid" ]; then
    echo "jj-sign-pr: non-linear stack: PR #${pr_nums[$i]} (${head_refs[$i]}) parent ${cur_parent:0:12} != PR #${pr_nums[$((i - 1))]} (${head_refs[$((i - 1))]}) ${prev_oid:0:12}" >&2
    exit 1
  fi
done

# Rebase the entire stack if the bottom layer is not directly atop remote default branch.
remote_trunk_rev="remote_bookmarks(exact:\"${default_branch}\", exact:\"${remote}\")"
bottom_head_rev="bookmarks(exact:\"${head_refs[0]}\")"
bottom_parent_oid="$(jj --no-pager log --no-graph -r "${bottom_head_rev}-" -T 'commit_id')"
trunk_oid="$(jj --no-pager log --no-graph -r "$remote_trunk_rev" -T 'commit_id')"

rebased=0
if [ "$bottom_parent_oid" != "$trunk_oid" ]; then
  if [ "$stack_len" -eq 1 ]; then
    echo "${default_branch}@${remote} moved (${bottom_parent_oid:0:12} -> ${trunk_oid:0:12}); rebasing ${head_refs[0]} onto ${default_branch}@${remote}..."
  else
    echo "${default_branch}@${remote} moved (${bottom_parent_oid:0:12} -> ${trunk_oid:0:12}); rebasing stack (${stack_len} commits) onto ${default_branch}@${remote}..."
  fi
  jj --no-pager rebase -s "$bottom_head_rev" -o "$remote_trunk_rev"
  for i in "${!head_refs[@]}"; do
    layer_rev="bookmarks(exact:\"${head_refs[$i]}\")"
    has_conflict="$(jj --no-pager log --no-graph -r "$layer_rev" -T 'conflict')"
    if [ "$has_conflict" = "true" ]; then
      echo "jj-sign-pr: rebase produced conflicts on PR #${pr_nums[$i]} (${head_refs[$i]}). Keeping bookmark(s) so you can resolve conflicts." >&2
      keep_bookmarks=1
      exit 1
    fi
  done
  rebased=1
fi

echo
if [ "$stack_len" -eq 1 ]; then
  layer_rev="bookmarks(exact:\"${head_refs[0]}\")"
  echo "PR #${pr_nums[0]}: ${pr_titles[0]}"
  echo "URL: ${pr_urls[0]}"
  echo
  jj --no-pager log --no-graph -r "$layer_rev"
  echo
  jj --no-pager diff --stat -r "$layer_rev"
  echo
  prompt_label="[y] Sign & push / [d] Show full diff / [n] Abort: "
else
  echo "Stack of $stack_len PRs (bottom -> top):"
  for i in "${!pr_nums[@]}"; do
    layer_rev="bookmarks(exact:\"${head_refs[$i]}\")"
    signed_tag="$(jj --no-pager log --no-graph -r "$layer_rev" -T 'if(signature, "signed", "unsigned")')"
    echo "  $((i + 1)). PR #${pr_nums[$i]} (${head_refs[$i]} -> ${base_refs[$i]}) [$signed_tag]: ${pr_titles[$i]}"
    echo "     ${pr_urls[$i]}"
  done
  echo
  for i in "${!pr_nums[@]}"; do
    layer_rev="bookmarks(exact:\"${head_refs[$i]}\")"
    echo "--- $((i + 1))/$stack_len: PR #${pr_nums[$i]} (${head_refs[$i]}) ---"
    jj --no-pager log --no-graph -r "$layer_rev"
    echo
    jj --no-pager diff --stat -r "$layer_rev"
    echo
  done
  prompt_label="[y] Sign & push stack (${stack_len} commits) / [d] Show full diff / [n] Abort: "
fi

if [ "$yes_flag" -ne 1 ]; then
  while true; do
    read -r -p "$prompt_label" reply
    case "$reply" in
      y | Y)
        break
        ;;
      d | D)
        for i in "${!pr_nums[@]}"; do
          layer_rev="bookmarks(exact:\"${head_refs[$i]}\")"
          echo "=== $((i + 1))/$stack_len: PR #${pr_nums[$i]} (${head_refs[$i]}) ==="
          jj --no-pager show --git "$layer_rev"
        done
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

# Sign bottom-to-top; jj automatically rebases upper layers onto each newly signed parent.
parent_rewritten=0
signed_shas=()
push_args=()

for i in "${!pr_nums[@]}"; do
  layer_rev="bookmarks(exact:\"${head_refs[$i]}\")"
  is_signed="$(jj --no-pager log --no-graph -r "$layer_rev" -T 'if(signature, "true", "false")')"
  layer_signed=0

  if [ "$is_signed" = "true" ] && [ "$rebased" -eq 0 ] && [ "$parent_rewritten" -eq 0 ] && { [ "$land" -eq 1 ] || [ "$i" -lt $((stack_len - 1)) ]; }; then
    cur_sha="$(jj --no-pager log --no-graph -r "$layer_rev" -T 'commit_id')"
    signed_shas+=("$cur_sha")
    echo "PR #${pr_nums[$i]} (${cur_sha:0:12}) is already signed; skipping re-sign."
  else
    echo "Signing PR #${pr_nums[$i]} (${head_refs[$i]})..."
    jj --no-pager sign -r "$layer_rev"
    cur_sha="$(jj --no-pager log --no-graph -r "$layer_rev" -T 'commit_id')"
    signed_shas+=("$cur_sha")
    parent_rewritten=1
    layer_signed=1
  fi

  if [ "$rebased" -eq 1 ] || [ "$layer_signed" -eq 1 ]; then
    push_args+=(--bookmark "${head_refs[$i]}")
  fi
done

if [ "${#push_args[@]}" -gt 0 ]; then
  jj --no-pager git push --remote "$remote" "${push_args[@]}"
fi

for i in "${!pr_nums[@]}"; do
  if [ "${is_drafts[$i]}" = "true" ]; then
    gh pr ready "${pr_nums[$i]}"
  fi
done

if [ "$land" -ne 1 ]; then
  if [ "${#created_bookmarks[@]}" -gt 0 ]; then
    for bm in "${created_bookmarks[@]}"; do
      jj --no-pager bookmark forget "$bm"
    done
    created_bookmarks=()
  fi
  if [ "$stack_len" -eq 1 ]; then
    echo "Signed & pushed PR #${pr_nums[0]} (${signed_shas[0]}). Done — Hydra will run cached checks and carbon will auto-merge once green."
  else
    echo "Signed & pushed stack of $stack_len PRs:"
    for i in "${!pr_nums[@]}"; do
      echo "  $((i + 1)). PR #${pr_nums[$i]} (${head_refs[$i]}): ${signed_shas[$i]}"
    done
    echo "Done — Hydra will run cached checks and carbon will cascade-merge the stack once green."
  fi
  exit 0
fi

for i in "${!pr_nums[@]}"; do
  cur_sha="${signed_shas[$i]}"
  layer_rev="bookmarks(exact:\"${head_refs[$i]}\")"
  echo "Waiting for ci/hydra:required on PR #${pr_nums[$i]} (${cur_sha:0:12})..."
  passed=0
  for _ in $(seq 1 120); do
    cur_state="$(get_ci_state "$cur_sha")"
    case "$cur_state" in
      success)
        passed=1
        break
        ;;
      failure | error)
        echo "jj-sign-pr: ci/hydra:required reported '$cur_state' on PR #${pr_nums[$i]} (${cur_sha:0:12})" >&2
        keep_bookmarks=1
        exit 1
        ;;
    esac
    sleep 5
  done

  if [ "$passed" -ne 1 ]; then
    echo "jj-sign-pr: timed out waiting for ci/hydra:required on PR #${pr_nums[$i]} (${cur_sha:0:12})" >&2
    keep_bookmarks=1
    exit 1
  fi

  jj --no-pager bookmark set "$default_branch" -r "$layer_rev"
  jj --no-pager git push --remote "$remote" --bookmark "$default_branch"
  sleep 5
  jj --no-pager git fetch --remote "$remote"
  echo "Landed PR #${pr_nums[$i]} onto $default_branch ($cur_sha)."
done

if [ "${#created_bookmarks[@]}" -gt 0 ]; then
  for bm in "${created_bookmarks[@]}"; do
    jj --no-pager bookmark forget "$bm"
  done
  created_bookmarks=()
fi
