import http.server
import importlib.machinery
import importlib.util
import io
import json
import os
import stat
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

SKILL_DIR = Path(__file__).resolve().parent.parent
DIX_DIFF_PATH = SKILL_DIR / "scripts" / "nix-config-dix-diff"
ANNOTATION_PATH = SKILL_DIR / "scripts" / "agy-conversation-annotation"


def load_script(name: str, path: Path):
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(name, loader)
    assert spec is not None
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


dix_diff = load_script("nix_config_dix_diff", DIX_DIFF_PATH)
conv_annot = load_script("agy_conversation_annotation", ANNOTATION_PATH)


def make_dix_json(diffs, paths=None, size_old=1024, size_new=2048):
    return json.dumps(
        {
            "diffs": diffs,
            "paths": paths or {"old": 10, "new": 12, "added": 3, "removed": 1},
            "size_old": size_old,
            "size_new": size_new,
        }
    )


class NixConfigDixDiffTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    def _mk_fake_path(self, name: str) -> str:
        p = self.root / name
        p.mkdir(parents=True, exist_ok=True)
        return str(p)

    def _mk_fake_dix(self, payloads: dict[tuple[str, str], tuple[str, str]]) -> str:
        script = self.root / "fake-dix"
        data_file = self.root / "fake-dix-data.json"
        serializable = {f"{k[0]}::{k[1]}": {"human": v[0], "json": v[1]} for k, v in payloads.items()}
        data_file.write_text(json.dumps(serializable), encoding="utf-8")
        script.write_text(
            f"#!{sys.executable}\n"
            "import json, sys\n"
            f"data = json.load(open({str(data_file)!r}))\n"
            "args = sys.argv[1:]\n"
            "is_json = '--output=json' in args\n"
            "key = f'{args[-2]}::{args[-1]}'\n"
            "print(data[key]['json' if is_json else 'human'], end='')\n",
            encoding="utf-8",
        )
        script.chmod(script.stat().st_mode | stat.S_IXUSR)
        return str(script)

    def test_markdown_and_split_dir_fits_in_body(self):
        old_a = self._mk_fake_path("old-a")
        new_a = self._mk_fake_path("new-a")
        pairs_file = self.root / "pairs.json"
        pairs_file.write_text(json.dumps({"nephele": {"old": old_a, "new": new_a}}), encoding="utf-8")

        j = make_dix_json(
            [
                {
                    "name": "age",
                    "status": "Upgraded",
                    "kind": "version",
                    "selection": "Selected",
                    "versions": [{"kind": "changed", "old": {"name": "1.0"}, "new": {"name": "1.1"}}],
                },
                {
                    "name": "foo",
                    "status": "Added",
                    "kind": "version",
                    "selection": "Unselected",
                    "versions": [{"kind": "added", "version": {"name": "2.0"}}],
                },
            ],
            size_old=1024 * 1024,
            size_new=2 * 1024 * 1024,
        )
        fake_dix = self._mk_fake_dix({(old_a, new_a): ("CHANGED (1)\n[U.] age 1.0 -> 1.1\n", j)})
        split_dir = self.root / "split"
        rc = dix_diff.main(
            [
                "--host-paths-json",
                str(pairs_file),
                "--dix-bin",
                fake_dix,
                "--split-dir",
                str(split_dir),
                "--max-body-bytes",
                "45000",
            ]
        )
        self.assertEqual(rc, 0)
        body = (split_dir / "body.md").read_text(encoding="utf-8")
        self.assertIn("| `nephele` | 1 | 1 | 0 | 10 -> 12 (+3, -1) | 1.00 MiB -> 2.00 MiB (+1.00 MiB) |", body)
        self.assertIn("<details>", body)
        self.assertEqual(list(split_dir.glob("comment-*.md")), [])

    def test_split_dir_overflows_into_multiple_comments(self):
        old_a = self._mk_fake_path("old-a")
        new_a = self._mk_fake_path("new-a")
        old_b = self._mk_fake_path("old-b")
        new_b = self._mk_fake_path("new-b")
        pairs_file = self.root / "pairs.json"
        pairs_file.write_text(
            json.dumps(
                {
                    "azalea": {"old": old_a, "new": new_a},
                    "carbon": {"old": old_b, "new": new_b},
                }
            ),
            encoding="utf-8",
        )
        j = make_dix_json([])
        big_line = "x" * 200 + "\n"
        fake_dix = self._mk_fake_dix(
            {
                (old_a, new_a): (big_line * 5, j),
                (old_b, new_b): (big_line * 5, j),
            }
        )
        split_dir = self.root / "split"
        rc = dix_diff.main(
            [
                "--host-paths-json",
                str(pairs_file),
                "--dix-bin",
                fake_dix,
                "--split-dir",
                str(split_dir),
                "--max-body-bytes",
                "400",
                "--max-comment-bytes",
                "1300",
            ]
        )
        self.assertEqual(rc, 0)
        body = (split_dir / "body.md").read_text(encoding="utf-8")
        self.assertIn("comment(s) below", body)
        self.assertNotIn("<details>", body)
        comments = sorted(split_dir.glob("comment-*.md"))
        self.assertEqual([p.name for p in comments], ["comment-1.md", "comment-2.md"])
        for idx, c in enumerate(comments, start=1):
            text = c.read_text(encoding="utf-8")
            self.assertTrue(text.startswith(f"<!-- nix-config-dix-diff:comment-{idx} -->\n\n"))
            self.assertLessEqual(len(text.encode("utf-8")), 1300)

    def test_notable_mode_deduplicates_across_hosts(self):
        old_a = self._mk_fake_path("old-a")
        new_a = self._mk_fake_path("new-a")
        old_b = self._mk_fake_path("old-b")
        new_b = self._mk_fake_path("new-b")
        pairs_file = self.root / "pairs.json"
        pairs_file.write_text(
            json.dumps(
                {
                    "azalea": {"old": old_a, "new": new_a},
                    "carbon": {"old": old_b, "new": new_b},
                }
            ),
            encoding="utf-8",
        )
        j_az = make_dix_json(
            [
                {
                    "name": "linux",
                    "status": "Upgraded",
                    "kind": "version",
                    "selection": "Unselected",
                    "versions": [{"kind": "changed", "old": {"name": "7.3"}, "new": {"name": "7.4"}}],
                },
                {
                    "name": "noise-lib",
                    "status": "Upgraded",
                    "kind": "version",
                    "selection": "Unselected",
                    "versions": [{"kind": "changed", "old": {"name": "1.0"}, "new": {"name": "1.1"}}],
                },
            ]
        )
        j_ca = make_dix_json(
            [
                {
                    "name": "linux",
                    "status": "Upgraded",
                    "kind": "version",
                    "selection": "Unselected",
                    "versions": [{"kind": "changed", "old": {"name": "7.3"}, "new": {"name": "7.4"}}],
                },
                {
                    "name": "redis",
                    "status": "Upgraded",
                    "kind": "version",
                    "selection": "Unselected",
                    "versions": [{"kind": "changed", "old": {"name": "8.6"}, "new": {"name": "8.10"}}],
                },
                {
                    "name": "age-plugin-tpm",
                    "status": "Upgraded",
                    "kind": "version",
                    "selection": "Unselected",
                    "versions": [{"kind": "changed", "old": {"name": "1.0.1"}, "new": {"name": "1.1.0"}}],
                },
                {
                    "name": "custom-tool",
                    "status": "Added",
                    "kind": "version",
                    "selection": "Selected",
                    "versions": [{"kind": "added", "version": {"name": "0.1"}}],
                },
            ]
        )
        fake_dix = self._mk_fake_dix(
            {(old_a, new_a): ("", j_az), (old_b, new_b): ("", j_ca)}
        )
        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = dix_diff.main(
                [
                    "--host-paths-json",
                    str(pairs_file),
                    "--dix-bin",
                    fake_dix,
                    "--mode",
                    "notable",
                ]
            )
        self.assertEqual(rc, 0)
        out = buf.getvalue()
        self.assertIn("- `linux`: `7.3` -> `7.4` (hosts: azalea, carbon)", out)
        self.assertIn("- `redis`: `8.6` -> `8.10` (hosts: carbon)", out)
        self.assertIn("- `age-plugin-tpm`: `1.0.1` -> `1.1.0` (hosts: carbon)", out)
        self.assertIn("- `custom-tool`: `0.1` (hosts: carbon)", out)
        self.assertNotIn("noise-lib", out)

    def test_sync_pr_comments_lifecycle(self):
        comments_db: list[dict] = [{"id": 100, "body": "Human review note"}]
        next_id = [200]
        calls: list[tuple[str, str, dict | None]] = []

        def fake_gh_api(_gh_bin, endpoint, *, method="GET", payload=None, paginate=False):
            calls.append((method, endpoint, payload))
            if method == "GET":
                return [dict(c) for c in comments_db]
            if method == "POST":
                cid = next_id[0]
                next_id[0] += 1
                comments_db.append({"id": cid, "body": payload["body"]})
                return {"id": cid}
            if method == "PATCH":
                cid = int(endpoint.rsplit("/", 1)[1])
                for c in comments_db:
                    if c["id"] == cid:
                        c["body"] = payload["body"]
                return {"id": cid}
            if method == "DELETE":
                cid = int(endpoint.rsplit("/", 1)[1])
                comments_db[:] = [c for c in comments_db if c["id"] != cid]
                return None
            raise AssertionError(f"Unexpected method: {method}")

        with mock.patch.object(dix_diff, "run_gh_api", side_effect=fake_gh_api):
            # Initial run creates two overflow comments.
            res1 = dix_diff.sync_pr_comments(
                "owner/repo",
                77,
                [
                    "<!-- nix-config-dix-diff:comment-1 -->\n\nv1-c1\n",
                    "<!-- nix-config-dix-diff:comment-2 -->\n\nv1-c2\n",
                ],
                "gh",
            )
            self.assertEqual(res1, {"updated": 0, "created": 2, "deleted": 0})
            self.assertEqual([c["id"] for c in comments_db], [100, 200, 201])

            # Inject a duplicate for comment-1; shrink to 1 comment -> update 200, delete dup & stale 201.
            comments_db.append({"id": 205, "body": "<!-- nix-config-dix-diff:comment-1 -->\n\ndup\n"})
            res2 = dix_diff.sync_pr_comments(
                "owner/repo",
                77,
                ["<!-- nix-config-dix-diff:comment-1 -->\n\nv2-c1\n"],
                "gh",
            )
            self.assertEqual(res2, {"updated": 1, "created": 0, "deleted": 2})
            self.assertEqual(
                comments_db,
                [
                    {"id": 100, "body": "Human review note"},
                    {"id": 200, "body": "<!-- nix-config-dix-diff:comment-1 -->\n\nv2-c1\n"},
                ],
            )

            # Empty desired list (diffs now fit in body.md) removes remaining marked comment, preserves human comment.
            res3 = dix_diff.sync_pr_comments("owner/repo", 77, [], "gh")
            self.assertEqual(res3, {"updated": 0, "created": 0, "deleted": 1})
            self.assertEqual(comments_db, [{"id": 100, "body": "Human review note"}])

    def test_sync_comments_cli_validation(self):
        with self.assertRaisesRegex(RuntimeError, "--sync-comments requires pr_number"):
            dix_diff.main(["--sync-comments", "--split-dir", str(self.root / "split")])

        with self.assertRaisesRegex(RuntimeError, "--sync-comments requires --split-dir"):
            dix_diff.main(["42", "--sync-comments"])

    def test_identical_store_paths_skip_dix(self):
        same = self._mk_fake_path("same")
        pairs_file = self.root / "pairs.json"
        pairs_file.write_text(json.dumps({"nephele": {"old": same, "new": same}}), encoding="utf-8")
        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = dix_diff.main(
                [
                    "--host-paths-json",
                    str(pairs_file),
                    "--dix-bin",
                    "/nonexistent/dix",
                ]
            )
        self.assertEqual(rc, 0)
        self.assertIn("No closure changes.", buf.getvalue())

    def test_hydra_fallback_to_deploy_logs_and_rejects_failed_pr(self):
        fallback_old = self._mk_fake_path("fb-old")
        pr_new = self._mk_fake_path("pr-new")
        responses = {
            "http://hydra/jobset/nix-config/main/latest-eval": {"id": 1},
            "http://hydra/jobset/nix-config/pr-42/latest-eval": {"id": 2},
            "http://hydra/eval/1/builds": [
                {
                    "id": 10,
                    "job": "nixosConfigurations.nephele",
                    "finished": 1,
                    "buildstatus": 0,
                    "buildoutputs": {"out": {"path": str(self.root / "missing-old")}},
                }
            ],
            "http://hydra/eval/2/builds": [
                {
                    "id": 20,
                    "job": "nixosConfigurations.nephele",
                    "finished": 1,
                    "buildstatus": 0,
                    "buildoutputs": {"out": {"path": pr_new}},
                }
            ],
            "http://deploy/status.json": {
                "hosts": [
                    {
                        "host": "nephele",
                        "desired_store_path": fallback_old,
                        "current_system": fallback_old,
                    }
                ]
            },
        }
        with mock.patch.object(dix_diff, "fetch_json", side_effect=lambda url: responses[url]):
            pairs = dix_diff.resolve_host_pairs(42, "http://hydra", "http://deploy", "nix-config", None)
        self.assertEqual(pairs["nephele"], {"old": fallback_old, "new": pr_new})

        responses["http://hydra/eval/2/builds"][0]["buildstatus"] = 2
        with mock.patch.object(dix_diff, "fetch_json", side_effect=lambda url: responses[url]):
            with self.assertRaisesRegex(RuntimeError, "not all finished and green"):
                dix_diff.resolve_host_pairs(42, "http://hydra", "http://deploy", "nix-config", None)


class AgyConversationAnnotationTests(unittest.TestCase):
    def _start_mock_server(self, *, drop_archived: bool = False):
        state = {"requests": [], "annotations": {"title": "Initial"}}

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length).decode("utf-8"))
                state["requests"].append((self.path, dict(self.headers), body))
                if self.path.endswith("/GetConversation"):
                    resp = {
                        "id": body["conversationId"],
                        "annotations": dict(state["annotations"]),
                        "state": {"runState": "RUN_STATE_IDLE"},
                    }
                elif self.path.endswith("/UpdateConversation"):
                    patch = dict(body.get("annotations", {}))
                    if drop_archived:
                        patch.pop("archived", None)
                    state["annotations"].update(patch)
                    resp = {"id": body["conversationId"], "annotations": dict(state["annotations"])}
                else:
                    self.send_response(404)
                    self.end_headers()
                    return
                encoded = json.dumps(resp).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.end_headers()
                self.wfile.write(encoded)

            def log_message(self, _fmt, *_args):
                pass

        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.shutdown)
        self.addCleanup(server.server_close)
        addr = f"127.0.0.1:{server.server_address[1]}"
        return addr, state

    def test_show_and_archive_with_headers(self):
        addr, state = self._start_mock_server()
        env = {
            "ANTIGRAVITY_LS_ADDRESS": addr,
            "ANTIGRAVITY_CSRF_TOKEN": "tok-123",
            "ANTIGRAVITY_CONVERSATION_ID": "conv-abc",
        }
        buf = io.StringIO()
        with mock.patch.dict(os.environ, env, clear=False), redirect_stdout(buf):
            rc = conv_annot.main(["--show"])
        self.assertEqual(rc, 0)
        self.assertEqual(json.loads(buf.getvalue())["annotations"]["title"], "Initial")

        buf = io.StringIO()
        with mock.patch.dict(os.environ, env, clear=False), redirect_stdout(buf):
            rc = conv_annot.main(["--title", "nix-config update — PR #99", "--archive"])
        self.assertEqual(rc, 0)
        out = json.loads(buf.getvalue())
        self.assertEqual(out["annotations"]["title"], "nix-config update — PR #99")
        self.assertTrue(out["annotations"]["archived"])

        self.assertEqual(len(state["requests"]), 3)
        for _path, headers, _body in state["requests"]:
            lower = {k.lower(): v for k, v in headers.items()}
            self.assertEqual(lower["connect-protocol-version"], "1")
            self.assertEqual(lower["x-antigravity-csrf-token"], "tok-123")
            self.assertEqual(lower["content-type"], "application/json")

    def test_missing_env_and_verification_mismatch(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            with self.assertRaisesRegex(RuntimeError, "ANTIGRAVITY_LS_ADDRESS"):
                conv_annot.main(["--show"])

        addr, _state = self._start_mock_server(drop_archived=True)
        env = {
            "ANTIGRAVITY_LS_ADDRESS": addr,
            "ANTIGRAVITY_CSRF_TOKEN": "tok-123",
            "ANTIGRAVITY_CONVERSATION_ID": "conv-abc",
        }
        with mock.patch.dict(os.environ, env, clear=False):
            with self.assertRaisesRegex(RuntimeError, "did not persist"):
                conv_annot.main(["--archive"])


if __name__ == "__main__":
    unittest.main()
