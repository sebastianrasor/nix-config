//! Offline integration tests for `hydra-auto-merge`.
#![expect(
    clippy::significant_drop_tightening,
    reason = "mockito server must stay alive across HTTP requests and mock assertions"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::Result;
use mockito::{Matcher, Mock, Server, ServerGuard};
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::TempDir;
use url::Url;

use hydra_auto_merge::git::{GitRemote, SkipReason, VerifyRequest, short_sha, verify_pr_commit};
use hydra_auto_merge::github::{GitHubClient, PullsPage, Repo};
use hydra_auto_merge::merge::{AutoMerger, MergeConfig, WatchPhase};

struct MockGitHub {
    server: ServerGuard,
}

impl MockGitHub {
    fn new() -> Self {
        Self {
            server: Server::new(),
        }
    }

    fn client(&self) -> GitHubClient {
        let base = Url::parse(&format!("{}/", self.server.url())).expect("mockito url");
        GitHubClient::new(&base, "owner/repo".parse().expect("valid repo")).expect("build client")
    }

    fn reset(&mut self) {
        self.server.reset();
    }

    fn get_json(&mut self, path: &str, body: &Value) -> Mock {
        self.server
            .mock("GET", path)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body.to_string())
            .create()
    }

    fn mock_pulls_builder(&mut self, base: &str, pulls: &Value, etag: Option<&str>) -> Mock {
        let mut m = self
            .server
            .mock("GET", "/repos/owner/repo/pulls")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("state".into(), "open".into()),
                Matcher::UrlEncoded("base".into(), base.into()),
                Matcher::UrlEncoded("per_page".into(), "100".into()),
            ]))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(pulls.to_string());
        if let Some(tag) = etag {
            m = m.with_header("ETag", tag);
        }
        m
    }

    fn mock_pulls(&mut self, base: &str, pulls: &Value, etag: Option<&str>) -> Mock {
        self.mock_pulls_builder(base, pulls, etag).create()
    }

    fn mock_status_page(
        &mut self,
        sha: &str,
        page: usize,
        body: &Value,
        link: Option<&str>,
    ) -> Mock {
        let mut m = self
            .server
            .mock(
                "GET",
                format!("/repos/owner/repo/commits/{sha}/status").as_str(),
            )
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("per_page".into(), "100".into()),
                Matcher::UrlEncoded("page".into(), page.to_string()),
            ]))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body.to_string());
        if let Some(link) = link {
            m = m.with_header("Link", link);
        }
        m.create()
    }

    fn mock_status(&mut self, sha: &str, state: &str) -> Mock {
        let body = json!({
            "total_count": 1,
            "statuses": [{ "context": "ci/hydra:required", "state": state }],
        });
        self.mock_status_page(sha, 1, &body, None)
    }

    fn mock_pull(&mut self, num: u64, pr: &Value) -> Mock {
        self.get_json(&format!("/repos/owner/repo/pulls/{num}"), pr)
    }

    fn mock_head_sha(&mut self, branch: &str, sha: &str) -> Mock {
        self.get_json(
            &format!("/repos/owner/repo/git/ref/heads/{branch}"),
            &json!({ "object": { "sha": sha } }),
        )
    }

    fn mock_patch(&mut self, sha: &str, status: usize, body: &str) -> Mock {
        self.server
            .mock("PATCH", "/repos/owner/repo/git/refs/heads/main")
            .match_header("content-type", "application/json; charset=utf-8")
            .match_body(Matcher::Json(json!({ "sha": sha, "force": false })))
            .with_status(status)
            .with_body(body)
            .expect(1)
            .create()
    }

    fn mock_single_pr(&mut self, num: u64, sha: &str, commits: u64, main_sha: &str) {
        let pr = pr_json(num, sha, false, commits);
        self.mock_pulls("main", &json!([pr]), Some("\"etag-1\""));
        self.mock_status(sha, "success");
        self.mock_pull(num, &pr);
        self.mock_head_sha("main", main_sha);
    }
}

struct GitRepoFixture {
    tmp: TempDir,
    origin: PathBuf,
    work: PathBuf,
    allowed_signers: PathBuf,
    good_key: PathBuf,
    bad_key: PathBuf,
    base_sha: String,
}

impl GitRepoFixture {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        let (origin, work, allowed_signers) = (
            root.join("origin.git"),
            root.join("work"),
            root.join("allowed_signers"),
        );
        let (good_key, bad_key) = (gen_key(root, "good"), gen_key(root, "bad"));
        let good_pub = fs::read_to_string(root.join("good.pub")).expect("good.pub");
        fs::write(
            &allowed_signers,
            format!(
                "sebastian@rasor.us namespaces=\"git\" {}\n",
                good_pub.trim()
            ),
        )
        .expect("signers");
        run_cmd(
            Command::new("git")
                .args(["init", "--bare", "-q"])
                .arg(&origin),
        );
        run_cmd(Command::new("git").args(["init", "-q"]).arg(&work));
        let mut fx = Self {
            tmp,
            origin,
            work,
            allowed_signers,
            good_key,
            bad_key,
            base_sha: String::new(),
        };
        fx.git(&["config", "user.name", "Test"]);
        fx.git(&["config", "user.email", "test@rasor.us"]);
        fx.git(&[
            "remote",
            "add",
            "origin",
            fx.origin.to_str().expect("utf-8"),
        ]);
        fx.base_sha = fx.commit("base.txt", "base\n", "base commit", None);
        fx.git(&["push", "-q", "origin", "HEAD:refs/heads/main"]);
        fx
    }

    fn git(&self, args: &[&str]) -> String {
        run_cmd(Command::new("git").arg("-C").arg(&self.work).args(args))
    }

    fn commit(&self, file: &str, content: &str, msg: &str, sign_key: Option<&Path>) -> String {
        fs::write(self.work.join(file), content).expect("write");
        self.git(&["add", file]);
        if let Some(key) = sign_key {
            let cfg = format!("user.signingkey={}", key.display());
            self.git(&[
                "-c",
                "gpg.format=ssh",
                "-c",
                &cfg,
                "commit",
                "-q",
                "-S",
                "-m",
                msg,
            ]);
        } else {
            self.git(&["commit", "-q", "--no-gpg-sign", "-m", msg]);
        }
        self.git(&["rev-parse", "HEAD"])
    }

    fn push_pr_ref(&self, pr_num: u64, sha: &str) {
        self.git(&[
            "push",
            "-q",
            "--force",
            "origin",
            &format!("{sha}:refs/pull/{pr_num}/head"),
        ]);
    }

    fn verify(&self, req: &VerifyRequest<'_>) -> Result<Option<SkipReason>> {
        verify_pr_commit(
            req,
            &self.allowed_signers,
            GitRemote::Url(self.origin.to_str().expect("utf-8")),
        )
    }
}

fn test_token() -> SecretString {
    SecretString::from("ghs_test")
}

fn test_config(app_dir: PathBuf) -> MergeConfig {
    MergeConfig {
        base: "main".to_owned(),
        required_context: "ci/hydra:required".to_owned(),
        poll_interval: Duration::from_secs(20),
        github_app_dir: app_dir,
        once: true,
    }
}

fn gen_key(root: &Path, name: &str) -> PathBuf {
    let key = root.join(name);
    run_cmd(
        Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key),
    );
    key
}

fn run_cmd(cmd: &mut Command) -> String {
    let out = cmd.output().expect("spawn");
    assert!(
        out.status.success(),
        "failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

fn pr_json(num: u64, sha: &str, draft: bool, commits: u64) -> Value {
    json!({ "number": num, "state": "open", "draft": draft, "commits": commits, "base": { "ref": "main" }, "head": { "sha": sha } })
}

fn noop_verify(_: &VerifyRequest<'_>) -> Result<Option<SkipReason>> {
    panic!("verifier must not be called")
}

#[test]
fn valid_signed_pr_fast_forwards_main() {
    let fx = GitRepoFixture::new();
    let sha = fx.commit("a.txt", "ok\n", "signed", Some(&fx.good_key));
    fx.push_pr_ref(10, &sha);
    let mut gh = MockGitHub::new();
    gh.mock_single_pr(10, &sha, 1, &fx.base_sha);
    let patch = gh.mock_patch(&sha, 200, &json!({ "object": { "sha": sha } }).to_string());
    let mut merger = AutoMerger::new(
        test_config(fx.tmp.path().to_path_buf()),
        gh.client(),
        |req| fx.verify(req),
    );

    assert_eq!(merger.run_once(&test_token()).expect("run_once"), 1);
    assert_eq!(merger.pulls_etag(), None);
    patch.assert();
}

#[test]
fn unsigned_commit_rejected_and_cached() {
    let fx = GitRepoFixture::new();
    let sha = fx.commit("u.txt", "unsigned\n", "unsigned", None);
    fx.push_pr_ref(11, &sha);
    let mut gh = MockGitHub::new();
    gh.mock_single_pr(11, &sha, 1, &fx.base_sha);
    let mut calls = 0usize;
    let mut merger = AutoMerger::new(
        test_config(fx.tmp.path().to_path_buf()),
        gh.client(),
        |req| {
            calls += 1;
            fx.verify(req)
        },
    );

    assert_eq!(merger.run_once(&test_token()).expect("poll 1"), 0);
    assert_eq!(
        merger.skip_reason(11),
        Some((sha.as_str(), &SkipReason::Unsigned))
    );
    assert_eq!(merger.run_once(&test_token()).expect("poll 2"), 0);
    assert_eq!(calls, 1);
}

#[test]
fn untrusted_key_and_merge_commit_rejected() {
    let fx = GitRepoFixture::new();
    let bad_sha = fx.commit("b.txt", "bad\n", "bad key", Some(&fx.bad_key));
    fx.push_pr_ref(12, &bad_sha);
    fx.git(&["checkout", "-q", &fx.base_sha]);
    let side = fx.commit("s1.txt", "s1\n", "side", Some(&fx.good_key));
    fx.git(&["checkout", "-q", &fx.base_sha]);
    fx.commit("m1.txt", "m1\n", "main2", Some(&fx.good_key));
    let key_cfg = format!("user.signingkey={}", fx.good_key.display());
    fx.git(&[
        "-c",
        "gpg.format=ssh",
        "-c",
        &key_cfg,
        "merge",
        "-q",
        "--no-ff",
        "-S",
        "-m",
        "merge",
        &side,
    ]);
    let merge_sha = fx.git(&["rev-parse", "HEAD"]);
    fx.push_pr_ref(13, &merge_sha);

    let mut gh = MockGitHub::new();
    let (p12, p13) = (
        pr_json(12, &bad_sha, false, 1),
        pr_json(13, &merge_sha, false, 1),
    );
    gh.mock_pulls("main", &json!([p12, p13]), Some("\"etag-1\""));
    gh.mock_status(&bad_sha, "success");
    gh.mock_pull(12, &p12);
    gh.mock_status(&merge_sha, "success");
    gh.mock_pull(13, &p13);
    gh.mock_head_sha("main", &fx.base_sha);
    let mut merger = AutoMerger::new(
        test_config(fx.tmp.path().to_path_buf()),
        gh.client(),
        |req| fx.verify(req),
    );

    assert_eq!(merger.run_once(&test_token()).expect("run_once"), 0);
    assert_eq!(
        merger.skip_reason(12),
        Some((bad_sha.as_str(), &SkipReason::Unsigned))
    );
    assert_eq!(
        merger.skip_reason(13),
        Some((merge_sha.as_str(), &SkipReason::InvalidParents))
    );
}

#[test]
fn outdated_parent_rejected_and_cached_per_base() {
    let fx = GitRepoFixture::new();
    let sha = fx.commit("o.txt", "old\n", "old", Some(&fx.good_key));
    fx.push_pr_ref(14, &sha);
    let other_main = "f".repeat(40);
    let mut gh = MockGitHub::new();
    gh.mock_single_pr(14, &sha, 1, &other_main);
    let mut calls = 0usize;
    let mut merger = AutoMerger::new(
        test_config(fx.tmp.path().to_path_buf()),
        gh.client(),
        |req| {
            calls += 1;
            fx.verify(req)
        },
    );

    assert_eq!(merger.run_once(&test_token()).expect("poll 1"), 0);
    assert_eq!(
        merger.skip_reason(14),
        Some((sha.as_str(), &SkipReason::Outdated(other_main)))
    );
    assert_eq!(merger.run_once(&test_token()).expect("poll 2"), 0);
    assert_eq!(calls, 1);
}

#[test]
fn multi_commit_and_draft_rejected() {
    let (multi_sha, draft_sha, base_sha) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let mut gh = MockGitHub::new();
    let (pr_multi, pr_draft) = (
        pr_json(15, &multi_sha, false, 2),
        pr_json(16, &draft_sha, true, 1),
    );
    gh.mock_pulls("main", &json!([pr_multi, pr_draft]), None);
    gh.mock_status(&multi_sha, "success");
    gh.mock_pull(15, &pr_multi);
    gh.mock_head_sha("main", &base_sha);
    let mut merger = AutoMerger::new(test_config(PathBuf::from("/tmp")), gh.client(), noop_verify);

    assert_eq!(merger.run_once(&test_token()).expect("run_once"), 0);
    assert_eq!(
        merger.skip_reason(15),
        Some((multi_sha.as_str(), &SkipReason::MultiCommit(base_sha)))
    );
    assert_eq!(merger.skip_reason(16), None);
}

#[test]
fn multi_commit_recovers_after_retarget() {
    let fx = GitRepoFixture::new();
    let sha = fx.commit("rt.txt", "retarget\n", "retarget", Some(&fx.good_key));
    fx.push_pr_ref(19, &sha);
    let mut gh = MockGitHub::new();
    gh.mock_single_pr(19, &sha, 2, &fx.base_sha);
    let mut merger = AutoMerger::new(
        test_config(fx.tmp.path().to_path_buf()),
        gh.client(),
        |req| fx.verify(req),
    );

    assert_eq!(merger.run_once(&test_token()).expect("poll 1"), 0);
    assert_eq!(
        merger.skip_reason(19),
        Some((sha.as_str(), &SkipReason::MultiCommit(fx.base_sha.clone())))
    );
    assert_eq!(merger.run_once(&test_token()).expect("poll 2"), 0);

    gh.reset();
    gh.mock_single_pr(19, &sha, 1, &fx.base_sha);
    let patch = gh.mock_patch(&sha, 200, r#"{"object":{"sha":"ok"}}"#);
    assert_eq!(merger.run_once(&test_token()).expect("poll 3"), 1);
    assert_eq!(merger.skip_reason(19), None);
    patch.assert();
}

#[test]
fn pending_status_retries_until_success() {
    let fx = GitRepoFixture::new();
    let sha = fx.commit("p.txt", "pending\n", "pending", Some(&fx.good_key));
    fx.push_pr_ref(17, &sha);
    let mut gh = MockGitHub::new();
    let pr = pr_json(17, &sha, false, 1);
    gh.mock_pulls("main", &json!([pr]), Some("\"etag-1\""));
    let pending = gh.mock_status(&sha, "pending");
    let mut merger = AutoMerger::new(
        test_config(fx.tmp.path().to_path_buf()),
        gh.client(),
        |req| fx.verify(req),
    );

    assert_eq!(merger.run_once(&test_token()).expect("poll 1"), 0);
    assert_eq!(merger.skip_reason(17), None);

    pending.remove();
    gh.mock_status(&sha, "success");
    gh.mock_pull(17, &pr);
    gh.mock_head_sha("main", &fx.base_sha);
    let patch = gh.mock_patch(&sha, 200, r#"{"object":{"sha":"ok"}}"#);
    assert_eq!(merger.run_once(&test_token()).expect("poll 2"), 1);
    patch.assert();
}

#[test]
fn fetch_head_mismatch_and_missing_signers() {
    let fx = GitRepoFixture::new();
    let real_sha = fx.commit("r.txt", "real\n", "real", Some(&fx.good_key));
    fx.push_pr_ref(18, &real_sha);
    let (repo, token, wrong_sha) = (
        "owner/repo".parse::<Repo>().expect("repo"),
        test_token(),
        "1".repeat(40),
    );
    let req = VerifyRequest {
        repo: &repo,
        pr_num: 18,
        head_sha: &wrong_sha,
        main_sha: &fx.base_sha,
        token: &token,
    };
    assert_eq!(
        fx.verify(&req).expect("outcome"),
        Some(SkipReason::ShaMismatch)
    );
    let err = verify_pr_commit(
        &req,
        fx.tmp.path().join("missing"),
        GitRemote::Url("file:///nonexistent"),
    )
    .expect_err("missing allowed_signers must error");
    assert!(err.to_string().contains("allowed_signers"));
}

#[test]
fn etag_304_empty_list_makes_single_call() {
    let mut gh = MockGitHub::new();
    let m200 = gh
        .mock_pulls_builder("main", &json!([]), Some("\"etag-1\""))
        .expect(1)
        .create();
    let mut merger = AutoMerger::new(test_config(PathBuf::from("/tmp")), gh.client(), noop_verify);
    assert_eq!(merger.run_once(&test_token()).expect("poll 1"), 0);
    assert_eq!(merger.pulls_etag(), Some("\"etag-1\""));
    m200.assert();

    gh.reset();
    let m304 = gh
        .server
        .mock("GET", "/repos/owner/repo/pulls")
        .match_query(Matcher::AllOf(vec![
            Matcher::UrlEncoded("state".into(), "open".into()),
            Matcher::UrlEncoded("base".into(), "main".into()),
            Matcher::UrlEncoded("per_page".into(), "100".into()),
        ]))
        .match_header("if-none-match", "\"etag-1\"")
        .with_status(304)
        .expect(1)
        .create();
    assert_eq!(merger.run_once(&test_token()).expect("poll 2"), 0);
    m304.assert();
}

#[test]
fn patch_422_clears_etag() {
    let fx = GitRepoFixture::new();
    let sha = fx.commit("w.txt", "warn\n", "warn", Some(&fx.good_key));
    fx.push_pr_ref(20, &sha);
    let mut gh = MockGitHub::new();
    gh.mock_single_pr(20, &sha, 1, &fx.base_sha);
    let patch = gh.mock_patch(&sha, 422, "not fast-forward\n");
    let mut merger = AutoMerger::new(
        test_config(fx.tmp.path().to_path_buf()),
        gh.client(),
        |req| fx.verify(req),
    );

    assert_eq!(merger.run_once(&test_token()).expect("run_once"), 0);
    assert_eq!(merger.pulls_etag(), None);
    patch.assert();
}

#[test]
fn credential_transitions_and_once_errors() {
    let tmp = TempDir::new().expect("tempdir");
    let mut gh = MockGitHub::new();
    let mut merger = AutoMerger::new(
        test_config(tmp.path().to_path_buf()),
        gh.client(),
        noop_verify,
    );
    let mut slept = false;

    merger
        .run_loop(|| Ok(None), |_| slept = true)
        .expect("wait 1");
    assert!(!slept);
    assert_eq!(merger.phase(), WatchPhase::WaitingForCreds);

    let fail = gh
        .server
        .mock("GET", "/repos/owner/repo/pulls")
        .match_query(Matcher::Any)
        .with_status(500)
        .with_body("boom")
        .create();
    let err = merger
        .run_loop(|| Ok(Some(test_token())), |_| {})
        .expect_err("--once propagates error");
    assert!(err.to_string().contains("500"), "unexpected error: {err}");
    assert_eq!(merger.phase(), WatchPhase::Watching);

    merger.run_loop(|| Ok(None), |_| {}).expect("wait 2");
    assert_eq!(merger.phase(), WatchPhase::WaitingForCreds);

    fail.remove();
    gh.mock_pulls("main", &json!([]), None);
    merger
        .run_loop(
            || Ok(Some(test_token())),
            |_| panic!("no sleep with --once"),
        )
        .expect("recover");
    assert_eq!(merger.phase(), WatchPhase::Watching);
}

#[test]
fn github_client_headers_encoding_and_decode_error() {
    let mut gh = MockGitHub::new();
    let (client, token) = (gh.client(), SecretString::from("secret-token"));
    let list = gh
        .mock_pulls_builder("release/v1.0_rc~1+a b", &json!([]), Some("\"abc\""))
        .match_header("accept", "application/vnd.github+json")
        .match_header("authorization", "Bearer secret-token")
        .match_header("x-github-api-version", "2022-11-28")
        .match_header("user-agent", "hydra-auto-merge")
        .expect(1)
        .create();
    assert_eq!(
        client
            .list_open_pulls(&token, "release/v1.0_rc~1+a b", None)
            .expect("200"),
        PullsPage::Modified {
            pulls: Vec::new(),
            etag: Some("\"abc\"".to_owned())
        }
    );
    list.assert();

    let ref_mock = gh.mock_head_sha("release/v1.0", "cafebabe");
    assert_eq!(
        client.get_head_sha(&token, "release/v1.0").expect("sha"),
        "cafebabe"
    );
    ref_mock.assert();

    let bad = gh
        .server
        .mock("GET", "/repos/owner/repo/commits/badjson/status")
        .match_query(Matcher::AllOf(vec![
            Matcher::UrlEncoded("per_page".into(), "100".into()),
            Matcher::UrlEncoded("page".into(), "1".into()),
        ]))
        .with_status(200)
        .with_body("{not-json")
        .create();
    assert!(client.commit_statuses(&token, "badjson").is_err());
    bad.assert();
}

#[test]
fn paginated_status_finds_required_on_later_page() {
    let fx = GitRepoFixture::new();
    let sha = fx.commit("pg.txt", "paginated\n", "paginated", Some(&fx.good_key));
    fx.push_pr_ref(21, &sha);
    let mut gh = MockGitHub::new();
    let pr = pr_json(21, &sha, false, 1);
    gh.mock_pulls("main", &json!([pr]), Some("\"etag-1\""));
    let p1 = gh.mock_status_page(
        &sha,
        1,
        &json!({
            "total_count": 2,
            "statuses": [{ "context": "ci/hydra:other", "state": "success" }],
        }),
        Some(
            "<https://api.github.com/repositories/1/status/sha?per_page=100&page=2>; rel=\"next\", \
             <https://api.github.com/repositories/1/status/sha?per_page=100&page=2>; rel=\"last\"",
        ),
    );
    let p2 = gh.mock_status_page(
        &sha,
        2,
        &json!({
            "total_count": 2,
            "statuses": [{ "context": "ci/hydra:required", "state": "success" }],
        }),
        Some(
            "<https://api.github.com/repositories/1/status/sha?per_page=100&page=1>; rel=\"prev\"",
        ),
    );
    gh.mock_pull(21, &pr);
    gh.mock_head_sha("main", &fx.base_sha);
    let patch = gh.mock_patch(&sha, 200, &json!({ "object": { "sha": sha } }).to_string());
    let mut merger = AutoMerger::new(
        test_config(fx.tmp.path().to_path_buf()),
        gh.client(),
        |req| fx.verify(req),
    );

    assert_eq!(merger.run_once(&test_token()).expect("run_once"), 1);
    p1.assert();
    p2.assert();
    patch.assert();
}

#[test]
fn commit_statuses_pagination_edge_cases() {
    let mut gh = MockGitHub::new();
    let (client, token) = (gh.client(), test_token());

    // Case A: total_count-driven pagination without a Link header.
    let count_p1 = gh.mock_status_page(
        "count-sha",
        1,
        &json!({
            "total_count": 2,
            "statuses": [{ "context": "a", "state": "success" }],
        }),
        None,
    );
    let count_p2 = gh.mock_status_page(
        "count-sha",
        2,
        &json!({
            "total_count": 2,
            "statuses": [{ "context": "b", "state": "success" }],
        }),
        None,
    );
    let count_res = client
        .commit_statuses(&token, "count-sha")
        .expect("count pagination");
    assert_eq!(
        count_res
            .iter()
            .map(|s| s.context.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    count_p1.assert();
    count_p2.assert();

    // Case B: Link-header-driven pagination without total_count (unquoted rel=next).
    let link_p1 = gh.mock_status_page(
        "link-sha",
        1,
        &json!({ "statuses": [{ "context": "first", "state": "success" }] }),
        Some("<https://example.test/p2>; rel=next"),
    );
    let link_p2 = gh.mock_status_page(
        "link-sha",
        2,
        &json!({ "statuses": [{ "context": "second", "state": "success" }] }),
        Some("<https://example.test/p1>; rel=\"prev\", <https://example.test/p2>; rel=\"last\""),
    );
    let link_res = client
        .commit_statuses(&token, "link-sha")
        .expect("link pagination");
    assert_eq!(
        link_res
            .iter()
            .map(|s| s.context.as_str())
            .collect::<Vec<_>>(),
        vec!["first", "second"]
    );
    link_p1.assert();
    link_p2.assert();

    // Case C: empty page terminates pagination even when total_count and Link claim more.
    let empty_p1 = gh.mock_status_page(
        "empty-sha",
        1,
        &json!({ "total_count": 5, "statuses": [] }),
        Some("<https://example.test/p2>; rel=\"next\""),
    );
    let empty_res = client
        .commit_statuses(&token, "empty-sha")
        .expect("empty page");
    assert_eq!(empty_res, []);
    empty_p1.assert();
}

#[test]
fn repo_parsing_secret_redaction_and_short_sha() {
    let repo: Repo = "sebastianrasor/nix-config".parse().expect("valid repo");
    assert_eq!(repo.to_string(), "sebastianrasor/nix-config");
    for invalid in [
        "",
        "no-slash",
        "/repo",
        "owner/",
        "a/b/c",
        "../repo",
        "owner/..",
        "owner/.",
        "ow ner/repo",
    ] {
        assert!(
            invalid.parse::<Repo>().is_err(),
            "expected err for {invalid:?}"
        );
    }
    assert!(!format!("{:?}", SecretString::from("ghs_super_secret")).contains("ghs_super_secret"));
    assert_eq!(short_sha("0123456789abcdef"), "0123456789ab");
    assert_eq!(short_sha("short"), "short");

    for invalid in [
        "owner:pass/repo",
        "owner@host/repo",
        "owner/repo?x=1",
        "owner/repo#frag",
        "owner/re\0po",
    ] {
        assert!(
            invalid.parse::<Repo>().is_err(),
            "expected err for {invalid:?}"
        );
    }
}

#[test]
fn list_open_pulls_paginates_and_clears_etag_when_multipage() {
    let mut gh = MockGitHub::new();
    let (client, token) = (gh.client(), test_token());
    let (sha1, sha2) = ("1".repeat(40), "2".repeat(40));
    let p1 = gh
        .server
        .mock("GET", "/repos/owner/repo/pulls")
        .match_query(Matcher::AllOf(vec![
            Matcher::UrlEncoded("state".into(), "open".into()),
            Matcher::UrlEncoded("base".into(), "main".into()),
            Matcher::UrlEncoded("per_page".into(), "100".into()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_header("ETag", "\"page1-etag\"")
        .with_header(
            "Link",
            "<https://api.github.com/repos/owner/repo/pulls?page=2>; title=\"a, b\"; rel=\"next\"",
        )
        .with_body(json!([pr_json(1, &sha1, false, 1)]).to_string())
        .expect(1)
        .create();
    let p2 = gh
        .server
        .mock("GET", "/repos/owner/repo/pulls")
        .match_query(Matcher::AllOf(vec![
            Matcher::UrlEncoded("state".into(), "open".into()),
            Matcher::UrlEncoded("base".into(), "main".into()),
            Matcher::UrlEncoded("per_page".into(), "100".into()),
            Matcher::UrlEncoded("page".into(), "2".into()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(json!([pr_json(2, &sha2, false, 1)]).to_string())
        .expect(1)
        .create();

    let res = client
        .list_open_pulls(&token, "main", None)
        .expect("paginated pulls");
    match res {
        PullsPage::Modified { pulls, etag } => {
            assert_eq!(pulls.len(), 2);
            assert_eq!(etag, None, "multi-page list must not cache page-1 ETag");
        }
        PullsPage::NotModified => panic!("expected Modified"),
    }
    p1.assert();
    p2.assert();
}

#[test]
fn per_pr_error_does_not_starve_other_prs_and_panic_keeps_cache() {
    let fx = GitRepoFixture::new();
    let bad_sha = "e".repeat(40);
    let good_sha = fx.commit("g.txt", "good\n", "good", Some(&fx.good_key));
    fx.push_pr_ref(31, &good_sha);

    let mut gh = MockGitHub::new();
    let (pr_bad, pr_good) = (
        pr_json(30, &bad_sha, false, 1),
        pr_json(31, &good_sha, false, 1),
    );
    gh.mock_pulls("main", &json!([pr_bad, pr_good]), Some("\"etag-iso\""));
    gh.server
        .mock(
            "GET",
            format!("/repos/owner/repo/commits/{bad_sha}/status").as_str(),
        )
        .with_status(500)
        .with_body("server error")
        .create();
    gh.mock_status(&good_sha, "success");
    gh.mock_pull(31, &pr_good);
    gh.mock_head_sha("main", &fx.base_sha);
    let patch = gh.mock_patch(
        &good_sha,
        200,
        &json!({ "object": { "sha": good_sha } }).to_string(),
    );

    let mut merger = AutoMerger::new(
        test_config(fx.tmp.path().to_path_buf()),
        gh.client(),
        |req| fx.verify(req),
    );
    assert_eq!(
        merger
            .run_once(&test_token())
            .expect("run_once isolates errors"),
        1
    );
    patch.assert();

    // Panic inside verifier must not drop `cached_pulls` while `pulls_etag` stays set.
    fx.push_pr_ref(40, &good_sha);
    let mut gh2 = MockGitHub::new();
    let pr_panic = pr_json(40, &good_sha, false, 1);
    let pulls_200 = gh2
        .mock_pulls_builder("main", &json!([pr_panic]), Some("\"etag-panic\""))
        .expect(1)
        .create();
    gh2.mock_status(&good_sha, "success");
    gh2.mock_pull(40, &pr_panic);
    gh2.mock_head_sha("main", &fx.base_sha);
    let mut panic_once = true;
    let mut merger2 = AutoMerger::new(
        test_config(fx.tmp.path().to_path_buf()),
        gh2.client(),
        |req| {
            if panic_once {
                panic_once = false;
                panic!("simulated verifier panic");
            }
            fx.verify(req)
        },
    );
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        merger2.run_once(&test_token())
    }));
    assert!(panicked.is_err());
    pulls_200.assert();

    gh2.reset();
    let m304 = gh2
        .server
        .mock("GET", "/repos/owner/repo/pulls")
        .match_query(Matcher::Any)
        .match_header("if-none-match", "\"etag-panic\"")
        .with_status(304)
        .expect(1)
        .create();
    gh2.mock_status(&good_sha, "success");
    gh2.mock_pull(40, &pr_panic);
    gh2.mock_head_sha("main", &fx.base_sha);
    let patch2 = gh2.mock_patch(
        &good_sha,
        200,
        &json!({ "object": { "sha": good_sha } }).to_string(),
    );
    assert_eq!(
        merger2
            .run_once(&test_token())
            .expect("recover after panic"),
        1
    );
    m304.assert();
    patch2.assert();
}

#[test]
fn verifies_sha_format_and_truncates_error_body() {
    let fx = GitRepoFixture::new();
    let repo: Repo = "owner/repo".parse().expect("repo");
    let token = test_token();
    let bad_req = VerifyRequest {
        repo: &repo,
        pr_num: 1,
        head_sha: "--not-a-sha",
        main_sha: &fx.base_sha,
        token: &token,
    };
    assert!(
        verify_pr_commit(
            &bad_req,
            &fx.allowed_signers,
            GitRemote::Url("file:///unused")
        )
        .is_err()
    );

    let mut gh = MockGitHub::new();
    let client = gh.client();
    let sha = "a".repeat(40);
    let huge = "x".repeat(2048);
    let m502 = gh
        .server
        .mock(
            "GET",
            format!("/repos/owner/repo/commits/{sha}/status").as_str(),
        )
        .match_query(Matcher::Any)
        .with_status(502)
        .with_body(&huge)
        .expect(1)
        .create();
    let err = format!(
        "{:#}",
        client.commit_statuses(&token, &sha).expect_err("502")
    );
    assert!(err.contains("truncated"), "{err}");
    assert!(err.len() < 1200, "body not capped: {}", err.len());
    m502.assert();
}

#[test]
fn handles_rate_limit_backoff_and_status_etag() {
    let tmp = TempDir::new().expect("tempdir");
    let token = test_token();
    let sha = "a".repeat(40);
    let mut gh = MockGitHub::new();
    let m429 = gh
        .server
        .mock("GET", "/repos/owner/repo/pulls")
        .match_query(Matcher::Any)
        .with_status(429)
        .with_header("Retry-After", "45")
        .with_body("slow down")
        .expect(1)
        .create();
    let mut cfg = test_config(tmp.path().to_path_buf());
    cfg.once = false;
    let mut merger = AutoMerger::new(cfg, gh.client(), noop_verify);
    let mut slept = None;
    let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        merger.run_loop(
            || Ok(Some(test_token())),
            |d| {
                slept = Some(d);
                panic!("stop loop");
            },
        )
    }));
    assert!(stopped.is_err());
    assert_eq!(slept, Some(Duration::from_secs(45)));
    m429.assert();

    // Verify /status ETag 304 caching avoids re-downloading unchanged statuses.
    gh.reset();
    let pr = pr_json(50, &sha, false, 1);
    gh.mock_pulls("main", &json!([pr]), Some("\"pulls-etag\""));
    let s200 = gh
        .server
        .mock(
            "GET",
            format!("/repos/owner/repo/commits/{sha}/status").as_str(),
        )
        .match_query(Matcher::AllOf(vec![
            Matcher::UrlEncoded("per_page".into(), "100".into()),
            Matcher::UrlEncoded("page".into(), "1".into()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_header("ETag", "\"status-etag-1\"")
        .with_body(
            json!({
                "total_count": 1,
                "statuses": [{ "context": "ci/hydra:required", "state": "pending" }],
            })
            .to_string(),
        )
        .expect(1)
        .create();
    let mut merger3 = AutoMerger::new(
        test_config(tmp.path().to_path_buf()),
        gh.client(),
        noop_verify,
    );
    assert_eq!(merger3.run_once(&token).expect("poll 1"), 0);
    s200.assert();

    gh.reset();
    gh.server
        .mock("GET", "/repos/owner/repo/pulls")
        .match_query(Matcher::Any)
        .match_header("if-none-match", "\"pulls-etag\"")
        .with_status(304)
        .expect(1)
        .create();
    let s304 = gh
        .server
        .mock(
            "GET",
            format!("/repos/owner/repo/commits/{sha}/status").as_str(),
        )
        .match_query(Matcher::AllOf(vec![
            Matcher::UrlEncoded("per_page".into(), "100".into()),
            Matcher::UrlEncoded("page".into(), "1".into()),
        ]))
        .match_header("if-none-match", "\"status-etag-1\"")
        .with_status(304)
        .expect(1)
        .create();
    assert_eq!(merger3.run_once(&token).expect("poll 2 uses 304"), 0);
    s304.assert();
}
