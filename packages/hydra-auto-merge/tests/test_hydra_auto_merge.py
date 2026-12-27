from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from hydra_auto_merge import cli


class FakeGitHubClient:
    def __init__(
        self,
        *,
        pulls_list: list[dict],
        full_prs: dict[int, dict],
        statuses: dict[str, dict],
        main_sha: str,
        pulls_status: int = 200,
    ) -> None:
        self.token = "ghs_test"
        self.pulls_list = pulls_list
        self.full_prs = full_prs
        self.statuses = statuses
        self.main_sha = main_sha
        self.pulls_status = pulls_status
        self.calls: list[tuple[str, str, dict | None, str | None]] = []
        self.patches: list[tuple[str, dict]] = []

    def request(
        self,
        method: str,
        path: str,
        *,
        body: dict | None = None,
        if_none_match: str | None = None,
    ) -> tuple[int, object | None, dict[str, str]]:
        self.calls.append((method, path, body, if_none_match))
        if method == "GET" and path.startswith("/repos/") and "/pulls?" in path:
            if self.pulls_status == 304:
                return 304, None, {}
            return 200, self.pulls_list, {"etag": '"etag-1"'}
        if method == "GET" and path.endswith("/status"):
            sha = path.split("/commits/", 1)[1].split("/status", 1)[0]
            return 200, self.statuses.get(sha, {"statuses": []}), {}
        if method == "GET" and "/pulls/" in path:
            num = int(path.rsplit("/", 1)[1])
            return 200, self.full_prs[num], {}
        if method == "GET" and "/git/ref/heads/" in path:
            return 200, {"object": {"sha": self.main_sha}}, {}
        if method == "PATCH" and "/git/refs/heads/" in path:
            assert body is not None
            self.patches.append((path, body))
            return 200, {"object": {"sha": body["sha"]}}, {}
        raise AssertionError(f"Unexpected request: {method} {path}")


class GitRepoFixture:
    def __init__(self, root: Path) -> None:
        self.root = root
        self.origin = root / "origin.git"
        self.work = root / "work"
        self.allowed_signers = root / "allowed_signers"
        self.good_key = self._gen_key("good")
        self.bad_key = self._gen_key("bad")
        good_pub = (root / "good.pub").read_text(encoding="utf-8").strip()
        self.allowed_signers.write_text(
            f'sebastian@rasor.us namespaces="git" {good_pub}\n',
            encoding="utf-8",
        )
        subprocess.run(["git", "init", "--bare", "-q", str(self.origin)], check=True)
        subprocess.run(["git", "init", "-q", str(self.work)], check=True)
        self._git("config", "user.name", "Test")
        self._git("config", "user.email", "test@rasor.us")
        self._git("remote", "add", "origin", str(self.origin))
        self.base_sha = self._commit("base.txt", "base\n", "base commit")
        self._git("push", "-q", "origin", "HEAD:refs/heads/main")

    def _gen_key(self, name: str) -> Path:
        priv = self.root / name
        subprocess.run(
            ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(priv)],
            check=True,
        )
        return priv

    def _git(self, *args: str, env: dict[str, str] | None = None) -> str:
        proc = subprocess.run(
            ["git", "-C", str(self.work), *args],
            capture_output=True,
            text=True,
            check=True,
            env=env,
        )
        return proc.stdout.strip()

    def _commit(
        self,
        filename: str,
        content: str,
        message: str,
        *,
        sign_key: Path | None = None,
    ) -> str:
        (self.work / filename).write_text(content, encoding="utf-8")
        self._git("add", filename)
        args = ["commit", "-q", "-m", message]
        if sign_key is not None:
            args = [
                "-c",
                "gpg.format=ssh",
                "-c",
                f"user.signingkey={sign_key}",
                "commit",
                "-q",
                "-S",
                "-m",
                message,
            ]
        else:
            args = ["commit", "-q", "--no-gpg-sign", "-m", message]
        self._git(*args)
        return self._git("rev-parse", "HEAD")

    def push_pr_ref(self, pr_num: int, sha: str) -> None:
        self._git("push", "-q", "--force", "origin", f"{sha}:refs/pull/{pr_num}/head")

    def make_verifier(self):
        origin_url = str(self.origin)

        def _verify(**kwargs):
            return cli.verify_pr_commit(**kwargs, clone_url=origin_url)

        return _verify


def _pr_item(num: int, sha: str, *, draft: bool = False, commits: int = 1) -> dict:
    return {
        "number": num,
        "state": "open",
        "draft": draft,
        "commits": commits,
        "base": {"ref": "main"},
        "head": {"sha": sha},
    }


def _success_status(sha: str) -> dict[str, dict]:
    return {sha: {"statuses": [{"context": "ci/hydra:required", "state": "success"}]}}


class HydraAutoMergeTests(unittest.TestCase):
    def test_valid_signed_pr_fast_forwards_main(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fx = GitRepoFixture(Path(tmp))
            head_sha = fx._commit("a.txt", "ok\n", "signed", sign_key=fx.good_key)
            fx.push_pr_ref(10, head_sha)
            pr = _pr_item(10, head_sha)
            client = FakeGitHubClient(
                pulls_list=[pr],
                full_prs={10: pr},
                statuses=_success_status(head_sha),
                main_sha=fx.base_sha,
            )
            state = cli.PollState()
            logs: list[str] = []
            merged = cli.run_once(
                client=client,
                state=state,
                repo="owner/repo",
                base="main",
                required_context="ci/hydra:required",
                allowed_signers=fx.allowed_signers,
                verifier=fx.make_verifier(),
                log=logs.append,
            )
            self.assertEqual(merged, 1)
            self.assertEqual(
                client.patches,
                [("/repos/owner/repo/git/refs/heads/main", {"sha": head_sha, "force": False})],
            )
            self.assertIsNone(state.pulls_etag)

    def test_unsigned_commit_rejected_and_cached(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fx = GitRepoFixture(Path(tmp))
            head_sha = fx._commit("u.txt", "unsigned\n", "unsigned")
            fx.push_pr_ref(11, head_sha)
            pr = _pr_item(11, head_sha)
            client = FakeGitHubClient(
                pulls_list=[pr],
                full_prs={11: pr},
                statuses=_success_status(head_sha),
                main_sha=fx.base_sha,
            )
            state = cli.PollState()
            verifier = mock.Mock(side_effect=fx.make_verifier())
            merged1 = cli.run_once(
                client=client,
                state=state,
                repo="owner/repo",
                base="main",
                required_context="ci/hydra:required",
                allowed_signers=fx.allowed_signers,
                verifier=verifier,
                log=lambda _: None,
            )
            self.assertEqual(merged1, 0)
            self.assertEqual(verifier.call_count, 1)
            self.assertEqual(client.patches, [])
            self.assertEqual(state.skipped[11], (head_sha, "unsigned"))

            # Second poll skips without re-fetching git objects.
            merged2 = cli.run_once(
                client=client,
                state=state,
                repo="owner/repo",
                base="main",
                required_context="ci/hydra:required",
                allowed_signers=fx.allowed_signers,
                verifier=verifier,
                log=lambda _: None,
            )
            self.assertEqual(merged2, 0)
            self.assertEqual(verifier.call_count, 1)

    def test_untrusted_key_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fx = GitRepoFixture(Path(tmp))
            head_sha = fx._commit("b.txt", "bad\n", "bad key", sign_key=fx.bad_key)
            fx.push_pr_ref(12, head_sha)
            pr = _pr_item(12, head_sha)
            client = FakeGitHubClient(
                pulls_list=[pr],
                full_prs={12: pr},
                statuses=_success_status(head_sha),
                main_sha=fx.base_sha,
            )
            state = cli.PollState()
            merged = cli.run_once(
                client=client,
                state=state,
                repo="owner/repo",
                base="main",
                required_context="ci/hydra:required",
                allowed_signers=fx.allowed_signers,
                verifier=fx.make_verifier(),
                log=lambda _: None,
            )
            self.assertEqual(merged, 0)
            self.assertEqual(client.patches, [])
            self.assertEqual(state.skipped[12], (head_sha, "unsigned"))

    def test_merge_commit_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fx = GitRepoFixture(Path(tmp))
            side_sha = fx._commit("s1.txt", "s1\n", "side", sign_key=fx.good_key)
            fx._git("checkout", "-q", fx.base_sha)
            fx._commit("m1.txt", "m1\n", "main2", sign_key=fx.good_key)
            fx._git(
                "-c",
                "gpg.format=ssh",
                "-c",
                f"user.signingkey={fx.good_key}",
                "merge",
                "-q",
                "--no-ff",
                "-S",
                "-m",
                "merge",
                side_sha,
            )
            merge_sha = fx._git("rev-parse", "HEAD")
            fx.push_pr_ref(13, merge_sha)
            pr = _pr_item(13, merge_sha)
            client = FakeGitHubClient(
                pulls_list=[pr],
                full_prs={13: pr},
                statuses=_success_status(merge_sha),
                main_sha=fx.base_sha,
            )
            state = cli.PollState()
            merged = cli.run_once(
                client=client,
                state=state,
                repo="owner/repo",
                base="main",
                required_context="ci/hydra:required",
                allowed_signers=fx.allowed_signers,
                verifier=fx.make_verifier(),
                log=lambda _: None,
            )
            self.assertEqual(merged, 0)
            self.assertEqual(state.skipped[13], (merge_sha, "invalid_parents"))

    def test_outdated_parent_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fx = GitRepoFixture(Path(tmp))
            head_sha = fx._commit("o.txt", "old\n", "old parent", sign_key=fx.good_key)
            fx.push_pr_ref(14, head_sha)
            other_main = "f" * 40
            pr = _pr_item(14, head_sha)
            client = FakeGitHubClient(
                pulls_list=[pr],
                full_prs={14: pr},
                statuses=_success_status(head_sha),
                main_sha=other_main,
            )
            state = cli.PollState()
            merged = cli.run_once(
                client=client,
                state=state,
                repo="owner/repo",
                base="main",
                required_context="ci/hydra:required",
                allowed_signers=fx.allowed_signers,
                verifier=fx.make_verifier(),
                log=lambda _: None,
            )
            self.assertEqual(merged, 0)
            self.assertEqual(state.skipped[14], (head_sha, f"outdated:{other_main}"))

    def test_multi_commit_and_draft_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fx = GitRepoFixture(Path(tmp))
            pr_multi = _pr_item(15, "a" * 40, commits=2)
            pr_draft = _pr_item(16, "b" * 40, draft=True)
            client = FakeGitHubClient(
                pulls_list=[pr_multi, pr_draft],
                full_prs={15: pr_multi, 16: pr_draft},
                statuses=_success_status("a" * 40),
                main_sha=fx.base_sha,
            )
            state = cli.PollState()
            merged = cli.run_once(
                client=client,
                state=state,
                repo="owner/repo",
                base="main",
                required_context="ci/hydra:required",
                allowed_signers=fx.allowed_signers,
                verifier=fx.make_verifier(),
                log=lambda _: None,
            )
            self.assertEqual(merged, 0)
            self.assertEqual(state.skipped[15], ("a" * 40, f"multi_commit:{fx.base_sha}"))
            self.assertNotIn(16, state.skipped)

    def test_multi_commit_recovers_after_retarget(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fx = GitRepoFixture(Path(tmp))
            head_sha = fx._commit("rt.txt", "retarget\n", "retarget", sign_key=fx.good_key)
            fx.push_pr_ref(19, head_sha)
            pr_list_item = _pr_item(19, head_sha, commits=2)
            client = FakeGitHubClient(
                pulls_list=[pr_list_item],
                full_prs={19: _pr_item(19, head_sha, commits=2)},
                statuses=_success_status(head_sha),
                main_sha=fx.base_sha,
            )
            state = cli.PollState()
            logs: list[str] = []

            merged1 = cli.run_once(
                client=client,
                state=state,
                repo="owner/repo",
                base="main",
                required_context="ci/hydra:required",
                allowed_signers=fx.allowed_signers,
                verifier=fx.make_verifier(),
                log=logs.append,
            )
            self.assertEqual(merged1, 0)
            self.assertEqual(len(logs), 1)
            self.assertEqual(state.skipped[19], (head_sha, f"multi_commit:{fx.base_sha}"))

            # Second poll with unchanged transient multi_commit does not spam logs.
            merged2 = cli.run_once(
                client=client,
                state=state,
                repo="owner/repo",
                base="main",
                required_context="ci/hydra:required",
                allowed_signers=fx.allowed_signers,
                verifier=fx.make_verifier(),
                log=logs.append,
            )
            self.assertEqual(merged2, 0)
            self.assertEqual(len(logs), 1)

            # Once GitHub finishes retargeting and reports 1 commit, PR merges cleanly.
            client.full_prs[19] = _pr_item(19, head_sha, commits=1)
            merged3 = cli.run_once(
                client=client,
                state=state,
                repo="owner/repo",
                base="main",
                required_context="ci/hydra:required",
                allowed_signers=fx.allowed_signers,
                verifier=fx.make_verifier(),
                log=logs.append,
            )
            self.assertEqual(merged3, 1)
            self.assertEqual(
                client.patches,
                [("/repos/owner/repo/git/refs/heads/main", {"sha": head_sha, "force": False})],
            )

    def test_pending_status_retries_until_success(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fx = GitRepoFixture(Path(tmp))
            head_sha = fx._commit("p.txt", "pending\n", "pending", sign_key=fx.good_key)
            fx.push_pr_ref(17, head_sha)
            pr = _pr_item(17, head_sha)
            client = FakeGitHubClient(
                pulls_list=[pr],
                full_prs={17: pr},
                statuses={head_sha: {"statuses": [{"context": "ci/hydra:required", "state": "pending"}]}},
                main_sha=fx.base_sha,
            )
            state = cli.PollState()
            self.assertEqual(
                cli.run_once(
                    client=client,
                    state=state,
                    repo="owner/repo",
                    base="main",
                    required_context="ci/hydra:required",
                    allowed_signers=fx.allowed_signers,
                    verifier=fx.make_verifier(),
                    log=lambda _: None,
                ),
                0,
            )
            self.assertNotIn(17, state.skipped)

            client.statuses = _success_status(head_sha)
            self.assertEqual(
                cli.run_once(
                    client=client,
                    state=state,
                    repo="owner/repo",
                    base="main",
                    required_context="ci/hydra:required",
                    allowed_signers=fx.allowed_signers,
                    verifier=fx.make_verifier(),
                    log=lambda _: None,
                ),
                1,
            )

    def test_fetch_head_mismatch_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fx = GitRepoFixture(Path(tmp))
            real_sha = fx._commit("r.txt", "real\n", "real", sign_key=fx.good_key)
            fx.push_pr_ref(18, real_sha)
            wrong_sha = "1" * 40
            reason, _ = cli.verify_pr_commit(
                repo="owner/repo",
                pr_num=18,
                head_sha=wrong_sha,
                main_sha=fx.base_sha,
                allowed_signers=fx.allowed_signers,
                token="ghs_test",
                clone_url=str(fx.origin),
            )
            self.assertEqual(reason, "sha_mismatch")

    def test_etag_304_empty_list_makes_single_call(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fx = GitRepoFixture(Path(tmp))
            client = FakeGitHubClient(
                pulls_list=[],
                full_prs={},
                statuses={},
                main_sha=fx.base_sha,
                pulls_status=304,
            )
            state = cli.PollState(pulls_etag='"etag-1"', cached_pulls=[])
            merged = cli.run_once(
                client=client,
                state=state,
                repo="owner/repo",
                base="main",
                required_context="ci/hydra:required",
                allowed_signers=fx.allowed_signers,
                verifier=fx.make_verifier(),
                log=lambda _: None,
            )
            self.assertEqual(merged, 0)
            self.assertEqual(len(client.calls), 1)
            self.assertEqual(client.calls[0][3], '"etag-1"')

    def test_missing_credentials_waits_gracefully(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            with (
                mock.patch.object(cli, "fetch_app_token", return_value=None),
                mock.patch("builtins.print") as print_mock,
            ):
                rc = cli.main(
                    [
                        "--allowed-signers",
                        os.path.join(tmp, "allowed_signers"),
                        "--github-app-dir",
                        tmp,
                        "--once",
                    ]
                )
            self.assertEqual(rc, 0)
            print_mock.assert_called_once()

    def test_startup_logs_watching_once(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            with (
                mock.patch.object(cli, "fetch_app_token", return_value="ghs_test"),
                mock.patch.object(cli, "run_once", return_value=0),
                mock.patch("builtins.print") as print_mock,
            ):
                rc = cli.main(
                    [
                        "--repo",
                        "owner/repo",
                        "--base",
                        "main",
                        "--poll-interval",
                        "20",
                        "--allowed-signers",
                        os.path.join(tmp, "allowed_signers"),
                        "--github-app-dir",
                        tmp,
                        "--once",
                    ]
                )
            self.assertEqual(rc, 0)
            print_mock.assert_called_once_with(
                "Watching owner/repo (base=main, interval=20s)",
                flush=True,
            )


if __name__ == "__main__":
    unittest.main()
