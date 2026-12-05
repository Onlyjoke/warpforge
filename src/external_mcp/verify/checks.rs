use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;

use super::git::{detached_checkout, git_output_override};
use crate::external_mcp::tasks::{CheckResult, Operation, Verification};

const MAX_REPORT_BYTES: u64 = 20 * 1024 * 1024;

pub async fn run_checks(
    op: &Operation,
    worktree: &Path,
    candidate_sha: &str,
    log_root: &Path,
    mut cancel: watch::Receiver<bool>,
) -> Verification {
    let mut report = Verification {
        worktree: worktree.to_path_buf(),
        candidate_sha: candidate_sha.into(),
        checks: Vec::new(),
    };
    let folder = log_root
        .join(&op.task_id)
        .join(uuid::Uuid::new_v4().simple().to_string());
    let log_dir = private_dir(folder).ok();
    let scratch = tempfile::tempdir_in("/private/tmp").ok();
    let root = scratch
        .as_ref()
        .and_then(|dir| dir.path().canonicalize().ok());
    let checkout = if let Some(root) = &root {
        let target = root.join("checkout");
        let setup = ["checkout", "home", "tmp"]
            .into_iter()
            .try_for_each(|name| std::fs::create_dir(root.join(name)));
        if setup.is_ok() && !*cancel.borrow() {
            detached_checkout(&op.project_path, &target, candidate_sha)
                .await
                .ok()
                .map(|objects| (root, target, objects))
        } else {
            None
        }
    } else {
        None
    };
    let mut continue_checks = true;
    for (index, check) in op.checks.iter().enumerate() {
        let mut result = CheckResult {
            program: check.program.clone(),
            args: check.args.clone(),
            env: Default::default(),
            started_at: chrono::Utc::now().timestamp(),
            finished_at: 0,
            exit_code: None,
            status: "skipped".into(),
            log: None,
            passed: None,
            failed: None,
            skipped: None,
        };
        if *cancel.borrow() {
            result.status = "cancelled".into();
        } else if continue_checks {
            result.status = "unavailable".into();
            if let (Some(dir), Some((root, target, objects))) = (&log_dir, &checkout) {
                let log = dir.join(format!("check-{}.log", index + 1));
                if let (Ok((out, err)), Some(mut command)) =
                    (outputs(&log), super::sandbox::command(check, root))
                {
                    result.log = Some(log.clone());
                    command.stdout(out).stderr(err);
                    if let Ok(mut child) = command.spawn() {
                        let group = child.id();
                        let status = tokio::select! {
                            biased;
                            _ = cancel.wait_for(|cancelled| *cancelled) => "cancelled",
                            outcome = tokio::time::timeout(
                                Duration::from_secs(check.timeout_seconds), child.wait()
                            ) => match outcome {
                                Ok(Ok(status)) => {
                                    result.exit_code = status.code();
                                    if status.success() { "passed" } else { "failed" }
                                }
                                Ok(Err(_)) => "unavailable",
                                Err(_) => "timed_out",
                            },
                        };
                        #[cfg(unix)]
                        if let Some(pid) = group {
                            // Terminate descendants left by the check, including on success.
                            unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
                        }
                        if child.id().is_some() {
                            let _ = child.kill().await;
                        }
                        result.status = status.into();
                        count_tests(&mut result, &log);
                        if status == "passed" && !detached_is_clean(target, objects).await {
                            result.status = "candidate_changed".into();
                        }
                    }
                }
            }
        }
        result.finished_at = chrono::Utc::now().timestamp();
        continue_checks = result.status == "passed";
        report.checks.push(result);
    }
    report
}

pub(super) fn private_dir(path: PathBuf) -> std::io::Result<PathBuf> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&path)?;
    Ok(path)
}

fn outputs(path: &Path) -> std::io::Result<(std::fs::File, std::fs::File)> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let out = options.open(path)?;
    Ok((out.try_clone()?, out))
}

fn count_tests(result: &mut CheckResult, log: &Path) {
    let script = result.args.first().map(String::as_str);
    let npm = result.program.file_name().and_then(|name| name.to_str()) == Some("npm");
    let is_node = result
        .program
        .file_name()
        .is_some_and(|name| name == "node")
        && script == Some("--test");
    let is_browser = npm && result.args.get(1).is_some_and(|arg| arg == "test:browser");
    if !is_node && !is_browser {
        return;
    }
    let text = std::fs::metadata(log)
        .ok()
        .filter(|meta| meta.len() <= MAX_REPORT_BYTES)
        .and_then(|_| std::fs::read_to_string(log).ok());
    let counts = text.as_deref().and_then(|text| {
        if is_browser {
            let from = text
                .lines()
                .scan(0, |offset, line| {
                    let at = *offset;
                    *offset += line.len() + 1;
                    Some((at, line))
                })
                .find(|(_, line)| line.trim() == "{")?
                .0;
            let value = serde_json::Deserializer::from_str(&text[from..])
                .into_iter::<Value>()
                .next()?
                .ok()?;
            let stats = &value["stats"];
            Some((
                stats["expected"].as_u64()?,
                stats["unexpected"].as_u64()? + stats["flaky"].as_u64()?,
                stats["skipped"].as_u64()?,
            ))
        } else {
            let count = |prefix| {
                text.lines()
                    .rev()
                    .find_map(|line| line.strip_prefix(prefix)?.trim().parse::<u64>().ok())
            };
            if text.lines().next()? != "TAP version 13" {
                return None;
            }
            let passed = count("# pass ")?;
            let failed = count("# fail ")?;
            let skipped = count("# skipped ")?.checked_add(count("# todo ")?)?;
            let cancelled = count("# cancelled ").unwrap_or(0);
            let total = passed.checked_add(failed)?.checked_add(skipped)?;
            (cancelled == 0 && count("# tests ")? == total).then_some((passed, failed, skipped))
        }
    });
    if let Some((passed, failed, skipped)) = counts {
        result.passed = Some(passed);
        result.failed = Some(failed);
        result.skipped = Some(skipped);
    }
    if result.status == "passed"
        && !counts
            .is_some_and(|(passed, failed, skipped)| passed > 0 && failed == 0 && skipped == 0)
    {
        result.status = "test_evidence_incomplete".into();
    }
}

async fn detached_is_clean(worktree: &Path, objects: &Path) -> bool {
    git_output_override(
        worktree,
        &["status", "--porcelain", "--untracked-files=no"],
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        objects,
    )
    .await
    .as_deref()
        == Ok("")
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::super::git_text;
    use super::*;
    use crate::external_mcp::config::Check;

    #[tokio::test]
    async fn evidence_records_failures_and_is_bound_to_the_candidate() {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join("repo");
        crate::daemon::diff::testsupport::init_repo(&repo).await;
        std::fs::write(repo.join("fixture.txt"), "reviewed\n").unwrap();
        std::fs::write(repo.join(".gitignore"), "scratch/\n").unwrap();
        crate::daemon::diff::testsupport::git(&repo, &["add", "fixture.txt", ".gitignore"]).await;
        crate::daemon::diff::testsupport::git(&repo, &["commit", "-m", "fixture"]).await;
        let candidate = git_text(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        std::fs::create_dir(repo.join("scratch")).unwrap();
        std::fs::write(
            repo.join("scratch/ignored.test.js"),
            "ignored fixture marker",
        )
        .unwrap();
        let mut checks = ["/bin/test", "/usr/bin/false", "/usr/bin/true"].map(|program| Check {
            program: program.into(),
            args: vec![],
            env: Default::default(),
            timeout_seconds: 10,
        });
        checks[0].args = vec!["!".into(), "-e".into(), "scratch/ignored.test.js".into()];
        let operation = Operation {
            key: "key".into(),
            fingerprint: "hash".into(),
            task_id: format!("fixture-{}", uuid::Uuid::new_v4()),
            repository: "fixture/test".into(),
            project: "fixture".into(),
            project_path: repo.clone(),
            base: "main".into(),
            authorize_draft: true,
            checks: checks.into(),
        };
        let (_cancel, receiver) = watch::channel(false);
        let report = run_checks(&operation, &repo, &candidate, directory.path(), receiver).await;
        assert_eq!(report.candidate_sha, candidate);
        assert_eq!(report.worktree, repo);
        assert_eq!(
            report.checks[0].status,
            "passed",
            "{:?}",
            report.checks[0]
                .log
                .as_ref()
                .and_then(|path| std::fs::read_to_string(path).ok())
        );
        assert_eq!(report.checks[0].exit_code, Some(0));
        assert_eq!(report.checks[1].status, "failed");
        assert_eq!(report.checks[1].exit_code, Some(1));
        assert_eq!(report.checks[2].status, "skipped");
        assert_eq!(report.checks[2].exit_code, None);
        let folder = report.checks[0].log.as_ref().unwrap().parent().unwrap();
        assert!(folder.join("check-2.log").exists());
        std::fs::remove_dir_all(folder.parent().unwrap()).unwrap();
    }
    #[tokio::test]
    async fn cancellation_interrupts_a_running_check() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        crate::daemon::diff::testsupport::init_repo(&repo).await;
        crate::daemon::diff::testsupport::git(&repo, &["commit", "--allow-empty", "-m", "fixture"])
            .await;
        let candidate = git_text(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        let op = Operation {
            key: "key".into(),
            fingerprint: "hash".into(),
            task_id: "cancel".into(),
            repository: "fixture/test".into(),
            project: "fixture".into(),
            project_path: repo.clone(),
            base: "main".into(),
            authorize_draft: true,
            checks: vec![Check {
                program: "/bin/sleep".into(),
                args: vec!["30".into()],
                env: Default::default(),
                timeout_seconds: 40,
            }],
        };
        let (cancel, receiver) = watch::channel(false);
        let stop = async {
            // Wait for the check's output file, then give the child time to start.
            loop {
                if std::fs::read_dir(root.path().join("cancel"))
                    .ok()
                    .is_some_and(|entries| {
                        entries
                            .flatten()
                            .any(|entry| entry.path().join("check-1.log").is_file())
                    })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
            cancel.send_replace(true);
        };
        let (report, ()) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(
                run_checks(&op, &repo, &candidate, root.path(), receiver),
                stop
            )
        })
        .await
        .unwrap();
        assert_eq!(report.checks[0].status, "cancelled");
    }
    #[test]
    fn node_24_tap_requires_complete_successful_test_counts() {
        let root = tempfile::tempdir().unwrap();
        let log = root.path().join("node.tap");
        let mut result = CheckResult {
            program: "/fixture/node".into(),
            args: vec!["--test".into(), "--test-reporter=tap".into()],
            env: Default::default(),
            started_at: 1,
            finished_at: 2,
            exit_code: Some(0),
            status: "passed".into(),
            log: None,
            passed: None,
            failed: None,
            skipped: None,
        };
        std::fs::write(
            &log,
            "TAP version 13\n1..1\n# tests 1\n# pass 1\n# fail 0\n# skipped 0\n# todo 0\n",
        )
        .unwrap();
        count_tests(&mut result, &log);
        assert_eq!(result.passed, Some(1));
        assert_eq!(result.status, "passed");
        std::fs::write(&log, "ℹ pass 1\nℹ fail 0\n").unwrap();
        count_tests(&mut result, &log);
        assert_eq!(result.status, "test_evidence_incomplete");
        result.status = "passed".into();
        std::fs::write(
            &log,
            "TAP version 13\n1..2\n# tests 2\n# pass 1\n# fail 1\n# skipped 0\n# todo 0\n",
        )
        .unwrap();
        count_tests(&mut result, &log);
        assert_eq!(result.status, "test_evidence_incomplete");
        assert_eq!(result.failed, Some(1));
    }
}
