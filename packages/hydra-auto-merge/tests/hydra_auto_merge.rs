//! Offline integration tests for `hydra-auto-merge`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

use hydra_auto_merge::git::{
    GitError, SkipReason, VerifyRequest, VerifyResult, parse_commit_parents, short_sha,
    verify_pr_commit,
};
use hydra_auto_merge::github::{
    ApiError, ApiResponse, GitHubApi, GitHubClient, encode_query_value, encode_ref_path,
};
use hydra_auto_merge::merge::{LoopConfig, MergeError, PollState, RunConfig, run_loop, run_once};

#[derive(Debug, Clone)]
struct RecordedCall {
    method: String,
    path: String,
    body: Option<Value>,
    if_none_match: Option<String>,
}

struct FakeGitHubClient {
    token: String,
    pulls_list: Vec<Value>,
    full_prs: RefCell<BTreeMap<u64, Value>>,
    statuses: RefCell<BTreeMap<String, Value>>,
    main_sha: String,
    pulls_status: u16,
    patch_error_status: Option<u16>,
    calls: RefCell<Vec<RecordedCall>>,
    patches: RefCell<Vec<(String, Value)>>,
}

impl FakeGitHubClient {
    fn new(
        pulls_list: Vec<Value>,
        full_prs: BTreeMap<u64, Value>,
        statuses: BTreeMap<String, Value>,
        main_sha: String,
    ) -> Self {
        Self {
            token: "ghs_test".to_owned(),
            pulls_list,
            full_prs: RefCell::new(full_prs),
            statuses: RefCell::new(statuses),
            main_sha,
            pulls_status: 200,
            patch_error_status: None,
            calls: RefCell::new(Vec::new()),
            patches: RefCell::new(Vec::new()),
        }
    }

    fn single_pr(num: u64, sha: &str, commits: u64, main_sha: &str) -> Self {
        let pr = pr_item(num, sha, false, commits);
        Self::new(
            vec![pr.clone()],
            BTreeMap::from([(num, pr)]),
            success_status(sha),
            main_sha.to_owned(),
        )
    }
}

impl GitHubApi for FakeGitHubClient {
    fn token(&self) -> &str {
        &self.token
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        if_none_match: Option<&str>,
    ) -> Result<ApiResponse, ApiError> {
        self.calls.borrow_mut().push(RecordedCall {
            method: method.to_owned(),
            path: path.to_owned(),
            body: body.cloned(),
            if_none_match: if_none_match.map(str::to_owned),
        });

        if method == "GET" && path.starts_with("/repos/") && path.contains("/pulls?") {
            if self.pulls_status == 304 {
                return Ok(ApiResponse {
                    status: 304,
                    body: None,
                    headers: BTreeMap::new(),
                });
            }
            let mut headers = BTreeMap::new();
            headers.insert("etag".to_owned(), "\"etag-1\"".to_owned());
            return Ok(ApiResponse {
                status: 200,
                body: Some(Value::Array(self.pulls_list.clone())),
                headers,
            });
        }

        if method == "GET" && path.ends_with("/status") {
            let sha = path
                .split_once("/commits/")
                .and_then(|(_, rest)| rest.split_once("/status"))
                .map_or("", |(s, _)| s);
            let payload = self
                .statuses
                .borrow()
                .get(sha)
                .cloned()
                .unwrap_or_else(|| json!({ "statuses": [] }));
            return Ok(ApiResponse {
                status: 200,
                body: Some(payload),
                headers: BTreeMap::new(),
            });
        }

        if method == "GET" && path.contains("/pulls/") {
            let num: u64 = path
                .rsplit('/')
                .next()
                .expect("PR number segment")
                .parse()
                .expect("numeric PR number");
            let pr = self
                .full_prs
                .borrow()
                .get(&num)
                .cloned()
                .expect("PR exists in fake client");
            return Ok(ApiResponse {
                status: 200,
                body: Some(pr),
                headers: BTreeMap::new(),
            });
        }

        if method == "GET" && path.contains("/git/ref/heads/") {
            return Ok(ApiResponse {
                status: 200,
                body: Some(json!({ "object": { "sha": self.main_sha } })),
                headers: BTreeMap::new(),
            });
        }

        if method == "PATCH" && path.contains("/git/refs/heads/") {
            if let Some(status) = self.patch_error_status {
                return Err(ApiError::Http {
                    status,
                    message: "Update is not a fast forward".to_owned(),
                });
            }
            let payload = body.expect("PATCH body").clone();
            self.patches
                .borrow_mut()
                .push((path.to_owned(), payload.clone()));
            return Ok(ApiResponse {
                status: 200,
                body: Some(json!({ "object": { "sha": payload["sha"] } })),
                headers: BTreeMap::new(),
            });
        }

        panic!("Unexpected request: {method} {path}");
    }
}

struct GitRepoFixture {
    _tmp: TempDir,
    origin: PathBuf,
    work: PathBuf,
    allowed_signers: PathBuf,
    good_key: PathBuf,
    bad_key: PathBuf,
    base_sha: String,
}

impl GitRepoFixture {
    fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        let root = tmp.path();
        let origin = root.join("origin.git");
        let work = root.join("work");
        let allowed_signers = root.join("allowed_signers");
        let good_key = gen_key(root, "good");
        let bad_key = gen_key(root, "bad");
        let good_pub = fs::read_to_string(root.join("good.pub"))
            .expect("read good.pub")
            .trim()
            .to_owned();
        fs::write(
            &allowed_signers,
            format!("sebastian@rasor.us namespaces=\"git\" {good_pub}\n"),
        )
        .expect("write allowed_signers");

        run_cmd(
            Command::new("git")
                .args(["init", "--bare", "-q"])
                .arg(&origin),
        );
        run_cmd(Command::new("git").args(["init", "-q"]).arg(&work));

        let mut fixture = Self {
            _tmp: tmp,
            origin,
            work,
            allowed_signers,
            good_key,
            bad_key,
            base_sha: String::new(),
        };
        fixture.git(&["config", "user.name", "Test"]);
        fixture.git(&["config", "user.email", "test@rasor.us"]);
        fixture.git(&[
            "remote",
            "add",
            "origin",
            fixture.origin.to_str().expect("utf-8 origin path"),
        ]);
        fixture.base_sha = fixture.commit("base.txt", "base\n", "base commit", None);
        fixture.git(&["push", "-q", "origin", "HEAD:refs/heads/main"]);
        fixture
    }

    fn git(&self, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&self.work).args(args);
        run_cmd(&mut cmd)
    }

    fn commit(
        &self,
        filename: &str,
        content: &str,
        message: &str,
        sign_key: Option<&Path>,
    ) -> String {
        fs::write(self.work.join(filename), content).expect("write commit file");
        self.git(&["add", filename]);
        if let Some(key) = sign_key {
            let signing_key = format!("user.signingkey={}", key.display());
            self.git(&[
                "-c",
                "gpg.format=ssh",
                "-c",
                &signing_key,
                "commit",
                "-q",
                "-S",
                "-m",
                message,
            ]);
        } else {
            self.git(&["commit", "-q", "--no-gpg-sign", "-m", message]);
        }
        self.git(&["rev-parse", "HEAD"])
    }

    fn push_pr_ref(&self, pr_num: u64, sha: &str) {
        let refspec = format!("{sha}:refs/pull/{pr_num}/head");
        self.git(&["push", "-q", "--force", "origin", &refspec]);
    }

    fn verify(&self, req: &VerifyRequest<'_>) -> Result<VerifyResult, GitError> {
        let origin_str = self.origin.to_str().expect("utf-8 origin path");
        let local_req = VerifyRequest {
            clone_url: Some(origin_str),
            ..*req
        };
        verify_pr_commit(&local_req)
    }

    fn run_config(&self) -> RunConfig<'_> {
        RunConfig {
            repo: "owner/repo",
            base: "main",
            required_context: "ci/hydra:required",
            allowed_signers: &self.allowed_signers,
        }
    }

    fn poll(&self, client: &FakeGitHubClient, state: &mut PollState) -> (usize, Vec<String>) {
        let mut logs = Vec::new();
        let merged = run_once(
            client,
            state,
            &self.run_config(),
            |req| self.verify(req),
            |msg| logs.push(msg.to_owned()),
        )
        .expect("run_once succeeds");
        (merged, logs)
    }
}

fn test_loop_config(tmp: &TempDir, repo: &str, poll_interval: u64) -> LoopConfig {
    LoopConfig {
        repo: repo.to_owned(),
        base: "main".to_owned(),
        required_context: "ci/hydra:required".to_owned(),
        allowed_signers: tmp.path().join("allowed_signers"),
        poll_interval,
        github_app_dir: tmp.path().to_path_buf(),
        once: true,
    }
}

fn header<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers.get(name).map(String::as_str)
}

fn gen_key(root: &Path, name: &str) -> PathBuf {
    let priv_key = root.join(name);
    run_cmd(
        Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&priv_key),
    );
    priv_key
}

fn run_cmd(cmd: &mut Command) -> String {
    let output = cmd.output().expect("spawn command");
    assert!(
        output.status.success(),
        "command failed ({}): stdout={}, stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf-8 stdout")
        .trim()
        .to_owned()
}

fn pr_item(num: u64, sha: &str, draft: bool, commits: u64) -> Value {
    json!({
        "number": num,
        "state": "open",
        "draft": draft,
        "commits": commits,
        "base": { "ref": "main" },
        "head": { "sha": sha },
    })
}

fn success_status(sha: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([(
        sha.to_owned(),
        json!({ "statuses": [{ "context": "ci/hydra:required", "state": "success" }] }),
    )])
}

#[test]
fn valid_signed_pr_fast_forwards_main() {
    let fx = GitRepoFixture::new();
    let head_sha = fx.commit("a.txt", "ok\n", "signed", Some(&fx.good_key));
    fx.push_pr_ref(10, &head_sha);
    let client = FakeGitHubClient::single_pr(10, &head_sha, 1, &fx.base_sha);
    let mut state = PollState::new();
    let (merged, logs) = fx.poll(&client, &mut state);

    assert_eq!(merged, 1);
    assert_eq!(
        *client.patches.borrow(),
        vec![(
            "/repos/owner/repo/git/refs/heads/main".to_owned(),
            json!({ "sha": head_sha, "force": false })
        )]
    );
    assert_eq!(state.pulls_etag, None);
    assert_eq!(
        logs,
        vec![format!(
            "Fast-forwarded owner/repo main to {} for PR #10",
            short_sha(&head_sha)
        )]
    );
}

#[test]
fn unsigned_commit_rejected_and_cached() {
    let fx = GitRepoFixture::new();
    let head_sha = fx.commit("u.txt", "unsigned\n", "unsigned", None);
    fx.push_pr_ref(11, &head_sha);
    let client = FakeGitHubClient::single_pr(11, &head_sha, 1, &fx.base_sha);
    let mut state = PollState::new();
    let verify_calls = Cell::new(0usize);
    let poll_counted = |state: &mut PollState| {
        run_once(
            &client,
            state,
            &fx.run_config(),
            |req| {
                verify_calls.set(verify_calls.get() + 1);
                fx.verify(req)
            },
            |_| {},
        )
        .expect("run_once succeeds")
    };

    assert_eq!(poll_counted(&mut state), 0);
    assert_eq!(verify_calls.get(), 1);
    assert!(client.patches.borrow().is_empty());
    assert_eq!(
        state.skipped.get(&11),
        Some(&(head_sha, SkipReason::Unsigned))
    );

    // Second poll skips without re-fetching git objects.
    assert_eq!(poll_counted(&mut state), 0);
    assert_eq!(verify_calls.get(), 1);
}

#[test]
fn untrusted_key_rejected() {
    let fx = GitRepoFixture::new();
    let head_sha = fx.commit("b.txt", "bad\n", "bad key", Some(&fx.bad_key));
    fx.push_pr_ref(12, &head_sha);
    let client = FakeGitHubClient::single_pr(12, &head_sha, 1, &fx.base_sha);
    let mut state = PollState::new();
    let (merged, _) = fx.poll(&client, &mut state);
    assert_eq!(merged, 0);
    assert!(client.patches.borrow().is_empty());
    assert_eq!(
        state.skipped.get(&12),
        Some(&(head_sha, SkipReason::Unsigned))
    );
}

#[test]
fn merge_commit_rejected() {
    let fx = GitRepoFixture::new();
    let side_sha = fx.commit("s1.txt", "s1\n", "side", Some(&fx.good_key));
    fx.git(&["checkout", "-q", &fx.base_sha]);
    fx.commit("m1.txt", "m1\n", "main2", Some(&fx.good_key));
    let signing_key = format!("user.signingkey={}", fx.good_key.display());
    fx.git(&[
        "-c",
        "gpg.format=ssh",
        "-c",
        &signing_key,
        "merge",
        "-q",
        "--no-ff",
        "-S",
        "-m",
        "merge",
        &side_sha,
    ]);
    let merge_sha = fx.git(&["rev-parse", "HEAD"]);
    fx.push_pr_ref(13, &merge_sha);
    let client = FakeGitHubClient::single_pr(13, &merge_sha, 1, &fx.base_sha);
    let mut state = PollState::new();
    let (merged, _) = fx.poll(&client, &mut state);
    assert_eq!(merged, 0);
    assert_eq!(
        state.skipped.get(&13),
        Some(&(merge_sha, SkipReason::InvalidParents))
    );
}

#[test]
fn outdated_parent_rejected() {
    let fx = GitRepoFixture::new();
    let head_sha = fx.commit("o.txt", "old\n", "old parent", Some(&fx.good_key));
    fx.push_pr_ref(14, &head_sha);
    let other_main = "f".repeat(40);
    let client = FakeGitHubClient::single_pr(14, &head_sha, 1, &other_main);
    let mut state = PollState::new();
    let (merged, _) = fx.poll(&client, &mut state);
    assert_eq!(merged, 0);
    assert_eq!(
        state.skipped.get(&14),
        Some(&(head_sha, SkipReason::Outdated(other_main)))
    );
}

#[test]
fn multi_commit_and_draft_rejected() {
    let fx = GitRepoFixture::new();
    let multi_sha = "a".repeat(40);
    let draft_sha = "b".repeat(40);
    let pr_multi = pr_item(15, &multi_sha, false, 2);
    let pr_draft = pr_item(16, &draft_sha, true, 1);
    let client = FakeGitHubClient::new(
        vec![pr_multi.clone(), pr_draft.clone()],
        BTreeMap::from([(15, pr_multi), (16, pr_draft)]),
        success_status(&multi_sha),
        fx.base_sha.clone(),
    );
    let mut state = PollState::new();
    let (merged, _) = fx.poll(&client, &mut state);
    assert_eq!(merged, 0);
    assert_eq!(
        state.skipped.get(&15),
        Some(&(multi_sha, SkipReason::MultiCommit(fx.base_sha.clone())))
    );
    assert!(!state.skipped.contains_key(&16));
}

#[test]
fn multi_commit_recovers_after_retarget() {
    let fx = GitRepoFixture::new();
    let head_sha = fx.commit("rt.txt", "retarget\n", "retarget", Some(&fx.good_key));
    fx.push_pr_ref(19, &head_sha);
    let client = FakeGitHubClient::single_pr(19, &head_sha, 2, &fx.base_sha);
    let mut state = PollState::new();

    let (merged1, logs1) = fx.poll(&client, &mut state);
    assert_eq!(merged1, 0);
    assert_eq!(logs1.len(), 1);
    assert_eq!(
        state.skipped.get(&19),
        Some(&(
            head_sha.clone(),
            SkipReason::MultiCommit(fx.base_sha.clone())
        ))
    );

    // Second poll with unchanged transient multi_commit does not spam logs.
    let (merged2, logs2) = fx.poll(&client, &mut state);
    assert_eq!(merged2, 0);
    assert_eq!(logs2, Vec::<String>::new());

    // Once GitHub finishes retargeting and reports 1 commit, PR merges cleanly.
    client
        .full_prs
        .borrow_mut()
        .insert(19, pr_item(19, &head_sha, false, 1));
    let (merged3, _) = fx.poll(&client, &mut state);
    assert_eq!(merged3, 1);
    assert_eq!(
        *client.patches.borrow(),
        vec![(
            "/repos/owner/repo/git/refs/heads/main".to_owned(),
            json!({ "sha": head_sha, "force": false })
        )]
    );
}

#[test]
fn pending_status_retries_until_success() {
    let fx = GitRepoFixture::new();
    let head_sha = fx.commit("p.txt", "pending\n", "pending", Some(&fx.good_key));
    fx.push_pr_ref(17, &head_sha);
    let pr = pr_item(17, &head_sha, false, 1);
    let client = FakeGitHubClient::new(
        vec![pr.clone()],
        BTreeMap::from([(17, pr)]),
        BTreeMap::from([(
            head_sha.clone(),
            json!({ "statuses": [{ "context": "ci/hydra:required", "state": "pending" }] }),
        )]),
        fx.base_sha.clone(),
    );
    let mut state = PollState::new();
    assert_eq!(fx.poll(&client, &mut state).0, 0);
    assert!(!state.skipped.contains_key(&17));

    *client.statuses.borrow_mut() = success_status(&head_sha);
    assert_eq!(fx.poll(&client, &mut state).0, 1);
}

#[test]
fn fetch_head_mismatch_rejected() {
    let fx = GitRepoFixture::new();
    let real_sha = fx.commit("r.txt", "real\n", "real", Some(&fx.good_key));
    fx.push_pr_ref(18, &real_sha);
    let wrong_sha = "1".repeat(40);
    let origin_str = fx.origin.to_str().expect("utf-8 origin path");
    let result = verify_pr_commit(&VerifyRequest {
        repo: "owner/repo",
        pr_num: 18,
        head_sha: &wrong_sha,
        main_sha: &fx.base_sha,
        allowed_signers: &fx.allowed_signers,
        token: "ghs_test",
        clone_url: Some(origin_str),
    })
    .expect("verify_pr_commit returns outcome");
    match result {
        VerifyResult::Rejected { reason, .. } => assert_eq!(reason, SkipReason::ShaMismatch),
        VerifyResult::Ok => panic!("expected sha_mismatch rejection"),
    }
}

#[test]
fn etag_304_empty_list_makes_single_call() {
    let fx = GitRepoFixture::new();
    let mut client = FakeGitHubClient::new(
        Vec::new(),
        BTreeMap::new(),
        BTreeMap::new(),
        fx.base_sha.clone(),
    );
    client.pulls_status = 304;
    let mut state = PollState {
        pulls_etag: Some("\"etag-1\"".to_owned()),
        ..PollState::new()
    };
    assert_eq!(fx.poll(&client, &mut state).0, 0);
    let calls = client.calls.borrow();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, "GET");
    assert_eq!(
        calls[0].path,
        "/repos/owner/repo/pulls?state=open&base=main&per_page=100"
    );
    assert_eq!(calls[0].body, None);
    assert_eq!(calls[0].if_none_match.as_deref(), Some("\"etag-1\""));
}

#[test]
fn missing_credentials_waits_gracefully() {
    let tmp = TempDir::new().expect("create tempdir");
    let config = test_loop_config(&tmp, "sebastianrasor/nix-config", 20);
    let mut state = PollState::new();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut slept = false;

    run_loop(
        &config,
        &mut state,
        || Ok(None),
        |_, _, _| panic!("run_poll must not be called without credentials"),
        |msg| stdout.push(msg.to_owned()),
        |msg| stderr.push(msg.to_owned()),
        |_| slept = true,
    );

    assert_eq!(
        stdout,
        vec![format!(
            "Waiting for GitHub App credentials in {}",
            tmp.path().display()
        )]
    );
    assert_eq!(stderr, Vec::<String>::new());
    assert!(!slept);
    assert!(state.waiting_for_creds_logged);
    assert!(!state.watching_logged);
}

#[test]
fn startup_logs_watching_once() {
    let tmp = TempDir::new().expect("create tempdir");
    let config = test_loop_config(&tmp, "owner/repo", 20);
    let mut state = PollState::new();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut polled = false;

    run_loop(
        &config,
        &mut state,
        || Ok(Some("ghs_test".to_owned())),
        |token, _, _| {
            assert_eq!(token, "ghs_test");
            polled = true;
            Ok(0)
        },
        |msg| stdout.push(msg.to_owned()),
        |msg| stderr.push(msg.to_owned()),
        |_| panic!("sleep must not be called with --once"),
    );

    assert!(polled);
    assert_eq!(
        stdout,
        vec!["Watching owner/repo (base=main, interval=20s)"]
    );
    assert_eq!(stderr, Vec::<String>::new());
    assert!(state.watching_logged);
    assert!(!state.waiting_for_creds_logged);
}

#[test]
fn patch_422_logs_warning_and_clears_etag() {
    let fx = GitRepoFixture::new();
    let head_sha = fx.commit("w.txt", "warn\n", "warn", Some(&fx.good_key));
    fx.push_pr_ref(20, &head_sha);
    let mut client = FakeGitHubClient::single_pr(20, &head_sha, 1, &fx.base_sha);
    client.patch_error_status = Some(422);
    let mut state = PollState::new();
    let (merged, logs) = fx.poll(&client, &mut state);

    assert_eq!(merged, 0);
    assert_eq!(state.pulls_etag, None);
    assert_eq!(logs.len(), 1);
    assert!(logs[0].starts_with(&format!(
        "Warning: fast-forward rejected for PR #20 ({}): GitHub API HTTP 422:",
        short_sha(&head_sha)
    )));
}

#[test]
fn credential_transitions_and_poll_errors_are_handled() {
    let tmp = TempDir::new().expect("create tempdir");
    let config = test_loop_config(&tmp, "owner/repo", 5);
    let mut state = PollState::new();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();

    // Missing -> Present -> Missing -> Present resets log flags on each transition.
    for (token, fail) in [
        (None, false),
        (Some("tok"), true),
        (None, false),
        (Some("tok"), false),
    ] {
        run_loop(
            &config,
            &mut state,
            || Ok(token.map(str::to_owned)),
            |_, _, _| {
                if fail {
                    Err(MergeError::Protocol("boom".to_owned()))
                } else {
                    Ok(0)
                }
            },
            |msg| stdout.push(msg.to_owned()),
            |msg| stderr.push(msg.to_owned()),
            |_| {},
        );
    }

    let wait_msg = format!(
        "Waiting for GitHub App credentials in {}",
        tmp.path().display()
    );
    assert_eq!(
        stdout,
        vec![
            wait_msg.clone(),
            "Watching owner/repo (base=main, interval=5s)".to_owned(),
            wait_msg,
            "Watching owner/repo (base=main, interval=5s)".to_owned(),
        ]
    );
    assert_eq!(stderr, vec!["hydra-auto-merge: poll error: boom"]);
}

fn serve_canned_requests(
    listener: &TcpListener,
    responses: [(&'static str, &'static str, &'static str); 3],
) -> Vec<(String, BTreeMap<String, String>, String)> {
    let mut seen = Vec::new();
    for (status, extra_headers, resp_body) in responses {
        let (mut stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut request_line = String::new();
        reader
            .read_line(&mut request_line)
            .expect("read request line");

        let mut headers = BTreeMap::new();
        let mut content_len = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read header line");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_owned();
                if key == "content-length" {
                    content_len = val.parse().expect("content-length");
                }
                headers.insert(key, val);
            }
        }
        let mut body_bytes = vec![0u8; content_len];
        if content_len > 0 {
            reader.read_exact(&mut body_bytes).expect("read body");
        }
        seen.push((
            request_line.trim().to_owned(),
            headers,
            String::from_utf8(body_bytes).expect("utf-8 body"),
        ));

        let response = format!(
            "HTTP/1.1 {status}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
            resp_body.len()
        );
        stream
            .write_all(response.as_bytes())
            .expect("write response");
    }
    seen
}

#[test]
fn github_client_loopback_headers_etag_and_errors() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    listener.set_nonblocking(false).expect("blocking listener");

    let responses = [
        (
            "200 OK",
            "ETag: \"abc\"\r\nContent-Type: application/json\r\n",
            "[]",
        ),
        ("304 Not Modified", "", ""),
        (
            "422 Unprocessable Entity",
            "Content-Type: text/plain\r\n",
            "not fast-forward\n",
        ),
    ];
    let handle = thread::spawn(move || serve_canned_requests(&listener, responses));

    let client = GitHubClient::new("secret-token", format!("http://{addr}/"));

    let r1 = client
        .request("GET", "/repos/o/r/pulls?state=open", None, None)
        .expect("200 GET");
    assert_eq!(r1.status, 200);
    assert_eq!(r1.body, Some(json!([])));
    assert_eq!(header(&r1.headers, "etag"), Some("\"abc\""));

    let r2 = client
        .request("GET", "/repos/o/r/pulls?state=open", None, Some("\"abc\""))
        .expect("304 GET");
    assert_eq!(r2.status, 304);
    assert_eq!(r2.body, None);

    let patch_body = json!({ "sha": "deadbeef", "force": false });
    let err = client
        .request(
            "PATCH",
            "/repos/o/r/git/refs/heads/main",
            Some(&patch_body),
            None,
        )
        .expect_err("422 PATCH returns ApiError");
    assert_eq!(err.http_status(), Some(422));
    assert_eq!(err.to_string(), "GitHub API HTTP 422: not fast-forward");

    let seen = handle.join().expect("server thread");
    assert_eq!(seen[0].0, "GET /repos/o/r/pulls?state=open HTTP/1.1");
    assert_eq!(
        header(&seen[0].1, "accept"),
        Some("application/vnd.github+json")
    );
    assert_eq!(
        header(&seen[0].1, "authorization"),
        Some("Bearer secret-token")
    );
    assert_eq!(
        header(&seen[0].1, "x-github-api-version"),
        Some("2022-11-28")
    );
    assert_eq!(header(&seen[0].1, "user-agent"), Some("hydra-auto-merge"));
    assert_eq!(header(&seen[1].1, "if-none-match"), Some("\"abc\""));
    assert_eq!(seen[2].0, "PATCH /repos/o/r/git/refs/heads/main HTTP/1.1");
    assert_eq!(header(&seen[2].1, "content-type"), Some("application/json"));
    assert_eq!(
        serde_json::from_str::<Value>(&seen[2].2).expect("patch json"),
        patch_body
    );
}

#[test]
fn encoding_and_parent_helpers_behave_as_expected() {
    assert_eq!(
        encode_query_value("release/v1.0_rc~1+a b"),
        "release%2Fv1.0_rc~1%2Ba%20b"
    );
    assert_eq!(
        encode_ref_path("release/v1.0_rc~1+a b"),
        "release/v1.0_rc~1%2Ba%20b"
    );
    assert_eq!(
        parse_commit_parents("tree 111\nparent aaa\nparent bbb\n\nparent fake\n"),
        vec!["aaa", "bbb"]
    );
    assert_eq!(short_sha("0123456789abcdef"), "0123456789ab");
    assert_eq!(short_sha("short"), "short");
}
