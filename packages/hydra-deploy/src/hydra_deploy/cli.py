"""Publish NixOS deployments from Hydra to GitHub Deployments and Check Runs via NATS."""

from __future__ import annotations

import argparse
import hashlib
import html
import json
import os
import re
import select
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Callable

DEFAULT_API_BASE = "https://api.github.com"
DEFAULT_REPO = "sebastianrasor/nix-config"
DEFAULT_QUEUED_TIMEOUT_SECONDS = 900
TIMEOUT_CHECK_INTERVAL_SECONDS = 30
MAX_CHECK_OUTPUT_TEXT_CHARS = 60000
MAX_DIFF_SECTION_CHARS = 58000

UUID_RE = re.compile(r"^[0-9a-fA-F]{8}-(?:[0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12}$")
SHA40_RE = re.compile(r"^[0-9a-fA-F]{40}$")
FLAKE_REV_RE = re.compile(r"(?P<rev>[0-9a-f]{40})")
HOST_META_KEY_RE = re.compile(r"^host_[A-Za-z0-9._-]+$")
SAFE_HOST_RE = re.compile(r"^[A-Za-z0-9._-]+$")
SAFE_DEP_ID_RE = re.compile(r"^[0-9]+$")
ANSI_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
TRANSIENT_HTTP_STATUSES = {500, 502, 503, 504}


def strip_ansi(text: str) -> str:
    """Remove ANSI escape sequences from command output."""
    return ANSI_RE.sub("", text)


def markdown_code_block(content: str, lang: str = "text") -> str:
    """Wrap content in a Markdown fenced code block safe against embedded backticks."""
    longest = max((len(match) for match in re.findall(r"`+", content)), default=0)
    fence = "`" * max(3, longest + 1)
    return f"{fence}{lang}\n{content}\n{fence}"


def _safe_http_url(url: Any) -> str | None:
    if isinstance(url, str) and url.startswith(("https://", "http://")):
        return url
    return None


def truncate_description(text: str, limit: int = 140) -> str:
    """Normalize text to a single line within GitHub's 140-character description limit."""
    clean = " ".join(text.split())
    if len(clean) <= limit:
        return clean
    if limit <= 3:
        return clean[:limit]
    return clean[: limit - 3] + "..."


def tail_chars(text: str, limit: int) -> str:
    """Keep the trailing portion of text when it exceeds limit characters."""
    if len(text) <= limit:
        return text
    prefix = "... (truncated)\n"
    keep = max(0, limit - len(prefix))
    return prefix + text[-keep:] if keep else text[-limit:]


def short_store_hash(store_path: str) -> str:
    """Return the first 8 characters of a Nix store path hash."""
    prefix = "/nix/store/"
    rest = store_path[len(prefix) :] if store_path.startswith(prefix) else store_path
    token = rest.split("-", 1)[0]
    return token[:8] if token else store_path[:8]


def detect_runlog_uuid(fd_path: str = "/proc/self/fd/1") -> str | None:
    """Extract Hydra's RunCommand log UUID when stdout points directly at its log file."""
    try:
        target = os.readlink(fd_path)
    except OSError:
        return None
    name = os.path.basename(target)
    return name if UUID_RE.match(name) else None


def build_runlog_url(
    hydra_url: str,
    req_build_id: int | str,
    runlog_uuid: str | None,
) -> str:
    """Build the URL for Hydra's RunCommand log viewer or its fallback tab."""
    base = hydra_url.rstrip("/")
    if runlog_uuid:
        return f"{base}/build/{req_build_id}/runcommandlog/{runlog_uuid}"
    return f"{base}/build/{req_build_id}#tabs-runcommandlogs"


def format_duration(seconds: int | float | None) -> str:
    """Format an elapsed duration concisely (e.g. 17s, 2m 5s)."""
    if seconds is None:
        return ""
    total = max(0, int(round(seconds)))
    if total < 60:
        return f"{total}s"
    minutes, rem = divmod(total, 60)
    if minutes < 60:
        return f"{minutes}m {rem}s" if rem else f"{minutes}m"
    hours, minutes = divmod(minutes, 60)
    return f"{hours}h {minutes}m" if minutes else f"{hours}h"


def utc_now_iso(now: float | None = None) -> str:
    """Format an epoch timestamp as ISO-8601 UTC."""
    ts = time.time() if now is None else now
    return datetime.fromtimestamp(ts, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _parse_int(value: Any) -> int | None:
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        return value
    if isinstance(value, str) and value.isdigit():
        return int(value)
    return None


def _is_sha40(value: Any) -> bool:
    return isinstance(value, str) and bool(SHA40_RE.match(value))


def _default_log(msg: str) -> None:
    print(msg, flush=True)


class GitHubAPIError(RuntimeError):
    def __init__(self, status: int, message: str) -> None:
        super().__init__(f"GitHub API HTTP {status}: {message}")
        self.status = status


class TokenProvider:
    """Mint and refresh GitHub App installation tokens via github-app-token."""

    def __init__(
        self,
        *,
        github_app_dir: str = "/var/lib/hydra/github-app",
        app_id: str | None = None,
        installation_id: str | None = None,
        private_key: str | None = None,
    ) -> None:
        self.github_app_dir = github_app_dir
        self.app_id = app_id
        self.installation_id = installation_id
        self.private_key = private_key

    def get_token(self, *, force_refresh: bool = False) -> str:
        cmd = [
            "github-app-token",
            "token",
            "--config-dir",
            self.github_app_dir,
        ]
        if force_refresh:
            cmd.append("--force-refresh")
        if self.app_id:
            cmd.extend(["--app-id", self.app_id])
        if self.installation_id:
            cmd.extend(["--installation-id", self.installation_id])
        if self.private_key:
            cmd.extend(["--private-key", self.private_key])
        proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
        token = proc.stdout.strip()
        if not token:
            raise RuntimeError("github-app-token returned an empty token")
        return token


class GitHubClient:
    """Minimal stdlib GitHub REST client for Deployments and Check Runs."""

    def __init__(
        self,
        token_provider: TokenProvider | Callable[..., str],
        *,
        api_base: str = DEFAULT_API_BASE,
        sleep_fn: Callable[[float], None] = time.sleep,
    ) -> None:
        self._token_provider = token_provider
        self.api_base = api_base.rstrip("/")
        self._sleep = sleep_fn
        self._token: str | None = None

    def _get_token(self, *, force_refresh: bool = False) -> str:
        if force_refresh or self._token is None:
            if hasattr(self._token_provider, "get_token"):
                self._token = self._token_provider.get_token(
                    force_refresh=force_refresh
                )
            else:
                self._token = self._token_provider(force_refresh=force_refresh)
        return self._token

    def request(
        self,
        method: str,
        path: str,
        *,
        body: dict[str, Any] | None = None,
    ) -> Any:
        data = json.dumps(body).encode("utf-8") if body is not None else None
        refreshed = False
        backoff = (1.0, 2.0)

        attempt = 0
        while True:
            token = self._get_token(force_refresh=False)
            headers = {
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {token}",
                "X-GitHub-Api-Version": "2022-11-28",
                "User-Agent": "hydra-deploy",
            }
            if data is not None:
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
                    return json.loads(raw) if raw else None
            except urllib.error.HTTPError as exc:
                if exc.code == 401 and not refreshed:
                    refreshed = True
                    self._token = None
                    self._get_token(force_refresh=True)
                    continue
                detail = exc.read().decode("utf-8", errors="replace").strip()
                if exc.code in TRANSIENT_HTTP_STATUSES and attempt < len(backoff):
                    self._sleep(backoff[attempt])
                    attempt += 1
                    continue
                raise GitHubAPIError(exc.code, detail) from exc
            except (urllib.error.URLError, TimeoutError, OSError):
                if attempt < len(backoff):
                    self._sleep(backoff[attempt])
                    attempt += 1
                    continue
                raise

    def create_deployment(
        self,
        repo: str,
        *,
        ref: str,
        environment: str,
        description: str,
    ) -> int:
        payload = {
            "ref": ref,
            "environment": environment,
            "auto_merge": False,
            "required_contexts": [],
            "description": truncate_description(description),
        }
        res = self.request("POST", f"/repos/{repo}/deployments", body=payload)
        dep_id = _parse_int(res.get("id") if isinstance(res, dict) else None)
        if dep_id is None:
            raise RuntimeError(f"GitHub create_deployment returned invalid id: {res!r}")
        return dep_id

    def get_latest_deployment_status(
        self,
        repo: str,
        deployment_id: int,
    ) -> tuple[str | None, str | None]:
        res = self.request(
            "GET",
            f"/repos/{repo}/deployments/{deployment_id}/statuses?per_page=100",
        )
        if not isinstance(res, list) or not res:
            return None, None
        latest = max(
            (item for item in res if isinstance(item, dict) and "id" in item),
            key=lambda item: int(item["id"]),
            default=None,
        )
        if latest is None:
            return None, None
        state = latest.get("state")
        description = latest.get("description")
        return (
            state if isinstance(state, str) else None,
            description if isinstance(description, str) else None,
        )

    def create_deployment_status(
        self,
        repo: str,
        deployment_id: int,
        *,
        state: str,
        description: str,
        log_url: str | None = None,
        environment_url: str | None = None,
        auto_inactive: bool | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "state": state,
            "description": truncate_description(description),
        }
        if log_url:
            payload["log_url"] = log_url
        if environment_url:
            payload["environment_url"] = environment_url
        if auto_inactive is not None:
            payload["auto_inactive"] = auto_inactive
        res = self.request(
            "POST",
            f"/repos/{repo}/deployments/{deployment_id}/statuses",
            body=payload,
        )
        return res if isinstance(res, dict) else {}

    def create_check_run(
        self,
        repo: str,
        *,
        name: str,
        head_sha: str,
        status: str,
        conclusion: str | None = None,
        details_url: str | None = None,
        external_id: str | None = None,
        started_at: str | None = None,
        completed_at: str | None = None,
        output: dict[str, Any] | None = None,
    ) -> int:
        payload: dict[str, Any] = {
            "name": name,
            "head_sha": head_sha,
            "status": status,
        }
        if conclusion is not None:
            payload["conclusion"] = conclusion
        if details_url:
            payload["details_url"] = details_url
        if external_id is not None:
            payload["external_id"] = external_id
        if started_at:
            payload["started_at"] = started_at
        if completed_at:
            payload["completed_at"] = completed_at
        if output is not None:
            payload["output"] = output
        res = self.request("POST", f"/repos/{repo}/check-runs", body=payload)
        check_id = _parse_int(res.get("id") if isinstance(res, dict) else None)
        if check_id is None:
            raise RuntimeError(f"GitHub create_check_run returned invalid id: {res!r}")
        return check_id

    def update_check_run(
        self,
        repo: str,
        check_run_id: int,
        *,
        status: str | None = None,
        conclusion: str | None = None,
        details_url: str | None = None,
        completed_at: str | None = None,
        output: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {}
        if status is not None:
            payload["status"] = status
        if conclusion is not None:
            payload["conclusion"] = conclusion
        if details_url:
            payload["details_url"] = details_url
        if completed_at:
            payload["completed_at"] = completed_at
        if output is not None:
            payload["output"] = output
        res = self.request(
            "PATCH",
            f"/repos/{repo}/check-runs/{check_run_id}",
            body=payload,
        )
        return res if isinstance(res, dict) else {}


class NatsKV:
    """Thin wrapper around the nats CLI for JetStream KV buckets."""

    def __init__(
        self,
        server_url: str,
        *,
        sleep_fn: Callable[[float], None] = time.sleep,
    ) -> None:
        self.server_url = server_url
        self._sleep = sleep_fn

    def _run(
        self,
        args: list[str],
        *,
        stdin_text: str | None = None,
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["nats", f"--server={self.server_url}", *args],
            input=stdin_text,
            capture_output=True,
            text=True,
            check=False,
        )

    def ensure_bucket(
        self,
        bucket: str,
        *,
        max_value_size: int | None = None,
        max_bucket_size: int | None = None,
        retries: int = 15,
    ) -> None:
        add_args = ["kv", "add", bucket, "--storage=file", "--history=1"]
        if max_value_size is not None:
            add_args.append(f"--max-value-size={max_value_size}")
        if max_bucket_size is not None:
            add_args.append(f"--max-bucket-size={max_bucket_size}")

        for attempt in range(retries):
            if self._run(["kv", "info", bucket]).returncode == 0:
                return
            if self._run(add_args).returncode == 0:
                return
            if self._run(["kv", "info", bucket]).returncode == 0:
                return
            if attempt + 1 < retries:
                self._sleep(2.0)
        raise RuntimeError(f"Failed to ensure NATS KV bucket {bucket!r}")

    def ensure_all_buckets(self) -> None:
        self.ensure_bucket("configs")
        self.ensure_bucket("status")
        self.ensure_bucket(
            "deploy_meta",
            max_value_size=65536,
            max_bucket_size=16777216,
        )
        self.ensure_bucket(
            "deploy_logs",
            max_value_size=262144,
            max_bucket_size=33554432,
        )

    def get(self, bucket: str, key: str) -> str | None:
        proc = self._run(["kv", "get", bucket, key, "--raw"])
        if proc.returncode != 0:
            return None
        return proc.stdout.rstrip("\n")

    def get_json(self, bucket: str, key: str) -> dict[str, Any] | None:
        raw = self.get(bucket, key)
        if not raw:
            return None
        try:
            parsed = json.loads(raw)
        except json.JSONDecodeError:
            return None
        return parsed if isinstance(parsed, dict) else None

    def put(
        self,
        bucket: str,
        key: str,
        value: str,
        *,
        retries: int = 15,
    ) -> bool:
        for attempt in range(retries):
            if self._run(["kv", "put", bucket, key], stdin_text=value).returncode == 0:
                return True
            if attempt + 1 < retries:
                self._sleep(2.0)
        return False

    def put_json(
        self,
        bucket: str,
        key: str,
        data: dict[str, Any],
        *,
        retries: int = 15,
    ) -> bool:
        payload = json.dumps(data, separators=(",", ":")) + "\n"
        return self.put(bucket, key, payload, retries=retries)

    def list_host_meta_keys(self) -> list[str]:
        proc = self._run(["kv", "ls", "deploy_meta"])
        if proc.returncode != 0:
            return []
        keys: list[str] = []
        for line in proc.stdout.splitlines():
            candidate = line.strip()
            if HOST_META_KEY_RE.match(candidate):
                keys.append(candidate)
        return keys


def fetch_hydra_json(
    url: str,
    *,
    retries: int = 5,
    sleep_fn: Callable[[float], None] = time.sleep,
) -> Any:
    """Fetch JSON from Hydra's local HTTP API with simple connection retries."""
    last_exc: Exception | None = None
    for attempt in range(retries):
        req = urllib.request.Request(url, headers={"Accept": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                return json.loads(resp.read().decode("utf-8"))
        except (urllib.error.URLError, TimeoutError, OSError, json.JSONDecodeError) as exc:
            last_exc = exc
            if attempt + 1 < retries:
                sleep_fn(2.0)
    assert last_exc is not None
    raise last_exc


def verify_commit_signature(
    *,
    repo: str,
    rev: str,
    allowed_signers: Path,
    clone_url: str | None = None,
    sleep_fn: Callable[[float], None] = time.sleep,
) -> None:
    """Fetch rev into a bare temp repo and verify its SSH signature."""
    remote_url = clone_url or f"https://github.com/{repo}.git"
    env = {
        **os.environ,
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0",
    }
    with tempfile.TemporaryDirectory(prefix="hydra-deploy-verify-") as tmp_dir:
        repo_dir = Path(tmp_dir) / "repo.git"
        subprocess.run(
            ["git", "init", "--bare", "-q", str(repo_dir)],
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            check=True,
        )
        fetched = False
        for attempt in range(3):
            proc = subprocess.run(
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
                    rev,
                ],
                env=env,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode == 0:
                fetched = True
                break
            if attempt < 2:
                sleep_fn(2.0)
        if not fetched:
            raise RuntimeError(
                f"Refusing to deploy commit {rev}: failed to fetch commit for signature verification"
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
                rev,
            ],
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            check=False,
        )
        if verify.returncode != 0:
            raise RuntimeError(
                f"Refusing to deploy commit {rev}: missing or untrusted SSH signature"
            )


def extract_host_builds(builds_json: Any) -> list[dict[str, Any]]:
    """Return successful nixosConfigurations builds sorted with carbon last."""
    if not isinstance(builds_json, list):
        return []
    result: list[dict[str, Any]] = []
    for item in builds_json:
        if not isinstance(item, dict):
            continue
        if item.get("buildstatus") != 0:
            continue
        job = item.get("job")
        if not isinstance(job, str) or not job.startswith("nixosConfigurations."):
            continue
        out_path = (
            ((item.get("buildoutputs") or {}).get("out") or {}).get("path")
            if isinstance(item.get("buildoutputs"), dict)
            else None
        )
        if not isinstance(out_path, str) or not out_path.startswith("/nix/store/"):
            continue
        build_id = _parse_int(item.get("id"))
        if build_id is None:
            continue
        host = job[len("nixosConfigurations.") :]
        result.append(
            {
                "host": host,
                "build_id": build_id,
                "store_path": out_path,
            }
        )
    result.sort(key=lambda b: (b["host"] == "carbon", b["host"]))
    return result


def parse_config_value(raw: str | None) -> tuple[str | None, int | None]:
    """Parse configs/<host> value '<store_path> [deployment_id [build_id]]'."""
    if not raw:
        return None, None
    parts = raw.strip().split()
    if not parts:
        return None, None
    store_path = parts[0]
    dep_id = _parse_int(parts[1]) if len(parts) >= 2 else None
    return store_path, dep_id


def parse_status_line(line: str) -> tuple[str, str, int | None, int | None] | None:
    """Parse status/<host> value '<state> <store_path> [deployment_id [build_id]]'."""
    parts = line.strip().split()
    if len(parts) < 3:
        return None
    state, store_path = parts[0], parts[1]
    deployment_id = _parse_int(parts[2])
    build_id = _parse_int(parts[3]) if len(parts) >= 4 else None
    return state, store_path, deployment_id, build_id


def format_status_description(
    *,
    gh_state: str,
    phase: str | None,
    host: str | None,
    store_path: str,
    duration_seconds: int | float | None = None,
) -> str:
    """Build a concise, <=140-character description for a GitHub deployment status."""
    short_hash = short_store_hash(store_path)
    target = f" on {host}" if host else ""
    dur = format_duration(duration_seconds)

    if gh_state == "in_progress":
        if phase == "waiting_for_peers":
            text = "Waiting for peers to finish deploying"
        elif phase == "realising":
            text = f"Realising closure{target}"
        elif phase == "switching":
            text = f"Running nixos-rebuild switch{target}"
        else:
            text = f"Deploying {short_hash}{target}"
    elif gh_state == "success":
        if phase == "succeeded":
            suffix = f" ({dur})" if dur else ""
            text = f"Activated {short_hash}{target}{suffix}"
        else:
            text = f"Active: {short_hash}{target}"
    elif gh_state == "failure":
        if phase == "failed_realise":
            text = f"Failed to realise closure{target}"
        elif phase == "failed_switch":
            text = f"nixos-rebuild switch failed{target}"
        else:
            text = f"Deployment failed{target}"
    else:
        text = f"{gh_state}: {short_hash}{target}"
    return truncate_description(text)


def _format_links_markdown(
    meta: dict[str, Any],
    *,
    switch_log_url: str | None = None,
) -> list[str]:
    links: list[str] = []
    env_url = meta.get("environment_url")
    log_url = meta.get("log_url")
    if isinstance(env_url, str) and env_url:
        links.append(f"[Hydra Build]({env_url})")
    if isinstance(log_url, str) and log_url:
        links.append(f"[Hydra RunCommand Log]({log_url})")
    if isinstance(switch_log_url, str) and switch_log_url:
        links.append(f"[Deploy Switch Log (Tailscale)]({switch_log_url})")
    return links


def format_queued_check_output(meta: dict[str, Any]) -> dict[str, str]:
    """Format the initial queued Check Run output."""
    host = str(meta.get("host") or "")
    store_path = str(meta.get("store_path") or "")
    short_hash = short_store_hash(store_path)
    links = _format_links_markdown(meta)
    lines = [
        f"- **Host:** `{host}`",
        "- **Status:** Queued",
        f"- **Store path:** `{store_path}`",
    ]
    if links:
        lines.append(f"- **Links:** {' · '.join(links)}")
    return {
        "title": truncate_description(f"Queued for {host} ({short_hash})", limit=255),
        "summary": "\n".join(lines),
    }


def format_check_output(
    *,
    meta: dict[str, Any],
    gh_state: str,
    log_data: dict[str, Any] | None,
    resumed_from_timeout: bool = False,
    switch_log_url: str | None = None,
) -> dict[str, str]:
    """Format Markdown Check Run output with closure diff (never raw switch logs)."""
    host = str(meta.get("host") or "")
    store_path = str((log_data or {}).get("store_path") or meta.get("store_path") or "")
    prev_path = str((log_data or {}).get("previous_path") or "")
    phase = (log_data or {}).get("phase")
    started_at = _parse_int((log_data or {}).get("started_at"))
    finished_at = _parse_int((log_data or {}).get("finished_at"))
    duration = (
        (finished_at - started_at)
        if started_at is not None and finished_at is not None and finished_at >= started_at
        else None
    )

    title = format_status_description(
        gh_state=gh_state,
        phase=phase if isinstance(phase, str) else None,
        host=host or None,
        store_path=store_path,
        duration_seconds=duration,
    )

    status_label = {
        "in_progress": "In progress",
        "success": "Succeeded",
        "failure": "Failed",
    }.get(gh_state, gh_state)

    summary_lines = [
        f"- **Host:** `{host}`",
        f"- **Status:** {status_label}",
    ]
    if isinstance(phase, str) and phase:
        summary_lines.append(f"- **Phase:** `{phase}`")
    if duration is not None:
        summary_lines.append(f"- **Duration:** {format_duration(duration)}")
    if store_path:
        summary_lines.append(f"- **Store path:** `{store_path}`")
    if prev_path:
        summary_lines.append(f"- **Previous path:** `{prev_path}`")
    links = _format_links_markdown(meta, switch_log_url=switch_log_url)
    if links:
        summary_lines.append(f"- **Links:** {' · '.join(links)}")
    if resumed_from_timeout:
        summary_lines.append(
            "\n> Resumed and reported status after an earlier offline timeout."
        )

    note = (
        f"\n\n_Full deploy switch logs are available privately on Tailscale: "
        f"[Deploy Switch Log]({switch_log_url})._"
        if switch_log_url
        else ""
    )

    raw_diff = (log_data or {}).get("diff")
    if isinstance(raw_diff, str):
        clean_diff = tail_chars(strip_ansi(raw_diff).strip(), MAX_DIFF_SECTION_CHARS)
        diff_block = (
            markdown_code_block(clean_diff, "text")
            if clean_diff
            else "_No package changes._"
        )
    else:
        diff_block = "_Unavailable._"

    text = f"### Closure diff\n\n{diff_block}{note}"
    if len(text) > MAX_CHECK_OUTPUT_TEXT_CHARS and isinstance(raw_diff, str):
        overhead = len(f"### Closure diff\n\n{note}\n\n````text\n\n````")
        allowed_diff = max(0, MAX_CHECK_OUTPUT_TEXT_CHARS - overhead)
        trimmed_diff = tail_chars(strip_ansi(raw_diff).strip(), allowed_diff)
        diff_block = (
            markdown_code_block(trimmed_diff, "text")
            if trimmed_diff
            else "_Truncated._"
        )
        text = f"### Closure diff\n\n{diff_block}{note}"
        if len(text) > MAX_CHECK_OUTPUT_TEXT_CHARS:
            text = tail_chars(text, MAX_CHECK_OUTPUT_TEXT_CHARS)

    return {
        "title": title,
        "summary": "\n".join(summary_lines),
        "text": text,
    }


def _persist_meta(
    nats: NatsKV,
    meta: dict[str, Any],
    *,
    orig_deployment_id: int,
    update_host: bool = True,
) -> None:
    nats.put_json("deploy_meta", f"dep_{orig_deployment_id}", meta)
    host = meta.get("host")
    if update_host and isinstance(host, str) and host:
        current = nats.get_json("deploy_meta", f"host_{host}")
        if current is None or _parse_int(current.get("deployment_id")) == orig_deployment_id:
            nats.put_json("deploy_meta", f"host_{host}", meta)


def _supersede_previous_queued(
    *,
    gh: GitHubClient,
    nats: NatsKV,
    repo: str,
    host: str,
    prev_dep_id: int | None,
    new_rev: str,
    now_iso: str,
    log: Callable[[str], None],
) -> None:
    prev_meta = nats.get_json("deploy_meta", f"host_{host}")
    if prev_dep_id is not None and (
        prev_meta is None or _parse_int(prev_meta.get("deployment_id")) != prev_dep_id
    ):
        dep_meta = nats.get_json("deploy_meta", f"dep_{prev_dep_id}")
        if dep_meta is not None:
            prev_meta = dep_meta

    target_prev_dep_id: int | None = None
    if prev_meta is not None:
        target_prev_dep_id = _parse_int(prev_meta.get("active_deployment_id")) or _parse_int(
            prev_meta.get("deployment_id")
        )
    if target_prev_dep_id is None:
        target_prev_dep_id = prev_dep_id
    if target_prev_dep_id is None:
        return

    try:
        prev_state, _ = gh.get_latest_deployment_status(repo, target_prev_dep_id)
    except GitHubAPIError as exc:
        log(f"Warning: failed to inspect previous deployment {target_prev_dep_id} for {host}: {exc}")
        return

    if prev_state != "queued":
        return

    new_label = new_rev[:8] if new_rev else "newer build"
    desc = f"Superseded by {new_label}"
    try:
        gh.create_deployment_status(
            repo,
            target_prev_dep_id,
            state="inactive",
            description=desc,
            log_url=prev_meta.get("log_url") if prev_meta else None,
            environment_url=prev_meta.get("environment_url") if prev_meta else None,
        )
    except GitHubAPIError as exc:
        log(f"Warning: failed to mark previous deployment {target_prev_dep_id} inactive: {exc}")

    if (
        prev_meta is not None
        and _parse_int(prev_meta.get("check_run_id")) is not None
        and not prev_meta.get("check_run_completed")
    ):
        check_id = _parse_int(prev_meta["check_run_id"])
        assert check_id is not None
        try:
            gh.update_check_run(
                repo,
                check_id,
                status="completed",
                conclusion="skipped",
                details_url=prev_meta.get("log_url"),
                completed_at=now_iso,
                output={
                    "title": truncate_description(desc),
                    "summary": (
                        f"Deployment for `{host}` was superseded by `{new_label}` "
                        "before the host started switching."
                    ),
                },
            )
            prev_meta["check_run_completed"] = True
            prev_meta["last_check_key"] = "superseded"
            orig_id = _parse_int(prev_meta.get("deployment_id"))
            if orig_id is not None:
                nats.put_json("deploy_meta", f"dep_{orig_id}", prev_meta)
        except GitHubAPIError as exc:
            log(f"Warning: failed to skip previous check run {check_id} for {host}: {exc}")


def run_notify(
    *,
    hydra_json_path: Path,
    hydra_api: str,
    hydra_url: str,
    nats: NatsKV,
    gh: GitHubClient,
    repo: str,
    verify_signature: bool = True,
    allowed_signers: Path | None = None,
    runlog_uuid_override: str | None = None,
    clone_url: str | None = None,
    fetch_json: Callable[[str], Any] = fetch_hydra_json,
    verifier: Callable[..., None] = verify_commit_signature,
    now_fn: Callable[[], float] = time.time,
    log: Callable[[str], None] = _default_log,
    err_log: Callable[[str], None] | None = None,
) -> int:
    """Process a Hydra RunCommand notification and dispatch deployments to NATS and GitHub."""
    emit_err = err_log or (lambda msg: print(msg, file=sys.stderr, flush=True))
    payload = json.loads(hydra_json_path.read_text(encoding="utf-8"))
    if not isinstance(payload, dict):
        return 0
    if payload.get("buildStatus") != 0:
        return 0
    req_build_id = _parse_int(payload.get("build"))
    if req_build_id is None:
        req_build_id = _parse_int(payload.get("id"))
    if req_build_id is None:
        return 0

    hydra_api_base = hydra_api.rstrip("/")
    hydra_web_base = hydra_url.rstrip("/")

    build_info = fetch_json(f"{hydra_api_base}/build/{req_build_id}")
    jobsetevals = build_info.get("jobsetevals") if isinstance(build_info, dict) else None
    eval_ids = [eid for eid in (jobsetevals or []) if isinstance(eid, int)]
    if not eval_ids:
        emit_err(f"Failed to resolve evaluation ID for build {req_build_id}")
        return 1
    eval_id = max(eval_ids)

    rev = ""
    try:
        eval_info = fetch_json(f"{hydra_api_base}/eval/{eval_id}")
        flake = eval_info.get("flake") if isinstance(eval_info, dict) else None
        if isinstance(flake, str):
            match = FLAKE_REV_RE.search(flake)
            if match:
                rev = match.group("rev")
    except Exception:
        rev = ""

    if verify_signature:
        if not rev:
            emit_err(f"Refusing to deploy: could not resolve commit SHA for evaluation {eval_id}")
            return 1
        if allowed_signers is None:
            emit_err("Refusing to deploy: --allowed-signers is required when signature verification is enabled")
            return 1
        try:
            verifier(
                repo=repo,
                rev=rev,
                allowed_signers=allowed_signers,
                clone_url=clone_url,
            )
        except Exception as exc:
            emit_err(str(exc))
            return 1

    runlog_uuid = runlog_uuid_override or detect_runlog_uuid()
    log_url = build_runlog_url(hydra_web_base, req_build_id, runlog_uuid)

    nats.ensure_all_buckets()

    builds_json = fetch_json(f"{hydra_api_base}/eval/{eval_id}/builds")
    host_builds = extract_host_builds(builds_json)

    failed = 0
    for entry in host_builds:
        host = entry["host"]
        build_id = entry["build_id"]
        store_path = entry["store_path"]
        short_hash = short_store_hash(store_path)
        env_url = f"{hydra_web_base}/build/{build_id}"
        now_ts = int(now_fn())
        now_iso = utc_now_iso(now_ts)

        prev_path, prev_dep_id = parse_config_value(nats.get("configs", host))
        if prev_path == store_path:
            log(f"Skipping {host}: {store_path} already published to NATS")
            continue

        _supersede_previous_queued(
            gh=gh,
            nats=nats,
            repo=repo,
            host=host,
            prev_dep_id=prev_dep_id,
            new_rev=rev,
            now_iso=now_iso,
            log=log,
        )

        deployment_id: int | None = None
        try:
            deployment_id = gh.create_deployment(
                repo,
                ref=rev or "main",
                environment=host,
                description=store_path,
            )
        except GitHubAPIError as exc:
            log(f"Warning: failed to create GitHub deployment for {host}: {exc}")

        meta: dict[str, Any] | None = None
        if deployment_id is not None:
            try:
                gh.create_deployment_status(
                    repo,
                    deployment_id,
                    state="queued",
                    description=f"Queued for {host} ({short_hash})",
                    log_url=log_url,
                    environment_url=env_url,
                )
            except GitHubAPIError as exc:
                log(f"Warning: failed to post queued status for {host}: {exc}")

            meta = {
                "host": host,
                "rev": rev,
                "store_path": store_path,
                "build_id": build_id,
                "req_build_id": req_build_id,
                "runlog_uuid": runlog_uuid,
                "log_url": log_url,
                "environment_url": env_url,
                "deployment_id": deployment_id,
                "active_deployment_id": deployment_id,
                "check_run_id": None,
                "check_run_completed": False,
                "last_check_key": "queued",
                "queued_at": now_ts,
                "timed_out": False,
            }

            if _is_sha40(rev):
                try:
                    check_run_id = gh.create_check_run(
                        repo,
                        name=f"deploy/{host}",
                        head_sha=rev,
                        status="queued",
                        details_url=log_url,
                        external_id=str(deployment_id),
                        started_at=now_iso,
                        output=format_queued_check_output(meta),
                    )
                    meta["check_run_id"] = check_run_id
                except GitHubAPIError as exc:
                    log(f"Warning: failed to create check run for {host}: {exc}")

            nats.put_json("deploy_meta", f"dep_{deployment_id}", meta)
            nats.put_json("deploy_meta", f"host_{host}", meta)

        config_value = (
            f"{store_path} {deployment_id} {build_id}\n"
            if deployment_id is not None
            else f"{store_path}\n"
        )
        if not nats.put("configs", host, config_value):
            emit_err(f"Failed to publish {host} -> {store_path} to NATS")
            if deployment_id is not None:
                try:
                    gh.create_deployment_status(
                        repo,
                        deployment_id,
                        state="error",
                        description=f"Failed to publish {short_hash} to NATS",
                        log_url=log_url,
                        environment_url=env_url,
                    )
                except GitHubAPIError as exc:
                    log(f"Warning: failed to post error status for {host}: {exc}")
                if meta is not None and _parse_int(meta.get("check_run_id")) is not None:
                    check_id = _parse_int(meta["check_run_id"])
                    assert check_id is not None
                    try:
                        gh.update_check_run(
                            repo,
                            check_id,
                            status="completed",
                            conclusion="failure",
                            details_url=log_url,
                            completed_at=utc_now_iso(now_fn()),
                            output={
                                "title": truncate_description(
                                    f"Failed to publish {short_hash} on {host}"
                                ),
                                "summary": f"Failed to publish `{store_path}` to NATS KV `configs/{host}`.",
                            },
                        )
                        meta["check_run_completed"] = True
                        meta["last_check_key"] = "publish_error"
                        nats.put_json("deploy_meta", f"dep_{deployment_id}", meta)
                        nats.put_json("deploy_meta", f"host_{host}", meta)
                    except GitHubAPIError as exc:
                        log(f"Warning: failed to update check run {check_id} for {host}: {exc}")
            failed = 1
            continue

        log(
            f"Published {host} -> {store_path} "
            f"(ref={rev or 'main'}, deployment={deployment_id or 'none'})"
        )

    return failed


def _log_fingerprint(log_data: dict[str, Any] | None) -> str:
    if not log_data:
        return ""
    raw = json.dumps(
        {
            "phase": log_data.get("phase"),
            "started_at": log_data.get("started_at"),
            "finished_at": log_data.get("finished_at"),
            "diff_len": len(str(log_data.get("diff") or "")),
            "log_len": len(str(log_data.get("log") or "")),
        },
        sort_keys=True,
    )
    return hashlib.sha256(raw.encode("utf-8")).hexdigest()[:12]


def handle_status_line(
    line: str,
    *,
    gh: GitHubClient,
    nats: NatsKV,
    repo: str,
    hydra_url: str,
    reported: dict[int, tuple[str, str, str]],
    deploy_logs_url: str | None = None,
    now_fn: Callable[[], float] = time.time,
    log: Callable[[str], None] = _default_log,
) -> bool:
    """Process one NATS status/<host> update. Returns True if handled without error."""
    parsed = parse_status_line(line)
    if parsed is None:
        return True
    raw_state, store_path, deployment_id, build_id = parsed
    if deployment_id is None:
        return True

    gh_state = {
        "in_progress": "in_progress",
        "succeeded": "success",
        "failed": "failure",
    }.get(raw_state)
    if gh_state is None:
        return True

    meta = nats.get_json("deploy_meta", f"dep_{deployment_id}")
    host = meta.get("host") if meta and isinstance(meta.get("host"), str) else None
    log_data = nats.get_json("deploy_logs", f"{host}_{deployment_id}") if host else None

    phase = log_data.get("phase") if log_data and isinstance(log_data.get("phase"), str) else None
    fingerprint = _log_fingerprint(log_data)
    dedup_key = (gh_state, phase or "", fingerprint)
    if reported.get(deployment_id) == dedup_key:
        return True

    started_at = _parse_int((log_data or {}).get("started_at"))
    finished_at = _parse_int((log_data or {}).get("finished_at"))
    duration = (
        (finished_at - started_at)
        if started_at is not None and finished_at is not None and finished_at >= started_at
        else None
    )

    description = format_status_description(
        gh_state=gh_state,
        phase=phase,
        host=host,
        store_path=store_path,
        duration_seconds=duration,
    )

    hydra_web_base = hydra_url.rstrip("/")
    log_url: str | None = None
    env_url: str | None = None
    if meta:
        meta_log_url = meta.get("log_url")
        meta_env_url = meta.get("environment_url")
        log_url = meta_log_url if isinstance(meta_log_url, str) and meta_log_url else None
        env_url = meta_env_url if isinstance(meta_env_url, str) and meta_env_url else None
    if log_url is None and build_id is not None:
        log_url = f"{hydra_web_base}/build/{build_id}"
    if env_url is None and meta is not None and build_id is not None:
        env_url = f"{hydra_web_base}/build/{build_id}"

    # Use original deployment_id so the URL matches the NATS deploy_logs key
    # even after an HTTP 422 replacement deployment.
    switch_log_url: str | None = (
        f"{deploy_logs_url.rstrip('/')}/{host}/{deployment_id}"
        if deploy_logs_url and host and log_data is not None
        else None
    )
    effective_log_url = switch_log_url or log_url

    active_dep_id = (
        _parse_int(meta.get("active_deployment_id")) or deployment_id
        if meta is not None
        else deployment_id
    )
    was_timed_out = bool(meta and meta.get("timed_out"))
    meta_dirty = False
    ok = True

    try:
        last_state, last_desc = gh.get_latest_deployment_status(repo, active_dep_id)
        if (last_state, last_desc) != (gh_state, description):
            try:
                gh.create_deployment_status(
                    repo,
                    active_dep_id,
                    state=gh_state,
                    description=description,
                    log_url=effective_log_url,
                    environment_url=env_url,
                )
            except GitHubAPIError as exc:
                if (
                    exc.status == 422
                    and last_state == "inactive"
                    and meta is not None
                    and _is_sha40(meta.get("rev"))
                    and host
                ):
                    new_dep_id = gh.create_deployment(
                        repo,
                        ref=meta["rev"],
                        environment=host,
                        description=str(meta.get("store_path") or store_path),
                    )
                    log(
                        f"Created replacement deployment {new_dep_id} for inactive "
                        f"deployment {active_dep_id} on {host}"
                    )
                    active_dep_id = new_dep_id
                    meta["active_deployment_id"] = new_dep_id
                    meta_dirty = True
                    gh.create_deployment_status(
                        repo,
                        new_dep_id,
                        state=gh_state,
                        description=description,
                        log_url=effective_log_url,
                        environment_url=env_url,
                    )
                else:
                    raise
    except GitHubAPIError as exc:
        log(f"Warning: failed to update deployment {active_dep_id}: {exc}")
        ok = False

    if meta is not None and _is_sha40(meta.get("rev")) and host:
        check_key = f"{gh_state}:{phase or ''}:{finished_at if finished_at is not None else ''}"
        if meta.get("last_check_key") != check_key:
            now_iso = utc_now_iso(now_fn())
            output = format_check_output(
                meta=meta,
                gh_state=gh_state,
                log_data=log_data,
                resumed_from_timeout=was_timed_out,
                switch_log_url=switch_log_url,
            )
            check_status = "in_progress" if gh_state == "in_progress" else "completed"
            conclusion = (
                None
                if gh_state == "in_progress"
                else ("success" if gh_state == "success" else "failure")
            )
            completed_at = now_iso if check_status == "completed" else None
            existing_check_id = _parse_int(meta.get("check_run_id"))
            is_open = existing_check_id is not None and not meta.get("check_run_completed")

            try:
                if is_open:
                    assert existing_check_id is not None
                    gh.update_check_run(
                        repo,
                        existing_check_id,
                        status=check_status,
                        conclusion=conclusion,
                        details_url=effective_log_url,
                        completed_at=completed_at,
                        output=output,
                    )
                    if check_status == "completed":
                        meta["check_run_completed"] = True
                else:
                    new_check_id = gh.create_check_run(
                        repo,
                        name=f"deploy/{host}",
                        head_sha=meta["rev"],
                        status=check_status,
                        conclusion=conclusion,
                        details_url=effective_log_url,
                        external_id=str(active_dep_id),
                        started_at=utc_now_iso(started_at) if started_at is not None else now_iso,
                        completed_at=completed_at,
                        output=output,
                    )
                    meta["check_run_id"] = new_check_id
                    meta["check_run_completed"] = check_status == "completed"

                meta["last_check_key"] = check_key
                meta["timed_out"] = False
                meta_dirty = True
            except GitHubAPIError as exc:
                log(f"Warning: failed to update check run for {host} (dep {active_dep_id}): {exc}")
                ok = False
    elif meta is not None and was_timed_out:
        meta["timed_out"] = False
        meta_dirty = True

    if meta is not None and meta_dirty:
        _persist_meta(nats, meta, orig_deployment_id=deployment_id)

    if ok:
        reported[deployment_id] = dedup_key
    return ok


def _status_matches_deploy(
    status_raw: str | None,
    *,
    store_path: str,
    deployment_id: int,
) -> bool:
    if not status_raw:
        return False
    parsed = parse_status_line(status_raw)
    if parsed is None:
        parts = status_raw.strip().split()
        return len(parts) >= 2 and parts[1] == store_path
    _, st_path, st_dep_id, _ = parsed
    return st_path == store_path or st_dep_id == deployment_id


def check_queued_timeouts(
    *,
    gh: GitHubClient,
    nats: NatsKV,
    repo: str,
    queued_timeout: int,
    reported: dict[int, tuple[str, str, str]] | None = None,
    now: float | None = None,
    log: Callable[[str], None] = _default_log,
) -> int:
    """Mark stale queued deployments inactive after queued_timeout seconds."""
    current = time.time() if now is None else now
    timed_out_count = 0

    for key in nats.list_host_meta_keys():
        meta = nats.get_json("deploy_meta", key)
        if not meta:
            continue
        if meta.get("timed_out"):
            continue
        host = meta.get("host")
        store_path = meta.get("store_path")
        deployment_id = _parse_int(meta.get("deployment_id"))
        queued_at = _parse_int(meta.get("queued_at"))
        if (
            not isinstance(host, str)
            or not host
            or not isinstance(store_path, str)
            or deployment_id is None
            or queued_at is None
        ):
            continue
        if current - queued_at < queued_timeout:
            continue

        status_raw = nats.get("status", host)
        if _status_matches_deploy(
            status_raw,
            store_path=store_path,
            deployment_id=deployment_id,
        ):
            continue

        active_dep_id = _parse_int(meta.get("active_deployment_id")) or deployment_id
        try:
            last_state, _ = gh.get_latest_deployment_status(repo, active_dep_id)
        except GitHubAPIError as exc:
            log(f"Warning: failed to check status of deployment {active_dep_id} for timeout: {exc}")
            continue

        if last_state not in ("queued", "inactive", None):
            continue

        timeout_desc = f"Timed out waiting for {host} (offline/asleep)"
        ok = True
        if last_state in ("queued", None):
            try:
                gh.create_deployment_status(
                    repo,
                    active_dep_id,
                    state="inactive",
                    description=timeout_desc,
                    log_url=meta.get("log_url") if isinstance(meta.get("log_url"), str) else None,
                    environment_url=(
                        meta.get("environment_url")
                        if isinstance(meta.get("environment_url"), str)
                        else None
                    ),
                )
            except GitHubAPIError as exc:
                log(f"Warning: failed to mark deployment {active_dep_id} inactive on timeout: {exc}")
                ok = False

        check_id = _parse_int(meta.get("check_run_id"))
        if check_id is not None and not meta.get("check_run_completed"):
            minutes = max(1, queued_timeout // 60)
            try:
                gh.update_check_run(
                    repo,
                    check_id,
                    status="completed",
                    conclusion="skipped",
                    details_url=meta.get("log_url") if isinstance(meta.get("log_url"), str) else None,
                    completed_at=utc_now_iso(current),
                    output={
                        "title": truncate_description(f"Timed out waiting for {host} (offline)"),
                        "summary": (
                            f"Waited {minutes}m for `{host}` to pick up `{store_path}`.\n\n"
                            "This deployment will automatically report status and update checks "
                            f"when `{host}` resumes and switches."
                        ),
                    },
                )
                meta["check_run_completed"] = True
                meta["last_check_key"] = "timed_out"
            except GitHubAPIError as exc:
                log(f"Warning: failed to skip check run {check_id} on timeout: {exc}")
                ok = False

        if ok:
            meta["timed_out"] = True
            _persist_meta(nats, meta, orig_deployment_id=deployment_id)
            if reported is not None:
                reported.pop(deployment_id, None)
            log(f"Marked deployment {active_dep_id} for {host} inactive after offline timeout")
            timed_out_count += 1

    return timed_out_count


def _log_duration_seconds(log_data: dict[str, Any] | None) -> int | None:
    started_at = _parse_int((log_data or {}).get("started_at"))
    finished_at = _parse_int((log_data or {}).get("finished_at"))
    if started_at is not None and finished_at is not None and finished_at >= started_at:
        return finished_at - started_at
    return None


def render_deploy_log_text(
    host: str,
    deployment_id: int,
    log_data: dict[str, Any],
    meta: dict[str, Any] | None = None,
) -> str:
    """Render a deploy log entry as plain text."""
    phase = str(log_data.get("phase") or "unknown")
    duration = format_duration(_log_duration_seconds(log_data))
    store_path = str(log_data.get("store_path") or (meta or {}).get("store_path") or "")
    prev_path = str(log_data.get("previous_path") or "")
    rev = str((meta or {}).get("rev") or "")

    header = [
        f"Host: {host}",
        f"Deployment: {deployment_id}",
        f"Phase: {phase}",
    ]
    if duration:
        header.append(f"Duration: {duration}")
    if rev:
        header.append(f"Revision: {rev}")
    if store_path:
        header.append(f"Store path: {store_path}")
    if prev_path:
        header.append(f"Previous path: {prev_path}")

    raw_diff = log_data.get("diff")
    diff_text = (
        strip_ansi(raw_diff).strip() if isinstance(raw_diff, str) else ""
    ) or "(no package changes)"
    raw_log = log_data.get("log")
    log_text = (
        strip_ansi(raw_log).strip() if isinstance(raw_log, str) else ""
    ) or "(no log output captured)"

    return (
        "\n".join(header)
        + "\n\n=== Closure diff ===\n"
        + diff_text
        + "\n\n=== Deploy switch log ===\n"
        + log_text
        + "\n"
    )


def render_deploy_log_html(
    host: str,
    deployment_id: int,
    log_data: dict[str, Any],
    meta: dict[str, Any] | None = None,
) -> str:
    """Render a deploy log entry as a minimal, escaped HTML5 document."""
    esc = lambda value: html.escape(str(value), quote=True)
    phase = str(log_data.get("phase") or "unknown")
    duration = format_duration(_log_duration_seconds(log_data))
    store_path = str(log_data.get("store_path") or (meta or {}).get("store_path") or "")
    prev_path = str(log_data.get("previous_path") or "")
    rev = str((meta or {}).get("rev") or "")

    links = [
        '<a href="/">← All hosts</a>',
        f'<a href="/{esc(host)}/{deployment_id}.txt">Raw text</a>',
    ]
    env_url = _safe_http_url((meta or {}).get("environment_url"))
    runlog_url = _safe_http_url((meta or {}).get("log_url"))
    if env_url:
        links.append(f'<a href="{esc(env_url)}">Hydra Build</a>')
    if runlog_url:
        links.append(f'<a href="{esc(runlog_url)}">Hydra RunCommand Log</a>')

    rows = [
        f"<dt>Host</dt><dd><code>{esc(host)}</code></dd>",
        f"<dt>Deployment</dt><dd><code>{deployment_id}</code></dd>",
        f"<dt>Phase</dt><dd><code>{esc(phase)}</code></dd>",
    ]
    if duration:
        rows.append(f"<dt>Duration</dt><dd>{esc(duration)}</dd>")
    if rev:
        rows.append(f"<dt>Revision</dt><dd><code>{esc(rev)}</code></dd>")
    if store_path:
        rows.append(f"<dt>Store path</dt><dd><code>{esc(store_path)}</code></dd>")
    if prev_path:
        rows.append(f"<dt>Previous path</dt><dd><code>{esc(prev_path)}</code></dd>")

    raw_diff = log_data.get("diff")
    diff_text = (
        strip_ansi(raw_diff).strip() if isinstance(raw_diff, str) else ""
    ) or "(no package changes)"
    raw_log = log_data.get("log")
    log_text = (
        strip_ansi(raw_log).strip() if isinstance(raw_log, str) else ""
    ) or "(no log output captured)"

    return (
        "<!doctype html>\n"
        '<html lang="en">\n<head>\n<meta charset="utf-8">\n'
        f"<title>deploy/{esc(host)} #{deployment_id}</title>\n"
        "<style>\n"
        ":root{color-scheme:light dark;font-family:system-ui,sans-serif;line-height:1.45}\n"
        "body{max-width:72rem;margin:2rem auto;padding:0 1rem}\n"
        "nav{display:flex;gap:1rem;flex-wrap:wrap;margin-bottom:1.25rem;font-size:.95rem}\n"
        "dl{display:grid;grid-template-columns:max-content 1fr;gap:.25rem 1rem;margin:0 0 1.5rem}\n"
        "dt{font-weight:600}\n"
        "dd{margin:0;overflow-wrap:anywhere}\n"
        "pre{padding:1rem;border:1px solid rgba(128,128,128,.35);border-radius:6px;"
        "overflow-x:auto;font-size:.875rem;white-space:pre-wrap;word-break:break-word}\n"
        "</style>\n</head>\n<body>\n"
        f"<h1>deploy/{esc(host)} #{deployment_id}</h1>\n"
        f"<nav>{' '.join(links)}</nav>\n"
        f"<dl>{''.join(rows)}</dl>\n"
        f"<h2>Closure diff</h2>\n<pre>{esc(diff_text)}</pre>\n"
        f"<h2>Deploy switch log</h2>\n<pre>{esc(log_text)}</pre>\n"
        "</body>\n</html>\n"
    )


def render_index_html(nats: NatsKV) -> str:
    """Render an HTML index listing the latest deployment per host."""
    esc = lambda value: html.escape(str(value), quote=True)
    entries: list[tuple[str, dict[str, Any]]] = []
    for key in nats.list_host_meta_keys():
        meta = nats.get_json("deploy_meta", key)
        if not meta:
            continue
        host = meta.get("host")
        if isinstance(host, str) and SAFE_HOST_RE.match(host) and host not in (".", ".."):
            entries.append((host, meta))
    entries.sort(key=lambda item: item[0])

    body_rows: list[str] = []
    for host, meta in entries:
        dep_id = _parse_int(meta.get("deployment_id"))
        store_path = str(meta.get("store_path") or "")
        short_hash = short_store_hash(store_path) if store_path else ""
        if dep_id is not None and SAFE_DEP_ID_RE.match(str(dep_id)):
            log_data = nats.get_json("deploy_logs", f"{host}_{dep_id}")
            if log_data and isinstance(log_data.get("phase"), str):
                state = log_data["phase"]
            elif meta.get("timed_out"):
                state = "timed_out"
            else:
                state = str(meta.get("last_check_key") or "queued")
            link_cell = (
                f'<a href="/{esc(host)}/{dep_id}">#{dep_id}</a>'
                if log_data is not None
                else f"#{dep_id} (no switch log yet)"
            )
        else:
            state = "unknown"
            link_cell = "—"
        body_rows.append(
            "<tr>"
            f"<td><code>{esc(host)}</code></td>"
            f"<td>{link_cell}</td>"
            f"<td><code>{esc(short_hash)}</code></td>"
            f"<td><code>{esc(state)}</code></td>"
            "</tr>"
        )

    table = (
        "<table><thead><tr><th>Host</th><th>Latest deployment</th>"
        "<th>Store hash</th><th>State</th></tr></thead>"
        f"<tbody>{''.join(body_rows)}</tbody></table>"
        if body_rows
        else "<p>No deployments recorded yet.</p>"
    )
    return (
        "<!doctype html>\n"
        '<html lang="en">\n<head>\n<meta charset="utf-8">\n'
        "<title>Deploy Switch Logs</title>\n"
        "<style>\n"
        ":root{color-scheme:light dark;font-family:system-ui,sans-serif;line-height:1.45}\n"
        "body{max-width:60rem;margin:2rem auto;padding:0 1rem}\n"
        "table{border-collapse:collapse;width:100%}\n"
        "th,td{text-align:left;padding:.5rem .75rem;border-bottom:1px solid rgba(128,128,128,.35)}\n"
        "</style>\n</head>\n<body>\n"
        "<h1>Deploy Switch Logs</h1>\n"
        f"{table}\n"
        "</body>\n</html>\n"
    )


def make_log_handler(nats: NatsKV) -> type[BaseHTTPRequestHandler]:
    """Build a read-only HTTP request handler backed by NATS deploy_logs."""

    class DeployLogHandler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:
            return

        def _send_bytes(
            self,
            status: int,
            payload: bytes,
            content_type: str,
            *,
            is_html: bool = False,
        ) -> None:
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Content-Type-Options", "nosniff")
            if is_html:
                self.send_header(
                    "Content-Security-Policy",
                    "default-src 'none'; style-src 'unsafe-inline'",
                )
            self.end_headers()
            self.wfile.write(payload)

        def _method_not_allowed(self) -> None:
            self._send_bytes(
                405,
                b"Method not allowed.\n",
                "text/plain; charset=utf-8",
            )

        do_POST = _method_not_allowed
        do_PUT = _method_not_allowed
        do_DELETE = _method_not_allowed
        do_PATCH = _method_not_allowed

        def do_GET(self) -> None:
            if self.path.startswith("//"):
                self._send_bytes(404, b"Not found.\n", "text/plain; charset=utf-8")
                return
            parsed = urllib.parse.urlsplit(self.path)
            if parsed.netloc:
                self._send_bytes(404, b"Not found.\n", "text/plain; charset=utf-8")
                return
            path = parsed.path
            if path == "/healthz":
                self._send_bytes(200, b"ok\n", "text/plain; charset=utf-8")
                return
            if path == "/":
                body = render_index_html(nats).encode("utf-8")
                self._send_bytes(200, body, "text/html; charset=utf-8", is_html=True)
                return

            parts = path.lstrip("/").split("/")
            if len(parts) != 2:
                self._send_bytes(404, b"Not found.\n", "text/plain; charset=utf-8")
                return

            host, raw_dep = parts
            qs = urllib.parse.parse_qs(parsed.query)
            raw = raw_dep.endswith(".txt") or "1" in qs.get("raw", [])
            dep_str = raw_dep[:-4] if raw_dep.endswith(".txt") else raw_dep
            if (
                not SAFE_HOST_RE.match(host)
                or host in (".", "..")
                or not SAFE_DEP_ID_RE.match(dep_str)
            ):
                self._send_bytes(404, b"Not found.\n", "text/plain; charset=utf-8")
                return

            deployment_id = int(dep_str)
            log_data = nats.get_json("deploy_logs", f"{host}_{deployment_id}")
            if log_data is None:
                self._send_bytes(
                    404,
                    b"Deploy log not found.\n",
                    "text/plain; charset=utf-8",
                )
                return
            meta = nats.get_json("deploy_meta", f"dep_{deployment_id}")
            if raw:
                body = render_deploy_log_text(host, deployment_id, log_data, meta).encode(
                    "utf-8"
                )
                self._send_bytes(200, body, "text/plain; charset=utf-8")
                return
            body = render_deploy_log_html(host, deployment_id, log_data, meta).encode(
                "utf-8"
            )
            self._send_bytes(200, body, "text/html; charset=utf-8", is_html=True)

    return DeployLogHandler


class _ReusableThreadingHTTPServer(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True


def parse_listen_addr(spec: str) -> tuple[str, int]:
    """Parse a host:port listen specification (supports bracketed IPv6)."""
    if ":" not in spec:
        raise ValueError(f"Invalid listen address {spec!r}; expected host:port")
    host, port_raw = spec.rsplit(":", 1)
    host = host.strip()
    if host.startswith("[") and host.endswith("]"):
        host = host[1:-1]
    port = int(port_raw)
    if not (0 <= port <= 65535):
        raise ValueError(f"Invalid port {port} in listen address {spec!r}")
    return host, port


def start_log_server(
    listen: str,
    nats: NatsKV,
) -> tuple[ThreadingHTTPServer, threading.Thread]:
    """Start the embedded read-only deploy log HTTP server in a daemon thread."""
    host, port = parse_listen_addr(listen)
    server = _ReusableThreadingHTTPServer((host, port), make_log_handler(nats))
    thread = threading.Thread(
        target=server.serve_forever,
        name="hydra-deploy-log-server",
        daemon=True,
    )
    thread.start()
    return server, thread


def run_status_daemon(
    *,
    nats_url: str,
    nats: NatsKV,
    gh: GitHubClient,
    repo: str,
    hydra_url: str,
    queued_timeout: int,
    deploy_logs_url: str | None = None,
    log_server_listen: str | None = None,
    log: Callable[[str], None] = _default_log,
) -> int:
    """Subscribe to NATS status updates and monitor queued deployment timeouts."""
    nats.ensure_all_buckets()
    reported: dict[int, tuple[str, str, str]] = {}
    stopping = False

    def _stop(_signum: int, _frame: Any) -> None:
        nonlocal stopping
        stopping = True

    signal.signal(signal.SIGTERM, _stop)
    signal.signal(signal.SIGINT, _stop)

    log_server: ThreadingHTTPServer | None = None
    log_thread: threading.Thread | None = None
    if log_server_listen:
        log_server, log_thread = start_log_server(log_server_listen, nats)
        bound_host, bound_port = log_server.server_address[:2]
        log(f"Listening for private deploy logs on http://{bound_host}:{bound_port}")

    last_timeout_check = 0.0
    try:
        while not stopping:
            proc = subprocess.Popen(
                [
                    "nats",
                    f"--server={nats_url}",
                    "sub",
                    "$KV.status.*",
                    "--stream=KV_status",
                    "--last-per-subject",
                    "--wait=5m",
                    "--raw",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                bufsize=0,
            )
            assert proc.stdout is not None
            fd = proc.stdout.fileno()
            buf = b""
            try:
                while not stopping:
                    now = time.monotonic()
                    elapsed = now - last_timeout_check
                    if elapsed >= TIMEOUT_CHECK_INTERVAL_SECONDS:
                        try:
                            check_queued_timeouts(
                                gh=gh,
                                nats=nats,
                                repo=repo,
                                queued_timeout=queued_timeout,
                                reported=reported,
                                log=log,
                            )
                        except Exception as exc:
                            log(f"Warning: timeout sweep failed: {exc}")
                        last_timeout_check = time.monotonic()
                        wait_seconds = float(TIMEOUT_CHECK_INTERVAL_SECONDS)
                    else:
                        wait_seconds = max(0.1, TIMEOUT_CHECK_INTERVAL_SECONDS - elapsed)

                    ready, _, _ = select.select([fd], [], [], wait_seconds)
                    if not ready:
                        continue
                    chunk = os.read(fd, 4096)
                    if not chunk:
                        break
                    buf += chunk
                    while b"\n" in buf:
                        raw_line, buf = buf.split(b"\n", 1)
                        line = raw_line.decode("utf-8", errors="replace").strip()
                        if not line:
                            continue
                        try:
                            handle_status_line(
                                line,
                                gh=gh,
                                nats=nats,
                                repo=repo,
                                hydra_url=hydra_url,
                                reported=reported,
                                deploy_logs_url=deploy_logs_url,
                                log=log,
                            )
                        except Exception as exc:
                            log(f"Warning: failed to handle status line {line!r}: {exc}")
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait(timeout=5)
                proc.stdout.close()

            if not stopping:
                time.sleep(2.0)
    finally:
        if log_server is not None:
            log_server.shutdown()
            log_server.server_close()
        if log_thread is not None:
            log_thread.join(timeout=5)

    return 0


def _add_github_app_args(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--repo", default=DEFAULT_REPO)
    parser.add_argument("--api-base", default=DEFAULT_API_BASE)
    parser.add_argument("--github-app-dir", default="/var/lib/hydra/github-app")
    parser.add_argument("--app-id")
    parser.add_argument("--installation-id")
    parser.add_argument("--private-key")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="hydra-deploy",
        description="Publish NixOS deployments from Hydra to GitHub Deployments and Check Runs via NATS",
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    notify_p = subparsers.add_parser("notify", help="Dispatch deployments from Hydra RunCommand")
    _add_github_app_args(notify_p)
    notify_p.add_argument("--hydra-json", type=Path)
    notify_p.add_argument("--hydra-api", required=True)
    notify_p.add_argument("--hydra-url", required=True)
    notify_p.add_argument("--nats-url", required=True)
    notify_p.add_argument("--allowed-signers", type=Path)
    notify_p.add_argument("--no-verify-signature", action="store_true")
    notify_p.add_argument("--runlog-uuid")

    status_p = subparsers.add_parser("status", help="Forward NATS deploy statuses and logs to GitHub")
    _add_github_app_args(status_p)
    status_p.add_argument("--hydra-url", required=True)
    status_p.add_argument("--nats-url", required=True)
    status_p.add_argument(
        "--queued-timeout",
        type=int,
        default=DEFAULT_QUEUED_TIMEOUT_SECONDS,
    )
    status_p.add_argument("--deploy-logs-url")
    status_p.add_argument("--log-server-listen")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    provider = TokenProvider(
        github_app_dir=args.github_app_dir,
        app_id=args.app_id,
        installation_id=args.installation_id,
        private_key=args.private_key,
    )
    gh = GitHubClient(provider, api_base=args.api_base)
    nats = NatsKV(args.nats_url)

    if args.command == "notify":
        hydra_json_raw = args.hydra_json or os.environ.get("HYDRA_JSON")
        if not hydra_json_raw:
            print("hydra-deploy notify: HYDRA_JSON or --hydra-json is required", file=sys.stderr)
            return 1
        return run_notify(
            hydra_json_path=Path(hydra_json_raw),
            hydra_api=args.hydra_api,
            hydra_url=args.hydra_url,
            nats=nats,
            gh=gh,
            repo=args.repo,
            verify_signature=not args.no_verify_signature,
            allowed_signers=args.allowed_signers,
            runlog_uuid_override=args.runlog_uuid,
        )

    return run_status_daemon(
        nats_url=args.nats_url,
        nats=nats,
        gh=gh,
        repo=args.repo,
        hydra_url=args.hydra_url,
        queued_timeout=args.queued_timeout,
        deploy_logs_url=args.deploy_logs_url,
        log_server_listen=args.log_server_listen,
    )


if __name__ == "__main__":
    raise SystemExit(main())
