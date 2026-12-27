"""Mint and cache short-lived GitHub App installation tokens."""

from __future__ import annotations

import argparse
import base64
import fcntl
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path

SAFETY_MARGIN_SECONDS = 300
DEFAULT_API_BASE = "https://api.github.com"


@dataclass(frozen=True)
class AppConfig:
    app_id: str
    installation_id: str
    private_key_path: Path
    cache_path: Path
    api_base: str


def b64url(data: bytes) -> str:
    """Encode bytes as unpadded URL-safe base64."""
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def make_jwt(app_id: str, private_key_path: Path, now: int | None = None) -> str:
    """Create an RS256-signed GitHub App JWT using openssl."""
    current = int(time.time()) if now is None else int(now)
    header = {"alg": "RS256", "typ": "JWT"}
    payload = {
        "iat": current - 60,
        "exp": current + 540,
        "iss": str(app_id),
    }
    signing_input = (
        f"{b64url(json.dumps(header, separators=(',', ':')).encode('utf-8'))}."
        f"{b64url(json.dumps(payload, separators=(',', ':')).encode('utf-8'))}"
    )
    proc = subprocess.run(
        ["openssl", "dgst", "-sha256", "-sign", str(private_key_path)],
        input=signing_input.encode("ascii"),
        capture_output=True,
        check=True,
    )
    return f"{signing_input}.{b64url(proc.stdout)}"


def parse_expires_at(value: str) -> float:
    """Parse an ISO-8601 timestamp into a POSIX epoch float."""
    return datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp()


def exchange_installation_token(
    jwt_token: str,
    installation_id: str,
    api_base: str = DEFAULT_API_BASE,
) -> tuple[str, float]:
    """Exchange a GitHub App JWT for an installation access token."""
    url = f"{api_base.rstrip('/')}/app/installations/{installation_id}/access_tokens"
    req = urllib.request.Request(
        url,
        data=b"{}",
        method="POST",
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {jwt_token}",
            "Content-Type": "application/json",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": "github-app-token",
        },
    )
    with urllib.request.urlopen(req, timeout=30) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    token = data.get("token")
    expires_at = data.get("expires_at")
    if not isinstance(token, str) or not token:
        raise RuntimeError("GitHub response did not include an installation token")
    if not isinstance(expires_at, str) or not expires_at:
        raise RuntimeError("GitHub response did not include expires_at")
    return token, parse_expires_at(expires_at)


def _read_text_file(path: Path) -> str | None:
    try:
        content = path.read_text(encoding="utf-8").strip()
    except OSError:
        return None
    return content or None


def default_cache_path(app_id: str, installation_id: str) -> Path:
    runtime_dir = os.environ.get("XDG_RUNTIME_DIR") or tempfile.gettempdir()
    digest = hashlib.sha256(f"{app_id}:{installation_id}".encode("utf-8")).hexdigest()[
        :12
    ]
    return Path(runtime_dir) / f"github-app-token-{os.getuid()}-{digest}.json"


def resolve_config(args: argparse.Namespace) -> AppConfig | None:
    config_dir = Path(
        args.config_dir
        or os.environ.get("GITHUB_APP_DIR")
        or Path.home() / ".config" / "github-app"
    ).expanduser()

    app_id = (
        args.app_id
        or os.environ.get("GITHUB_APP_ID")
        or _read_text_file(config_dir / "app-id")
    )
    installation_id = (
        args.installation_id
        or os.environ.get("GITHUB_APP_INSTALLATION_ID")
        or _read_text_file(config_dir / "installation-id")
    )
    private_key_raw = (
        args.private_key
        or os.environ.get("GITHUB_APP_PRIVATE_KEY")
        or str(config_dir / "private-key.pem")
    )
    private_key_path = Path(private_key_raw).expanduser()

    if not app_id or not installation_id or not private_key_path.is_file():
        return None

    cache_raw = args.cache_file or os.environ.get("GITHUB_APP_TOKEN_CACHE")
    cache_path = (
        Path(cache_raw).expanduser()
        if cache_raw
        else default_cache_path(app_id, installation_id)
    )
    api_base = args.api_base or os.environ.get("GITHUB_API_BASE") or DEFAULT_API_BASE
    return AppConfig(
        app_id=app_id.strip(),
        installation_id=installation_id.strip(),
        private_key_path=private_key_path,
        cache_path=cache_path,
        api_base=api_base,
    )


def _read_cached_token(cache_path: Path, now: float) -> str | None:
    try:
        data = json.loads(cache_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError, ValueError):
        return None
    if not isinstance(data, dict):
        return None
    token = data.get("token")
    expires_at = data.get("expires_at")
    if not isinstance(token, str) or not token:
        return None
    if not isinstance(expires_at, (int, float)):
        return None
    if expires_at - now <= SAFETY_MARGIN_SECONDS:
        return None
    return token


def _write_cached_token(cache_path: Path, token: str, expires_at: float) -> None:
    cache_path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(
        dir=cache_path.parent,
        prefix=f".{cache_path.name}.",
    )
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as tmp_file:
            json.dump({"token": token, "expires_at": expires_at}, tmp_file)
            tmp_file.flush()
            os.fsync(tmp_file.fileno())
        os.chmod(tmp_name, 0o600)
        os.replace(tmp_name, cache_path)
    except Exception:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def get_token(
    config: AppConfig,
    *,
    force_refresh: bool = False,
    now: float | None = None,
) -> str:
    """Return a valid installation token, reusing cache when outside safety margin."""
    config.cache_path.parent.mkdir(parents=True, exist_ok=True)
    lock_path = Path(f"{config.cache_path}.lock")
    lock_fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o600)
    try:
        with os.fdopen(lock_fd, "r+", encoding="utf-8") as lock_file:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
            try:
                current = time.time() if now is None else now
                if not force_refresh:
                    cached = _read_cached_token(config.cache_path, current)
                    if cached is not None:
                        return cached

                jwt_token = make_jwt(
                    config.app_id,
                    config.private_key_path,
                    now=int(current),
                )
                token, expires_at = exchange_installation_token(
                    jwt_token,
                    config.installation_id,
                    api_base=config.api_base,
                )
                _write_cached_token(config.cache_path, token, expires_at)
                return token
            finally:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)
    except Exception:
        raise


def erase_cached_token(cache_path: Path) -> None:
    cache_path.parent.mkdir(parents=True, exist_ok=True)
    lock_path = Path(f"{cache_path}.lock")
    lock_fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o600)
    with os.fdopen(lock_fd, "r+", encoding="utf-8") as lock_file:
        fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        try:
            cache_path.unlink(missing_ok=True)
        finally:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def _parse_credential_input(stream) -> dict[str, str]:
    attrs: dict[str, str] = {}
    for raw_line in stream:
        line = raw_line.rstrip("\r\n")
        if not line:
            break
        if "=" in line:
            key, value = line.split("=", 1)
            attrs[key] = value
    return attrs


def _cmd_token(args: argparse.Namespace) -> int:
    config = resolve_config(args)
    if config is None:
        if args.optional:
            return 0
        print(
            "github-app-token: missing GitHub App credentials "
            "(app-id, installation-id, private-key.pem)",
            file=sys.stderr,
        )
        return 1
    try:
        token = get_token(config, force_refresh=args.force_refresh)
    except (
        OSError,
        subprocess.CalledProcessError,
        urllib.error.URLError,
        RuntimeError,
        json.JSONDecodeError,
    ) as exc:
        print(f"github-app-token: failed to mint token: {exc}", file=sys.stderr)
        return 1
    print(token)
    return 0


def _cmd_git_credential(args: argparse.Namespace) -> int:
    if args.action == "store":
        return 0
    config = resolve_config(args)
    if args.action == "erase":
        if config is not None:
            erase_cached_token(config.cache_path)
        return 0

    attrs = _parse_credential_input(sys.stdin)
    if attrs.get("protocol") != "https" or attrs.get("host") != "github.com":
        return 0
    if config is None:
        return 0

    try:
        token = get_token(config)
    except (
        OSError,
        subprocess.CalledProcessError,
        urllib.error.URLError,
        RuntimeError,
        json.JSONDecodeError,
    ) as exc:
        print(f"github-app-token: failed to mint token: {exc}", file=sys.stderr)
        return 1
    sys.stdout.write(f"username=x-access-token\npassword={token}\n")
    return 0


def build_parser() -> argparse.ArgumentParser:
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--config-dir", help="Directory containing app-id, installation-id, private-key.pem")
    common.add_argument("--app-id", help="GitHub App ID override")
    common.add_argument("--installation-id", help="GitHub App installation ID override")
    common.add_argument("--private-key", help="GitHub App private key PEM path override")
    common.add_argument("--cache-file", help="Token cache file path override")
    common.add_argument("--api-base", help="GitHub API base URL override")

    parser = argparse.ArgumentParser(
        prog="github-app-token",
        description="Mint and cache short-lived GitHub App installation tokens",
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    token_parser = subparsers.add_parser(
        "token",
        parents=[common],
        help="Print an installation access token",
    )
    token_parser.add_argument(
        "--optional",
        action="store_true",
        help="Exit 0 with empty stdout when credentials are not configured",
    )
    token_parser.add_argument(
        "--force-refresh",
        action="store_true",
        help="Bypass cache and mint a fresh token",
    )
    token_parser.set_defaults(func=_cmd_token)

    cred_parser = subparsers.add_parser(
        "git-credential",
        parents=[common],
        help="Git credential helper for https://github.com",
    )
    cred_parser.add_argument("action", choices=["get", "store", "erase"])
    cred_parser.set_defaults(func=_cmd_git_credential)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
