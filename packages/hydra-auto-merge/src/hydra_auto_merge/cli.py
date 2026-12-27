"""Poll GitHub PRs and fast-forward YubiKey-signed single-commit PRs after Hydra CI passes."""

from __future__ import annotations

import argparse
import base64
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable

DEFAULT_API_BASE = "https://api.github.com"


@dataclass
class PollState:
    pulls_etag: str | None = None
    cached_pulls: list[dict] = field(default_factory=list)
    skipped: dict[int, tuple[str, str]] = field(default_factory=dict)
    waiting_for_creds_logged: bool = False
    watching_logged: bool = False


class GitHubAPIError(RuntimeError):
    def __init__(self, status: int, message: str) -> None:
        super().__init__(f"GitHub API HTTP {status}: {message}")
        self.status = status


class GitHubClient:
    def __init__(self, token: str, api_base: str = DEFAULT_API_BASE) -> None:
        self.token = token
        self.api_base = api_base.rstrip("/")

    def request(
        self,
        method: str,
        path: str,
        *,
        body: dict | None = None,
        if_none_match: str | None = None,
    ) -> tuple[int, object | None, dict[str, str]]:
        headers = {
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {self.token}",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": "hydra-auto-merge",
        }
        if if_none_match:
            headers["If-None-Match"] = if_none_match
        data = None
        if body is not None:
            data = json.dumps(body).encode("utf-8")
            headers["Content-Type"] = "application/json"

        req = urllib.request.Request(
            f"{self.api_base}{path}",
            data=data,
            method=method,
            headers=headers,
        )
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                raw = resp.read().decode("utf-8")
                parsed = json.loads(raw) if raw else None
                resp_headers = {k.lower(): v for k, v in resp.headers.items()}
                return resp.status, parsed, resp_headers
        except urllib.error.HTTPError as exc:
            if exc.code == 304:
                return 304, None, {k.lower(): v for k, v in exc.headers.items()}
            detail = exc.read().decode("utf-8", errors="replace").strip()
            raise GitHubAPIError(exc.code, detail) from exc


def fetch_app_token(
    *,
    github_app_dir: str,
    app_id: str | None = None,
    installation_id: str | None = None,
    private_key: str | None = None,
) -> str | None:
    cmd = [
        "github-app-token",
        "token",
        "--optional",
        "--config-dir",
        github_app_dir,
    ]
    if app_id:
        cmd.extend(["--app-id", app_id])
    if installation_id:
        cmd.extend(["--installation-id", installation_id])
    if private_key:
        cmd.extend(["--private-key", private_key])
    proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
    token = proc.stdout.strip()
    return token or None


def _git_auth_env(token: str) -> dict[str, str]:
    basic = base64.b64encode(f"x-access-token:{token}".encode("utf-8")).decode("ascii")
    env = os.environ.copy()
    env.update(
        {
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_TERMINAL_PROMPT": "0",
            "GIT_CONFIG_COUNT": "1",
            "GIT_CONFIG_KEY_0": "http.https://github.com/.extraHeader",
            "GIT_CONFIG_VALUE_0": f"Authorization: Basic {basic}",
        }
    )
    return env


def _parse_commit_parents(raw_commit: str) -> list[str]:
    header = raw_commit.split("\n\n", 1)[0]
    return [
        line.split()[1]
        for line in header.splitlines()
        if line.startswith("parent ")
    ]


def verify_pr_commit(
    *,
    repo: str,
    pr_num: int,
    head_sha: str,
    main_sha: str,
    allowed_signers: Path,
    token: str,
    clone_url: str | None = None,
) -> tuple[str, str]:
    """Fetch PR head into a temporary bare repo and verify linearity + SSH signature.

    Returns ("ok", "") on success, or (reason_key, human_message) on rejection.
    """
    remote_url = clone_url or f"https://github.com/{repo}.git"
    env = _git_auth_env(token) if clone_url is None else {
        **os.environ,
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0",
    }

    with tempfile.TemporaryDirectory(prefix="hydra-auto-merge-") as tmp_dir:
        repo_dir = Path(tmp_dir) / "repo.git"
        subprocess.run(
            ["git", "init", "--bare", "-q", str(repo_dir)],
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            check=True,
        )
        fetch = subprocess.run(
            [
                "git",
                "-C",
                str(repo_dir),
                "fetch",
                "-q",
                "--depth=1",
                "--filter=blob:none",
                "--no-tags",
                remote_url,
                f"refs/pull/{pr_num}/head",
            ],
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            check=False,
        )
        if fetch.returncode != 0:
            raise RuntimeError(f"git fetch failed for PR #{pr_num}: {fetch.stderr.strip()}")

        fetched_sha = subprocess.check_output(
            ["git", "-C", str(repo_dir), "rev-parse", "FETCH_HEAD"],
            env=env,
            text=True,
        ).strip()
        if fetched_sha != head_sha:
            return (
                "sha_mismatch",
                f"PR #{pr_num}: FETCH_HEAD {fetched_sha[:12]} != expected {head_sha[:12]}",
            )

        raw_commit = subprocess.check_output(
            ["git", "-C", str(repo_dir), "cat-file", "-p", head_sha],
            env=env,
            text=True,
        )
        parents = _parse_commit_parents(raw_commit)
        if len(parents) != 1:
            return (
                "invalid_parents",
                f"PR #{pr_num} ({head_sha[:12]}): expected 1 parent, found {len(parents)}",
            )
        if parents[0] != main_sha:
            return (
                f"outdated:{main_sha}",
                f"PR #{pr_num} ({head_sha[:12]}): parent {parents[0][:12]} != base {main_sha[:12]}; rebase & re-sign required",
            )

        verify = subprocess.run(
            [
                "git",
                "-C",
                str(repo_dir),
                "-c",
                "gpg.format=ssh",
                "-c",
                f"gpg.ssh.allowedSignersFile={allowed_signers}",
                "verify-commit",
                head_sha,
            ],
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            check=False,
        )
        if verify.returncode != 0:
            return (
                "unsigned",
                f"PR #{pr_num} ({head_sha[:12]}): commit is unsigned or not signed by an allowed key; skipping",
            )

    return "ok", ""


def _has_required_success(status_payload: object, required_context: str) -> bool:
    if not isinstance(status_payload, dict):
        return False
    statuses = status_payload.get("statuses")
    if not isinstance(statuses, list):
        return False
    matches = [
        item
        for item in statuses
        if isinstance(item, dict) and item.get("context") == required_context
    ]
    return bool(matches) and all(item.get("state") == "success" for item in matches)


def run_once(
    *,
    client: GitHubClient,
    state: PollState,
    repo: str,
    base: str,
    required_context: str,
    allowed_signers: Path,
    verifier: Callable[..., tuple[str, str]] = verify_pr_commit,
    log: Callable[[str], None] | None = None,
) -> int:
    """Execute one poll cycle. Returns the number of PRs fast-forwarded."""
    emit = log or (lambda msg: print(msg, flush=True))
    encoded_base = urllib.parse.quote(base, safe="")
    status, payload, headers = client.request(
        "GET",
        f"/repos/{repo}/pulls?state=open&base={encoded_base}&per_page=100",
        if_none_match=state.pulls_etag,
    )
    if status == 200:
        if not isinstance(payload, list):
            raise RuntimeError("Unexpected /pulls payload type")
        state.cached_pulls = payload
        state.pulls_etag = headers.get("etag")
        open_nums = {
            pr["number"] for pr in payload if isinstance(pr, dict) and "number" in pr
        }
        state.skipped = {
            num: entry for num, entry in state.skipped.items() if num in open_nums
        }
    elif status != 304:
        raise RuntimeError(f"Unexpected HTTP status {status} from /pulls")

    merged = 0
    for pr in state.cached_pulls:
        if not isinstance(pr, dict):
            continue
        if pr.get("draft") or pr.get("state") != "open":
            continue
        base_info = pr.get("base") or {}
        head_info = pr.get("head") or {}
        if base_info.get("ref") != base:
            continue
        pr_num = pr.get("number")
        head_sha = head_info.get("sha")
        if not isinstance(pr_num, int) or not isinstance(head_sha, str):
            continue

        cached_skip = state.skipped.get(pr_num)
        if cached_skip and cached_skip[0] == head_sha and cached_skip[1] in {
            "unsigned",
            "invalid_parents",
        }:
            continue

        _, status_payload, _ = client.request(
            "GET",
            f"/repos/{repo}/commits/{head_sha}/status",
        )
        if not _has_required_success(status_payload, required_context):
            continue

        _, full_pr, _ = client.request("GET", f"/repos/{repo}/pulls/{pr_num}")
        if not isinstance(full_pr, dict):
            continue
        if (
            full_pr.get("state") != "open"
            or full_pr.get("draft")
            or (full_pr.get("base") or {}).get("ref") != base
        ):
            continue
        if (full_pr.get("head") or {}).get("sha") != head_sha:
            continue

        ref_path = urllib.parse.quote(base, safe="/")
        _, ref_payload, _ = client.request(
            "GET",
            f"/repos/{repo}/git/ref/heads/{ref_path}",
        )
        main_sha = ((ref_payload or {}).get("object") or {}).get("sha") if isinstance(ref_payload, dict) else None
        if not isinstance(main_sha, str) or not main_sha:
            raise RuntimeError(f"Could not resolve HEAD SHA for {base}")

        if full_pr.get("commits") != 1:
            multi_key = f"multi_commit:{main_sha}"
            if cached_skip != (head_sha, multi_key):
                emit(
                    f"PR #{pr_num} ({head_sha[:12]}): expected 1 commit, "
                    f"found {full_pr.get('commits')}; skipping"
                )
            state.skipped[pr_num] = (head_sha, multi_key)
            continue

        if cached_skip == (head_sha, f"outdated:{main_sha}"):
            continue

        reason, message = verifier(
            repo=repo,
            pr_num=pr_num,
            head_sha=head_sha,
            main_sha=main_sha,
            allowed_signers=allowed_signers,
            token=client.token,
        )
        if reason != "ok":
            emit(message)
            state.skipped[pr_num] = (head_sha, reason)
            continue

        try:
            client.request(
                "PATCH",
                f"/repos/{repo}/git/refs/heads/{ref_path}",
                body={"sha": head_sha, "force": False},
            )
        except GitHubAPIError as exc:
            if exc.status == 422:
                emit(
                    f"Warning: fast-forward rejected for PR #{pr_num} "
                    f"({head_sha[:12]}): {exc}"
                )
                state.pulls_etag = None
                continue
            raise

        emit(f"Fast-forwarded {repo} {base} to {head_sha[:12]} for PR #{pr_num}")
        state.pulls_etag = None
        state.skipped.pop(pr_num, None)
        merged += 1

    return merged


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="hydra-auto-merge",
        description="Auto-fast-forward YubiKey-signed single-commit PRs after Hydra CI passes",
    )
    parser.add_argument("--repo", default="sebastianrasor/nix-config")
    parser.add_argument("--base", default="main")
    parser.add_argument("--required-context", default="ci/hydra:required")
    parser.add_argument("--allowed-signers", required=True, type=Path)
    parser.add_argument("--poll-interval", type=int, default=20)
    parser.add_argument("--github-app-dir", default="/var/lib/hydra/github-app")
    parser.add_argument("--app-id")
    parser.add_argument("--installation-id")
    parser.add_argument("--private-key")
    parser.add_argument("--api-base", default=DEFAULT_API_BASE)
    parser.add_argument("--once", action="store_true")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    state = PollState()

    while True:
        try:
            token = fetch_app_token(
                github_app_dir=args.github_app_dir,
                app_id=args.app_id,
                installation_id=args.installation_id,
                private_key=args.private_key,
            )
            if token is None:
                state.watching_logged = False
                if not state.waiting_for_creds_logged:
                    print(
                        f"Waiting for GitHub App credentials in {args.github_app_dir}",
                        flush=True,
                    )
                    state.waiting_for_creds_logged = True
            else:
                state.waiting_for_creds_logged = False
                if not state.watching_logged:
                    print(
                        f"Watching {args.repo} (base={args.base}, interval={args.poll_interval}s)",
                        flush=True,
                    )
                    state.watching_logged = True
                client = GitHubClient(token, api_base=args.api_base)
                run_once(
                    client=client,
                    state=state,
                    repo=args.repo,
                    base=args.base,
                    required_context=args.required_context,
                    allowed_signers=args.allowed_signers,
                )
        except Exception as exc:
            print(f"hydra-auto-merge: poll error: {exc}", file=sys.stderr, flush=True)

        if args.once:
            return 0
        time.sleep(args.poll_interval)


if __name__ == "__main__":
    raise SystemExit(main())
