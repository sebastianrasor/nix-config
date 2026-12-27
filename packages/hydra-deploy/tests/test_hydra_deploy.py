from __future__ import annotations

import json
import subprocess
import tempfile
import unittest
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any
from unittest import mock

from hydra_deploy import cli

SHA_A = "a" * 40
SHA_B = "b" * 40
SAMPLE_UUID = "123e4567-e89b-12d3-a456-426614174000"
HYDRA_URL = "https://hydra.ts.rasor.us"
HYDRA_API = "http://127.0.0.1:3000"
DEPLOY_LOGS_URL = "https://deploy-logs.ts.rasor.us"
REPO = "sebastianrasor/nix-config"


class FakeNatsKV:
    def __init__(self) -> None:
        self.buckets: dict[str, dict[str, str]] = {
            "configs": {},
            "status": {},
            "deploy_meta": {},
            "deploy_logs": {},
        }
        self.fail_put_buckets: set[str] = set()
        self.ensured = False

    def ensure_all_buckets(self) -> None:
        self.ensured = True

    def get(self, bucket: str, key: str) -> str | None:
        val = self.buckets.get(bucket, {}).get(key)
        return val.rstrip("\n") if val is not None else None

    def get_json(self, bucket: str, key: str) -> dict[str, Any] | None:
        raw = self.get(bucket, key)
        if not raw:
            return None
        parsed = json.loads(raw)
        return parsed if isinstance(parsed, dict) else None

    def put(self, bucket: str, key: str, value: str, *, retries: int = 15) -> bool:
        if bucket in self.fail_put_buckets:
            return False
        self.buckets.setdefault(bucket, {})[key] = value
        return True

    def put_json(
        self,
        bucket: str,
        key: str,
        data: dict[str, Any],
        *,
        retries: int = 15,
    ) -> bool:
        return self.put(bucket, key, json.dumps(data, separators=(",", ":")) + "\n")

    def list_host_meta_keys(self) -> list[str]:
        return [
            k
            for k in self.buckets.get("deploy_meta", {})
            if cli.HOST_META_KEY_RE.match(k)
        ]


class FakeGitHubClient:
    def __init__(self, *, reject_inactive_transition: bool = False) -> None:
        self.next_dep_id = 100
        self.next_check_id = 500
        self.next_status_id = 1000
        self.deployments: dict[int, dict[str, Any]] = {}
        self.statuses: dict[int, list[dict[str, Any]]] = {}
        self.check_runs: dict[int, dict[str, Any]] = {}
        self.calls: list[tuple[str, Any]] = []
        self.reject_inactive_transition = reject_inactive_transition

    def create_deployment(
        self,
        repo: str,
        *,
        ref: str,
        environment: str,
        description: str,
    ) -> int:
        dep_id = self.next_dep_id
        self.next_dep_id += 1
        record = {
            "id": dep_id,
            "repo": repo,
            "ref": ref,
            "environment": environment,
            "description": cli.truncate_description(description),
        }
        self.deployments[dep_id] = record
        self.statuses[dep_id] = []
        self.calls.append(("create_deployment", record))
        return dep_id

    def get_latest_deployment_status(
        self,
        repo: str,
        deployment_id: int,
    ) -> tuple[str | None, str | None]:
        items = self.statuses.get(deployment_id, [])
        if not items:
            return None, None
        latest = max(items, key=lambda x: x["id"])
        return latest.get("state"), latest.get("description")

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
        last_state, _ = self.get_latest_deployment_status(repo, deployment_id)
        if (
            self.reject_inactive_transition
            and last_state == "inactive"
            and state in ("in_progress", "success", "failure")
        ):
            raise cli.GitHubAPIError(422, "Cannot transition from inactive")
        status_id = self.next_status_id
        self.next_status_id += 1
        record = {
            "id": status_id,
            "deployment_id": deployment_id,
            "state": state,
            "description": cli.truncate_description(description),
            "log_url": log_url,
            "environment_url": environment_url,
            "auto_inactive": auto_inactive,
        }
        self.statuses.setdefault(deployment_id, []).append(record)
        self.calls.append(("create_deployment_status", record))
        return record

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
        check_id = self.next_check_id
        self.next_check_id += 1
        record = {
            "id": check_id,
            "name": name,
            "head_sha": head_sha,
            "status": status,
            "conclusion": conclusion,
            "details_url": details_url,
            "external_id": external_id,
            "started_at": started_at,
            "completed_at": completed_at,
            "output": output,
        }
        self.check_runs[check_id] = record
        self.calls.append(("create_check_run", record.copy()))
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
        record = self.check_runs[check_run_id]
        if status is not None:
            record["status"] = status
        if conclusion is not None:
            record["conclusion"] = conclusion
        if details_url is not None:
            record["details_url"] = details_url
        if completed_at is not None:
            record["completed_at"] = completed_at
        if output is not None:
            record["output"] = output
        self.calls.append(("update_check_run", {"id": check_run_id, **record}))
        return record


def _make_hydra_json(tmp: Path, *, build_id: int = 900, status: int = 0) -> Path:
    path = tmp / "hydra.json"
    path.write_text(
        json.dumps({"build": build_id, "buildStatus": status}),
        encoding="utf-8",
    )
    return path


def _make_fetch_map(
    *,
    req_build_id: int = 900,
    eval_id: int = 42,
    rev: str = SHA_A,
    builds: list[dict[str, Any]] | None = None,
):
    default_builds = builds or [
        {
            "id": 902,
            "job": "nixosConfigurations.carbon",
            "buildstatus": 0,
            "buildoutputs": {
                "out": {"path": "/nix/store/cccccccc11111111-nixos-system-carbon"}
            },
        },
        {
            "id": 901,
            "job": "nixosConfigurations.azalea",
            "buildstatus": 0,
            "buildoutputs": {
                "out": {"path": "/nix/store/aaaaaaaa11111111-nixos-system-azalea"}
            },
        },
        {
            "id": 903,
            "job": "packages.x86_64-linux.hello",
            "buildstatus": 0,
            "buildoutputs": {"out": {"path": "/nix/store/12345678-hello"}},
        },
        {
            "id": 904,
            "job": "nixosConfigurations.dahlia",
            "buildstatus": 1,
            "buildoutputs": {
                "out": {"path": "/nix/store/dddddddd11111111-nixos-system-dahlia"}
            },
        },
    ]
    data = {
        f"{HYDRA_API}/build/{req_build_id}": {"jobsetevals": [40, eval_id]},
        f"{HYDRA_API}/eval/{eval_id}": {
            "flake": f"github:{REPO}/{rev}?narHash=sha256-deadbeef"
        },
        f"{HYDRA_API}/eval/{eval_id}/builds": default_builds,
    }

    def fetch(url: str) -> Any:
        return data[url]

    return fetch


class TestHelpers(unittest.TestCase):
    def test_detect_runlog_uuid(self) -> None:
        with mock.patch(
            "os.readlink",
            return_value=f"/var/lib/hydra/runcommand-logs/12/{SAMPLE_UUID}",
        ):
            self.assertEqual(cli.detect_runlog_uuid(), SAMPLE_UUID)

        with mock.patch("os.readlink", return_value="/dev/pts/0"):
            self.assertIsNone(cli.detect_runlog_uuid())

        with mock.patch("os.readlink", side_effect=OSError("no link")):
            self.assertIsNone(cli.detect_runlog_uuid())

        self.assertEqual(
            cli.build_runlog_url(HYDRA_URL, 900, SAMPLE_UUID),
            f"{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}",
        )
        self.assertEqual(
            cli.build_runlog_url(HYDRA_URL, 900, None),
            f"{HYDRA_URL}/build/900#tabs-runcommandlogs",
        )

    def test_truncation_and_ansi_stripping(self) -> None:
        desc = cli.truncate_description("word " * 80)
        self.assertLessEqual(len(desc), 140)
        self.assertTrue(desc.endswith("..."))

        self.assertEqual(
            cli.strip_ansi("\x1b[32mhello\x1b[0m \x1b[1;31mworld\x1b[0m"),
            "hello world",
        )

        meta = {
            "host": "azalea",
            "store_path": "/nix/store/aaaaaaaa11111111-nixos-system-azalea",
            "log_url": f"{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}",
            "environment_url": f"{HYDRA_URL}/build/901",
        }
        log_data = {
            "phase": "succeeded",
            "started_at": 1000,
            "finished_at": 1017,
            "diff": "\x1b[32m[U+]\x1b[0m ```breakout```\n" + ("pkg-a 1 -> 2\n" * 6000),
            "log": "\x1b[31mSENSITIVE_JOURNAL_LINE\x1b[0m " + ("activating unit...\n" * 5000),
        }
        switch_log_url = f"{DEPLOY_LOGS_URL}/azalea/100"
        output = cli.format_check_output(
            meta=meta,
            gh_state="success",
            log_data=log_data,
            switch_log_url=switch_log_url,
        )
        self.assertNotIn("\x1b[", output["text"])
        self.assertNotIn("SENSITIVE_JOURNAL_LINE", output["text"])
        self.assertNotIn("Deploy switch log", output["text"])
        self.assertNotIn("activating unit", output["text"])
        self.assertLessEqual(len(output["text"]), 65535)
        self.assertIn("17s", output["title"])
        self.assertIn(meta["log_url"], output["summary"])
        self.assertIn(meta["environment_url"], output["summary"])
        self.assertIn(switch_log_url, output["summary"])
        self.assertIn(switch_log_url, output["text"])

        # Triple backticks inside diff must be fenced with a longer backtick run.
        fenced_output = cli.format_check_output(
            meta=meta,
            gh_state="success",
            log_data={
                "phase": "succeeded",
                "started_at": 1000,
                "finished_at": 1002,
                "diff": "line 1\n```\nline 2",
                "log": "SECRET_LOG_DATA",
            },
            switch_log_url=switch_log_url,
        )
        self.assertIn("````text\nline 1\n```\nline 2\n````", fenced_output["text"])
        self.assertNotIn("SECRET_LOG_DATA", fenced_output["text"])

    def test_token_refresh_on_401(self) -> None:
        tokens = iter(["expired-token", "fresh-token"])
        seen_auth: list[str] = []

        def provider(*, force_refresh: bool = False) -> str:
            return next(tokens)

        class FakeResponse:
            def __enter__(self) -> FakeResponse:
                return self

            def __exit__(self, *args: object) -> None:
                return None

            def read(self) -> bytes:
                return b'{"id": 123}'

        def fake_urlopen(req: Any, timeout: int = 30) -> FakeResponse:
            seen_auth.append(req.get_header("Authorization"))
            if len(seen_auth) == 1:
                raise cli.urllib.error.HTTPError(
                    req.full_url, 401, "Unauthorized", {}, None
                )
            return FakeResponse()

        client = cli.GitHubClient(provider, sleep_fn=lambda _: None)
        with mock.patch("urllib.request.urlopen", side_effect=fake_urlopen):
            res = client.request("GET", "/repos/test/test")

        self.assertEqual(res, {"id": 123})
        self.assertEqual(seen_auth, ["Bearer expired-token", "Bearer fresh-token"])


class TestNotify(unittest.TestCase):
    def test_notify_creates_deployments_carbon_last_and_skips_unchanged(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp = Path(tmp_dir)
            hydra_json = _make_hydra_json(tmp)
            nats = FakeNatsKV()
            nats.put(
                "configs",
                "azalea",
                "/nix/store/old00000-nixos-system-azalea 50 500\n",
            )
            gh = FakeGitHubClient()

            rc = cli.run_notify(
                hydra_json_path=hydra_json,
                hydra_api=HYDRA_API,
                hydra_url=HYDRA_URL,
                nats=nats,
                gh=gh,
                repo=REPO,
                verify_signature=False,
                runlog_uuid_override=SAMPLE_UUID,
                fetch_json=_make_fetch_map(),
                now_fn=lambda: 1000.0,
                log=lambda _: None,
            )
            self.assertEqual(rc, 0)
            self.assertTrue(nats.ensured)

            created_envs = [
                payload["environment"]
                for kind, payload in gh.calls
                if kind == "create_deployment"
            ]
            self.assertEqual(created_envs, ["azalea", "carbon"])

            azalea_dep = 100
            carbon_dep = 101
            self.assertEqual(
                nats.get("configs", "azalea"),
                f"/nix/store/aaaaaaaa11111111-nixos-system-azalea {azalea_dep} 901",
            )
            self.assertEqual(
                nats.get("configs", "carbon"),
                f"/nix/store/cccccccc11111111-nixos-system-carbon {carbon_dep} 902",
            )

            st = gh.statuses[azalea_dep][0]
            self.assertEqual(st["state"], "queued")
            self.assertEqual(
                st["log_url"],
                f"{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}",
            )
            self.assertEqual(st["environment_url"], f"{HYDRA_URL}/build/901")
            self.assertIn("azalea", st["description"])

            check = gh.check_runs[500]
            self.assertEqual(check["name"], "deploy/azalea")
            self.assertEqual(check["status"], "queued")
            self.assertEqual(check["head_sha"], SHA_A)

            # Re-running with identical store paths skips both hosts.
            call_count = len(gh.calls)
            rc2 = cli.run_notify(
                hydra_json_path=hydra_json,
                hydra_api=HYDRA_API,
                hydra_url=HYDRA_URL,
                nats=nats,
                gh=gh,
                repo=REPO,
                verify_signature=False,
                runlog_uuid_override=SAMPLE_UUID,
                fetch_json=_make_fetch_map(),
                now_fn=lambda: 1010.0,
                log=lambda _: None,
            )
            self.assertEqual(rc2, 0)
            self.assertEqual(len(gh.calls), call_count)

    def test_notify_supersedes_only_queued_previous_deployments(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp = Path(tmp_dir)
            hydra_json = _make_hydra_json(tmp)
            nats = FakeNatsKV()
            gh = FakeGitHubClient()

            # Pre-seed azalea (queued), dahlia (in_progress), nephele (success),
            # sakura (failure), carbon (inactive).
            states = {
                "azalea": "queued",
                "dahlia": "in_progress",
                "nephele": "success",
                "sakura": "failure",
                "carbon": "inactive",
            }
            for host, state in states.items():
                dep_id = gh.create_deployment(
                    REPO, ref=SHA_A, environment=host, description="old"
                )
                gh.create_deployment_status(
                    REPO, dep_id, state=state, description=f"old {state}"
                )
                check_id = gh.create_check_run(
                    REPO,
                    name=f"deploy/{host}",
                    head_sha=SHA_A,
                    status="queued" if state == "queued" else "in_progress",
                )
                meta = {
                    "host": host,
                    "rev": SHA_A,
                    "store_path": f"/nix/store/old-{host}",
                    "deployment_id": dep_id,
                    "active_deployment_id": dep_id,
                    "check_run_id": check_id,
                    "check_run_completed": state in ("success", "failure", "inactive"),
                    "log_url": f"{HYDRA_URL}/build/100/runcommandlog/{SAMPLE_UUID}",
                    "environment_url": f"{HYDRA_URL}/build/101",
                }
                nats.put_json("deploy_meta", f"dep_{dep_id}", meta)
                nats.put_json("deploy_meta", f"host_{host}", meta)
                nats.put("configs", host, f"/nix/store/old-{host} {dep_id} 101\n")

            new_builds = [
                {
                    "id": 910 + i,
                    "job": f"nixosConfigurations.{host}",
                    "buildstatus": 0,
                    "buildoutputs": {
                        "out": {"path": f"/nix/store/new0000{i}-nixos-system-{host}"}
                    },
                }
                for i, host in enumerate(states)
            ]

            rc = cli.run_notify(
                hydra_json_path=hydra_json,
                hydra_api=HYDRA_API,
                hydra_url=HYDRA_URL,
                nats=nats,
                gh=gh,
                repo=REPO,
                verify_signature=False,
                runlog_uuid_override=SAMPLE_UUID,
                fetch_json=_make_fetch_map(rev=SHA_B, builds=new_builds),
                now_fn=lambda: 2000.0,
                log=lambda _: None,
            )
            self.assertEqual(rc, 0)

            # azalea (queued) must be superseded -> inactive & check skipped.
            self.assertEqual(gh.statuses[100][-1]["state"], "inactive")
            self.assertIn(SHA_B[:8], gh.statuses[100][-1]["description"])
            self.assertEqual(gh.check_runs[500]["conclusion"], "skipped")

            # Others must NOT be touched.
            for dep_id, expected_last in [
                (101, "in_progress"),
                (102, "success"),
                (103, "failure"),
                (104, "inactive"),
            ]:
                self.assertEqual(gh.statuses[dep_id][-1]["state"], expected_last)
                self.assertEqual(len(gh.statuses[dep_id]), 1)

    def test_notify_signature_verification(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp = Path(tmp_dir)
            origin = tmp / "origin.git"
            work = tmp / "work"
            allowed = tmp / "allowed_signers"
            good_key = tmp / "good"
            bad_key = tmp / "bad"
            subprocess.run(
                ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(good_key)],
                check=True,
            )
            subprocess.run(
                ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(bad_key)],
                check=True,
            )
            good_pub = (tmp / "good.pub").read_text(encoding="utf-8").strip()
            allowed.write_text(
                f'sebastian@rasor.us namespaces="git" {good_pub}\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "init", "--bare", "-q", str(origin)], check=True)
            subprocess.run(["git", "init", "-q", str(work)], check=True)
            subprocess.run(
                ["git", "-C", str(work), "config", "user.name", "Test"], check=True
            )
            subprocess.run(
                ["git", "-C", str(work), "config", "user.email", "sebastian@rasor.us"],
                check=True,
            )
            (work / "f.txt").write_text("signed\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(work), "add", "f.txt"], check=True)
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(work),
                    "-c",
                    "gpg.format=ssh",
                    "-c",
                    f"user.signingkey={good_key}",
                    "commit",
                    "-q",
                    "-S",
                    "-m",
                    "good commit",
                ],
                check=True,
            )
            good_sha = subprocess.check_output(
                ["git", "-C", str(work), "rev-parse", "HEAD"], text=True
            ).strip()
            (work / "f.txt").write_text("bad\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(work), "add", "f.txt"], check=True)
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(work),
                    "-c",
                    "gpg.format=ssh",
                    "-c",
                    f"user.signingkey={bad_key}",
                    "commit",
                    "-q",
                    "-S",
                    "-m",
                    "bad commit",
                ],
                check=True,
            )
            bad_sha = subprocess.check_output(
                ["git", "-C", str(work), "rev-parse", "HEAD"], text=True
            ).strip()
            subprocess.run(
                ["git", "-C", str(work), "push", "-q", str(origin), "HEAD:refs/heads/main"],
                check=True,
            )

            hydra_json = _make_hydra_json(tmp)
            nats = FakeNatsKV()
            gh = FakeGitHubClient()

            # Trusted commit succeeds.
            rc_ok = cli.run_notify(
                hydra_json_path=hydra_json,
                hydra_api=HYDRA_API,
                hydra_url=HYDRA_URL,
                nats=nats,
                gh=gh,
                repo=REPO,
                verify_signature=True,
                allowed_signers=allowed,
                clone_url=str(origin),
                runlog_uuid_override=SAMPLE_UUID,
                fetch_json=_make_fetch_map(rev=good_sha),
                log=lambda _: None,
            )
            self.assertEqual(rc_ok, 0)

            # Untrusted commit is refused.
            rc_bad = cli.run_notify(
                hydra_json_path=hydra_json,
                hydra_api=HYDRA_API,
                hydra_url=HYDRA_URL,
                nats=FakeNatsKV(),
                gh=FakeGitHubClient(),
                repo=REPO,
                verify_signature=True,
                allowed_signers=allowed,
                clone_url=str(origin),
                runlog_uuid_override=SAMPLE_UUID,
                fetch_json=_make_fetch_map(rev=bad_sha),
                log=lambda _: None,
                err_log=lambda _: None,
            )
            self.assertEqual(rc_bad, 1)

    def test_notify_nats_publish_failure_marks_error_and_check_failure(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp = Path(tmp_dir)
            hydra_json = _make_hydra_json(tmp)
            nats = FakeNatsKV()
            nats.fail_put_buckets.add("configs")
            gh = FakeGitHubClient()

            rc = cli.run_notify(
                hydra_json_path=hydra_json,
                hydra_api=HYDRA_API,
                hydra_url=HYDRA_URL,
                nats=nats,
                gh=gh,
                repo=REPO,
                verify_signature=False,
                runlog_uuid_override=SAMPLE_UUID,
                fetch_json=_make_fetch_map(),
                now_fn=lambda: 1000.0,
                log=lambda _: None,
                err_log=lambda _: None,
            )
            self.assertEqual(rc, 1)
            self.assertEqual(gh.statuses[100][-1]["state"], "error")
            self.assertEqual(gh.check_runs[500]["status"], "completed")
            self.assertEqual(gh.check_runs[500]["conclusion"], "failure")


class TestStatusAndTimeouts(unittest.TestCase):
    def _seed_host(
        self,
        *,
        nats: FakeNatsKV,
        gh: FakeGitHubClient,
        host: str = "azalea",
        queued_at: int = 1000,
    ) -> tuple[int, int, str]:
        store_path = f"/nix/store/aaaaaaaa11111111-nixos-system-{host}"
        dep_id = gh.create_deployment(
            REPO, ref=SHA_A, environment=host, description=store_path
        )
        log_url = f"{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}"
        env_url = f"{HYDRA_URL}/build/901"
        gh.create_deployment_status(
            REPO,
            dep_id,
            state="queued",
            description=f"Queued for {host} (aaaaaaaa)",
            log_url=log_url,
            environment_url=env_url,
        )
        check_id = gh.create_check_run(
            REPO,
            name=f"deploy/{host}",
            head_sha=SHA_A,
            status="queued",
            details_url=log_url,
            external_id=str(dep_id),
        )
        meta = {
            "host": host,
            "rev": SHA_A,
            "store_path": store_path,
            "build_id": 901,
            "req_build_id": 900,
            "runlog_uuid": SAMPLE_UUID,
            "log_url": log_url,
            "environment_url": env_url,
            "deployment_id": dep_id,
            "active_deployment_id": dep_id,
            "check_run_id": check_id,
            "check_run_completed": False,
            "last_check_key": "queued",
            "queued_at": queued_at,
            "timed_out": False,
        }
        nats.put_json("deploy_meta", f"dep_{dep_id}", meta)
        nats.put_json("deploy_meta", f"host_{host}", meta)
        nats.put("configs", host, f"{store_path} {dep_id} 901\n")
        return dep_id, check_id, store_path

    def test_status_normal_phases_and_failure(self) -> None:
        nats = FakeNatsKV()
        gh = FakeGitHubClient()
        dep_id, check_id, store_path = self._seed_host(
            nats=nats, gh=gh, host="carbon"
        )
        reported: dict[int, tuple[str, str, str]] = {}

        # Without deploy_logs data, log_url/details_url fall back to Hydra RunCommand log.
        cli.handle_status_line(
            f"in_progress {store_path} {dep_id} 901",
            gh=gh,
            nats=nats,
            repo=REPO,
            hydra_url=HYDRA_URL,
            reported=reported,
            deploy_logs_url=DEPLOY_LOGS_URL,
            now_fn=lambda: 1005.0,
            log=lambda _: None,
        )
        hydra_runlog = f"{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}"
        self.assertEqual(gh.statuses[dep_id][-1]["log_url"], hydra_runlog)
        self.assertEqual(gh.check_runs[check_id]["details_url"], hydra_runlog)

        phases = [
            ("waiting_for_peers", "in_progress", "Waiting for peers"),
            ("realising", "in_progress", "Realising closure on carbon"),
            ("switching", "in_progress", "Running nixos-rebuild switch on carbon"),
        ]
        for phase, raw_state, expected_desc in phases:
            nats.put_json(
                "deploy_logs",
                f"carbon_{dep_id}",
                {
                    "host": "carbon",
                    "store_path": store_path,
                    "previous_path": "/nix/store/old00000-nixos-system-carbon",
                    "phase": phase,
                    "started_at": 1000,
                    "finished_at": None,
                    "diff": "",
                    "log": f"PRIVATE_LOG_{phase}\n",
                },
            )
            ok = cli.handle_status_line(
                f"{raw_state} {store_path} {dep_id} 901",
                gh=gh,
                nats=nats,
                repo=REPO,
                hydra_url=HYDRA_URL,
                reported=reported,
                deploy_logs_url=DEPLOY_LOGS_URL,
                now_fn=lambda: 1010.0,
                log=lambda _: None,
            )
            self.assertTrue(ok)
            self.assertIn(expected_desc, gh.statuses[dep_id][-1]["description"])
            self.assertEqual(gh.check_runs[check_id]["status"], "in_progress")

        nats.put_json(
            "deploy_logs",
            f"carbon_{dep_id}",
            {
                "host": "carbon",
                "store_path": store_path,
                "previous_path": "/nix/store/old00000-nixos-system-carbon",
                "phase": "succeeded",
                "started_at": 1000,
                "finished_at": 1025,
                "diff": "[U+] foo 1.0 -> 2.0\n",
                "log": "SECRET_SWITCH_OUTPUT\n",
            },
        )
        cli.handle_status_line(
            f"succeeded {store_path} {dep_id} 901",
            gh=gh,
            nats=nats,
            repo=REPO,
            hydra_url=HYDRA_URL,
            reported=reported,
            deploy_logs_url=DEPLOY_LOGS_URL,
            now_fn=lambda: 1025.0,
            log=lambda _: None,
        )
        expected_switch_url = f"{DEPLOY_LOGS_URL}/carbon/{dep_id}"
        self.assertEqual(gh.statuses[dep_id][-1]["state"], "success")
        self.assertEqual(gh.statuses[dep_id][-1]["log_url"], expected_switch_url)
        self.assertIn("25s", gh.statuses[dep_id][-1]["description"])
        self.assertEqual(gh.check_runs[check_id]["status"], "completed")
        self.assertEqual(gh.check_runs[check_id]["conclusion"], "success")
        self.assertEqual(gh.check_runs[check_id]["details_url"], expected_switch_url)
        self.assertIn("foo 1.0 -> 2.0", gh.check_runs[check_id]["output"]["text"])
        self.assertNotIn(
            "SECRET_SWITCH_OUTPUT", gh.check_runs[check_id]["output"]["text"]
        )
        self.assertIn(expected_switch_url, gh.check_runs[check_id]["output"]["summary"])
        self.assertIn(expected_switch_url, gh.check_runs[check_id]["output"]["text"])
        self.assertIn(hydra_runlog, gh.check_runs[check_id]["output"]["summary"])

        # Also test failed_realise and failed_switch descriptions.
        self.assertEqual(
            cli.format_status_description(
                gh_state="failure",
                phase="failed_realise",
                host="azalea",
                store_path=store_path,
            ),
            "Failed to realise closure on azalea",
        )
        self.assertEqual(
            cli.format_status_description(
                gh_state="failure",
                phase="failed_switch",
                host="azalea",
                store_path=store_path,
            ),
            "nixos-rebuild switch failed on azalea",
        )

    def test_timeout_marks_inactive_and_skips_active_hosts(self) -> None:
        nats = FakeNatsKV()
        gh = FakeGitHubClient()
        dep_idle, check_idle, _ = self._seed_host(
            nats=nats, gh=gh, host="azalea", queued_at=1000
        )
        dep_active, check_active, path_active = self._seed_host(
            nats=nats, gh=gh, host="dahlia", queued_at=1000
        )
        nats.put("status", "dahlia", f"in_progress {path_active} {dep_active} 901\n")

        # Not yet timed out at +899s.
        self.assertEqual(
            cli.check_queued_timeouts(
                gh=gh, nats=nats, repo=REPO, queued_timeout=900, now=1899.0, log=lambda _: None
            ),
            0,
        )

        # At +900s: azalea times out, dahlia does not.
        self.assertEqual(
            cli.check_queued_timeouts(
                gh=gh, nats=nats, repo=REPO, queued_timeout=900, now=1900.0, log=lambda _: None
            ),
            1,
        )
        self.assertEqual(gh.statuses[dep_idle][-1]["state"], "inactive")
        self.assertEqual(gh.check_runs[check_idle]["conclusion"], "skipped")
        self.assertTrue(nats.get_json("deploy_meta", "host_azalea")["timed_out"])
        # configs/azalea must remain untouched for wake-up recovery.
        self.assertIsNotNone(nats.get("configs", "azalea"))

        self.assertEqual(gh.statuses[dep_active][-1]["state"], "queued")
        self.assertIsNone(gh.check_runs[check_active]["conclusion"])

    def test_wakeup_after_timeout_same_deployment_and_new_check_run(self) -> None:
        nats = FakeNatsKV()
        gh = FakeGitHubClient(reject_inactive_transition=False)
        dep_id, old_check_id, store_path = self._seed_host(
            nats=nats, gh=gh, host="azalea", queued_at=1000
        )
        reported: dict[int, tuple[str, str, str]] = {}

        cli.check_queued_timeouts(
            gh=gh, nats=nats, repo=REPO, queued_timeout=900, reported=reported, now=2000.0, log=lambda _: None
        )
        self.assertEqual(gh.statuses[dep_id][-1]["state"], "inactive")
        self.assertEqual(gh.check_runs[old_check_id]["conclusion"], "skipped")

        # Host wakes up and starts switching.
        nats.put_json(
            "deploy_logs",
            f"azalea_{dep_id}",
            {
                "host": "azalea",
                "store_path": store_path,
                "previous_path": "/nix/store/old-azalea",
                "phase": "switching",
                "started_at": 5000,
                "finished_at": None,
                "diff": "",
                "log": "switching\n",
            },
        )
        cli.handle_status_line(
            f"in_progress {store_path} {dep_id} 901",
            gh=gh,
            nats=nats,
            repo=REPO,
            hydra_url=HYDRA_URL,
            reported=reported,
            now_fn=lambda: 5005.0,
            log=lambda _: None,
        )
        self.assertEqual(gh.statuses[dep_id][-1]["state"], "in_progress")
        new_meta = nats.get_json("deploy_meta", f"dep_{dep_id}")
        assert new_meta is not None
        new_check_id = new_meta["check_run_id"]
        self.assertNotEqual(new_check_id, old_check_id)
        self.assertEqual(gh.check_runs[new_check_id]["status"], "in_progress")
        self.assertIn(
            "offline timeout", gh.check_runs[new_check_id]["output"]["summary"]
        )

        # Host finishes -> PATCHes the new check run to success.
        nats.put_json(
            "deploy_logs",
            f"azalea_{dep_id}",
            {
                "host": "azalea",
                "store_path": store_path,
                "previous_path": "/nix/store/old-azalea",
                "phase": "succeeded",
                "started_at": 5000,
                "finished_at": 5012,
                "diff": "",
                "log": "ok\n",
            },
        )
        cli.handle_status_line(
            f"succeeded {store_path} {dep_id} 901",
            gh=gh,
            nats=nats,
            repo=REPO,
            hydra_url=HYDRA_URL,
            reported=reported,
            now_fn=lambda: 5012.0,
            log=lambda _: None,
        )
        self.assertEqual(gh.statuses[dep_id][-1]["state"], "success")
        self.assertEqual(gh.check_runs[new_check_id]["status"], "completed")
        self.assertEqual(gh.check_runs[new_check_id]["conclusion"], "success")
        self.assertEqual(len(gh.deployments), 1)

    def test_wakeup_after_timeout_422_creates_replacement_deployment(self) -> None:
        nats = FakeNatsKV()
        gh = FakeGitHubClient(reject_inactive_transition=True)
        dep_id, _, store_path = self._seed_host(
            nats=nats, gh=gh, host="azalea", queued_at=1000
        )
        reported: dict[int, tuple[str, str, str]] = {}

        cli.check_queued_timeouts(
            gh=gh, nats=nats, repo=REPO, queued_timeout=900, reported=reported, now=2000.0, log=lambda _: None
        )
        nats.put_json(
            "deploy_logs",
            f"azalea_{dep_id}",
            {
                "host": "azalea",
                "store_path": store_path,
                "previous_path": "/nix/store/old-azalea",
                "phase": "switching",
                "started_at": 5000,
                "finished_at": None,
                "diff": "",
                "log": "switching\n",
            },
        )
        cli.handle_status_line(
            f"in_progress {store_path} {dep_id} 901",
            gh=gh,
            nats=nats,
            repo=REPO,
            hydra_url=HYDRA_URL,
            reported=reported,
            deploy_logs_url=DEPLOY_LOGS_URL,
            now_fn=lambda: 5005.0,
            log=lambda _: None,
        )
        meta_after = nats.get_json("deploy_meta", f"dep_{dep_id}")
        assert meta_after is not None
        replacement_id = meta_after["active_deployment_id"]
        self.assertNotEqual(replacement_id, dep_id)
        # Log URL must still reference the original deployment_id matching deploy_logs.
        expected_switch_url = f"{DEPLOY_LOGS_URL}/azalea/{dep_id}"
        self.assertEqual(gh.statuses[replacement_id][-1]["state"], "in_progress")
        self.assertEqual(gh.statuses[replacement_id][-1]["log_url"], expected_switch_url)

        cli.handle_status_line(
            f"succeeded {store_path} {dep_id} 901",
            gh=gh,
            nats=nats,
            repo=REPO,
            hydra_url=HYDRA_URL,
            reported=reported,
            deploy_logs_url=DEPLOY_LOGS_URL,
            now_fn=lambda: 5015.0,
            log=lambda _: None,
        )
        self.assertEqual(gh.statuses[replacement_id][-1]["state"], "success")
        self.assertEqual(gh.statuses[replacement_id][-1]["log_url"], expected_switch_url)
        self.assertEqual(len(gh.deployments), 2)

    def test_legacy_status_without_meta_and_dedup(self) -> None:
        nats = FakeNatsKV()
        gh = FakeGitHubClient()
        dep_id = gh.create_deployment(REPO, ref=SHA_A, environment="nephele", description="legacy")
        reported: dict[int, tuple[str, str, str]] = {}

        line = f"succeeded /nix/store/12345678-nixos-system-nephele {dep_id} 777"
        self.assertTrue(
            cli.handle_status_line(
                line,
                gh=gh,
                nats=nats,
                repo=REPO,
                hydra_url=HYDRA_URL,
                reported=reported,
                log=lambda _: None,
            )
        )
        self.assertEqual(gh.statuses[dep_id][-1]["state"], "success")
        self.assertEqual(gh.statuses[dep_id][-1]["log_url"], f"{HYDRA_URL}/build/777")

        calls_before = len(gh.calls)
        self.assertTrue(
            cli.handle_status_line(
                line,
                gh=gh,
                nats=nats,
                repo=REPO,
                hydra_url=HYDRA_URL,
                reported=reported,
                log=lambda _: None,
            )
        )
        self.assertEqual(len(gh.calls), calls_before)


class TestLogServer(unittest.TestCase):
    def setUp(self) -> None:
        self.nats = FakeNatsKV()
        meta = {
            "host": "carbon",
            "rev": SHA_A,
            "store_path": "/nix/store/cccccccc11111111-nixos-system-carbon",
            "deployment_id": 100,
            "active_deployment_id": 100,
            "log_url": f"{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}",
            "environment_url": f"{HYDRA_URL}/build/902",
            "last_check_key": "success:succeeded:1025",
            "timed_out": False,
        }
        self.nats.put_json("deploy_meta", "dep_100", meta)
        self.nats.put_json("deploy_meta", "host_carbon", meta)
        self.nats.put_json(
            "deploy_logs",
            "carbon_100",
            {
                "host": "carbon",
                "store_path": "/nix/store/cccccccc11111111-nixos-system-carbon",
                "previous_path": "/nix/store/old00000-nixos-system-carbon",
                "phase": "succeeded",
                "started_at": 1000,
                "finished_at": 1025,
                "diff": "\x1b[32m[U+]\x1b[0m foo 1.0 -> 2.0\n",
                "log": "\x1b[31m<script>alert(1)</script>\x1b[0m\nswitch done\n",
            },
        )
        self.server, self.thread = cli.start_log_server("127.0.0.1:0", self.nats)
        host, port = self.server.server_address[:2]
        self.base_url = f"http://{host}:{port}"

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)

    def _get(self, path: str, *, method: str = "GET") -> tuple[int, dict[str, str], str]:
        req = urllib.request.Request(f"{self.base_url}{path}", method=method)
        try:
            with urllib.request.urlopen(req, timeout=5) as resp:
                return resp.status, dict(resp.headers.items()), resp.read().decode("utf-8")
        except urllib.error.HTTPError as exc:
            body = exc.read().decode("utf-8", errors="replace")
            headers = dict(exc.headers.items())
            exc.close()
            return exc.code, headers, body

    def test_healthz_and_index(self) -> None:
        status, headers, body = self._get("/healthz")
        self.assertEqual(status, 200)
        self.assertEqual(body, "ok\n")
        self.assertEqual(headers["Cache-Control"], "no-store")
        self.assertEqual(headers["X-Content-Type-Options"], "nosniff")

        status, headers, body = self._get("/")
        self.assertEqual(status, 200)
        self.assertIn("text/html", headers["Content-Type"])
        self.assertIn(
            "default-src 'none'; style-src 'unsafe-inline'",
            headers["Content-Security-Policy"],
        )
        self.assertIn('href="/carbon/100"', body)
        self.assertIn("succeeded", body)

    def test_html_and_raw_deploy_log(self) -> None:
        status, headers, body = self._get("/carbon/100")
        self.assertEqual(status, 200)
        self.assertIn("text/html", headers["Content-Type"])
        self.assertEqual(headers["Cache-Control"], "no-store")
        self.assertEqual(headers["X-Content-Type-Options"], "nosniff")
        self.assertIn(
            "default-src 'none'; style-src 'unsafe-inline'",
            headers["Content-Security-Policy"],
        )
        self.assertNotIn("<script>alert(1)</script>", body)
        self.assertIn("&lt;script&gt;alert(1)&lt;/script&gt;", body)
        self.assertNotIn("\x1b[", body)
        self.assertIn("foo 1.0 -&gt; 2.0", body)
        self.assertIn("switch done", body)
        self.assertIn(f"{HYDRA_URL}/build/902", body)
        self.assertIn(f"{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}", body)
        self.assertIn('href="/carbon/100.txt"', body)

        for raw_path in ("/carbon/100.txt", "/carbon/100?raw=1"):
            status, headers, body = self._get(raw_path)
            self.assertEqual(status, 200)
            self.assertIn("text/plain", headers["Content-Type"])
            self.assertNotIn("\x1b[", body)
            self.assertIn("foo 1.0 -> 2.0", body)
            self.assertIn("<script>alert(1)</script>", body)
            self.assertIn("switch done", body)

    def test_not_found_and_method_not_allowed(self) -> None:
        for bad_path in ("/carbon/999", "/../etc/passwd", "/carbon/abc", "/a/b/c", "/carbon//100"):
            status, _, _ = self._get(bad_path)
            self.assertEqual(status, 404, bad_path)

        status, _, _ = self._get("/carbon/100", method="POST")
        self.assertEqual(status, 405)


if __name__ == "__main__":
    unittest.main()
