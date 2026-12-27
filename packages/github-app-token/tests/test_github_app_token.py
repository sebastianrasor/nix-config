from __future__ import annotations

import base64
import io
import json
import stat
import subprocess
import tempfile
import unittest
from datetime import datetime, timezone
from pathlib import Path
from unittest import mock

from github_app_token import cli


def _b64url_decode(data: str) -> bytes:
    padding = "=" * (-len(data) % 4)
    return base64.urlsafe_b64decode(data + padding)


class _FakeResponse:
    def __init__(self, payload: dict) -> None:
        self._raw = json.dumps(payload).encode("utf-8")

    def read(self) -> bytes:
        return self._raw

    def __enter__(self) -> _FakeResponse:
        return self

    def __exit__(self, *args: object) -> None:
        return None


class GitHubAppTokenTests(unittest.TestCase):
    def _create_rsa_keypair(self, directory: Path) -> tuple[Path, Path]:
        priv = directory / "private-key.pem"
        pub = directory / "public-key.pem"
        subprocess.run(
            [
                "openssl",
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
                "-out",
                str(priv),
            ],
            check=True,
            capture_output=True,
        )
        subprocess.run(
            ["openssl", "rsa", "-in", str(priv), "-pubout", "-out", str(pub)],
            check=True,
            capture_output=True,
        )
        return priv, pub

    def _populate_config_dir(self, directory: Path, priv: Path) -> Path:
        cfg_dir = directory / "cfg"
        cfg_dir.mkdir()
        (cfg_dir / "app-id").write_text("12345\n", encoding="utf-8")
        (cfg_dir / "installation-id").write_text("67890\n", encoding="utf-8")
        (cfg_dir / "private-key.pem").write_bytes(priv.read_bytes())
        return cfg_dir

    def test_make_jwt_verifies_with_openssl(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            priv, pub = self._create_rsa_keypair(tmp_path)
            jwt_token = cli.make_jwt("12345", priv, now=1_700_000_000)

            parts = jwt_token.split(".")
            self.assertEqual(len(parts), 3)
            header = json.loads(_b64url_decode(parts[0]).decode("utf-8"))
            payload = json.loads(_b64url_decode(parts[1]).decode("utf-8"))
            self.assertEqual(header, {"alg": "RS256", "typ": "JWT"})
            self.assertEqual(
                payload,
                {"iat": 1_699_999_940, "exp": 1_700_000_540, "iss": "12345"},
            )

            sig_path = tmp_path / "sig.bin"
            sig_path.write_bytes(_b64url_decode(parts[2]))
            verify = subprocess.run(
                [
                    "openssl",
                    "dgst",
                    "-sha256",
                    "-verify",
                    str(pub),
                    "-signature",
                    str(sig_path),
                ],
                input=f"{parts[0]}.{parts[1]}".encode("ascii"),
                capture_output=True,
                check=False,
            )
            self.assertEqual(verify.returncode, 0, verify.stderr.decode("utf-8"))

    def test_token_exchange_caching_permissions_and_refresh(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            priv, _ = self._create_rsa_keypair(tmp_path)
            cache_path = tmp_path / "token-cache.json"
            cfg = cli.AppConfig(
                app_id="12345",
                installation_id="67890",
                private_key_path=priv,
                cache_path=cache_path,
                api_base="https://api.github.com",
            )

            base_time = 1_700_000_000.0
            first_exp = datetime.fromtimestamp(base_time + 3600, tz=timezone.utc).isoformat().replace("+00:00", "Z")
            second_exp = datetime.fromtimestamp(base_time + 7200, tz=timezone.utc).isoformat().replace("+00:00", "Z")
            responses = [
                _FakeResponse({"token": "ghs_first", "expires_at": first_exp}),
                _FakeResponse({"token": "ghs_second", "expires_at": second_exp}),
                _FakeResponse({"token": "ghs_third", "expires_at": second_exp}),
            ]

            with mock.patch("urllib.request.urlopen", side_effect=responses) as urlopen_mock:
                # Fresh mint + 0600 permissions.
                tok1 = cli.get_token(cfg, now=base_time)
                self.assertEqual(tok1, "ghs_first")
                self.assertEqual(urlopen_mock.call_count, 1)
                mode = stat.S_IMODE(cache_path.stat().st_mode)
                self.assertEqual(mode, 0o600)

                # Cache hit well before safety margin.
                tok1_cached = cli.get_token(cfg, now=base_time + 600)
                self.assertEqual(tok1_cached, "ghs_first")
                self.assertEqual(urlopen_mock.call_count, 1)

                # Inside 5-minute safety margin -> refreshes.
                tok2 = cli.get_token(cfg, now=base_time + 3300)
                self.assertEqual(tok2, "ghs_second")
                self.assertEqual(urlopen_mock.call_count, 2)

                # Corrupt cache file -> recovers and mints fresh token.
                cache_path.write_text("{not-json", encoding="utf-8")
                tok3 = cli.get_token(cfg, now=base_time + 3400)
                self.assertEqual(tok3, "ghs_third")
                self.assertEqual(urlopen_mock.call_count, 3)

    def test_optional_missing_credentials_exits_zero(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            stdout = io.StringIO()
            stderr = io.StringIO()
            with mock.patch("sys.stdout", stdout), mock.patch("sys.stderr", stderr):
                rc = cli.main(["token", "--optional", "--config-dir", tmp])
            self.assertEqual(rc, 0)
            self.assertEqual(stdout.getvalue(), "")
            self.assertEqual(stderr.getvalue(), "")

    def test_git_credential_flows(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            empty_dir = tmp_path / "empty"
            empty_dir.mkdir()
            cache_path = tmp_path / "cache.json"

            # Missing credentials -> silent exit 0.
            stdout = io.StringIO()
            with (
                mock.patch("sys.stdin", io.StringIO("protocol=https\nhost=github.com\n\n")),
                mock.patch("sys.stdout", stdout),
            ):
                rc = cli.main(["git-credential", "--config-dir", str(empty_dir), "get"])
            self.assertEqual(rc, 0)
            self.assertEqual(stdout.getvalue(), "")

            priv, _ = self._create_rsa_keypair(tmp_path)
            cfg_dir = self._populate_config_dir(tmp_path, priv)

            # Non-github host -> silent exit 0 without calling GitHub.
            stdout = io.StringIO()
            with (
                mock.patch("sys.stdin", io.StringIO("protocol=https\nhost=example.com\n\n")),
                mock.patch("sys.stdout", stdout),
                mock.patch("urllib.request.urlopen") as urlopen_mock,
            ):
                rc = cli.main(
                    [
                        "git-credential",
                        "--config-dir",
                        str(cfg_dir),
                        "--cache-file",
                        str(cache_path),
                        "get",
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertEqual(stdout.getvalue(), "")
            urlopen_mock.assert_not_called()

            # https://github.com -> returns x-access-token credentials.
            future_exp = datetime.fromtimestamp(
                datetime.now(tz=timezone.utc).timestamp() + 3600,
                tz=timezone.utc,
            ).isoformat().replace("+00:00", "Z")
            stdout = io.StringIO()
            with (
                mock.patch("sys.stdin", io.StringIO("protocol=https\nhost=github.com\n\n")),
                mock.patch("sys.stdout", stdout),
                mock.patch(
                    "urllib.request.urlopen",
                    return_value=_FakeResponse({"token": "ghs_git", "expires_at": future_exp}),
                ),
            ):
                rc = cli.main(
                    [
                        "git-credential",
                        "--config-dir",
                        str(cfg_dir),
                        "--cache-file",
                        str(cache_path),
                        "get",
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertEqual(stdout.getvalue(), "username=x-access-token\npassword=ghs_git\n")
            self.assertTrue(cache_path.exists())

            # store -> no-op.
            self.assertEqual(
                cli.main(["git-credential", "--config-dir", str(cfg_dir), "--cache-file", str(cache_path), "store"]),
                0,
            )
            self.assertTrue(cache_path.exists())

            # erase -> deletes cache.
            self.assertEqual(
                cli.main(["git-credential", "--config-dir", str(cfg_dir), "--cache-file", str(cache_path), "erase"]),
                0,
            )
            self.assertFalse(cache_path.exists())


if __name__ == "__main__":
    unittest.main()
