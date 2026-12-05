use std::path::Path;
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use super::deliver::{Delivery, DeliveryJob};
use crate::daemon::runtime::{store_read, Ask, Persist};
use crate::daemon::store::Store;
use crate::external_mcp::{
    config::{self, Config},
    tasks::{Operation, ReviewCheckpoint},
    verify::{
        changed_paths, git_text, metadata_digest, review_tree, run_checks, validate_worktree,
    },
};

pub(super) async fn deliver(
    job: DeliveryJob,
    task_id: &str,
    review: ReviewCheckpoint,
    persist: &Persist,
    store: Option<Arc<Mutex<Store>>>,
    cancel: watch::Receiver<bool>,
) -> Result<Delivery, String> {
    let id = task_id.to_string();
    let op = store_read(store, move |store| store.external_task(&id))
        .await
        .ok_or("external delivery database unavailable")?
        .map_err(|_| "could not read external delivery state")?
        .ok_or("this task has no external delivery authorization")?;
    let live = config::active();
    let live =
        authorized(live.as_ref(), &op).ok_or("external authorization is absent or revoked")?;
    if *cancel.borrow() {
        return Err("external verification was cancelled".into());
    }
    let worktree = Path::new(&job.worktree);
    validate_worktree(&op, worktree).await?;
    let metadata = metadata_digest(worktree).await?;
    if review.git_metadata_sha256.as_ref() != Some(&metadata) {
        return Err("Git configuration or hooks differ from the review checkpoint".into());
    }
    let reviewed_tree = review
        .tree_sha
        .ok_or("independent review did not checkpoint the candidate")?;
    if review_tree(worktree).await? != reviewed_tree
        || git_text(worktree, &["rev-parse", "HEAD^{tree}"]).await? != reviewed_tree
    {
        return Err(
            "retain the local worktree: verification requires the exact reviewed tree in a commit"
                .into(),
        );
    }
    let candidate = git_text(worktree, &["rev-parse", "HEAD"]).await?;
    git_text(
        worktree,
        &["merge-base", "--is-ancestor", &review.base_sha, &candidate],
    )
    .await?;
    if !live.checks.iter().any(|check| {
        check.program.file_name().is_some_and(|name| name == "node")
            && check
                .args
                .starts_with(&["--test".into(), "--test-reporter=tap".into()])
    }) {
        return Err("local verification requires a configured Node TAP check".into());
    }
    let paths = changed_paths(worktree, &review.base_sha, &candidate).await?;
    if paths.split_terminator('\0').any(|path| {
        !live
            .verification_change_paths
            .iter()
            .any(|allowed| allowed == path)
    }) {
        return Err("the reviewed candidate changes a path outside the owner-approved verification change list".into());
    }
    let log_root = crate::registry::warpforge_dir().join("external-mcp");
    let report = run_checks(&op, worktree, &candidate, &log_root, cancel.clone()).await;
    let passed = report.checks.iter().all(|check| check.status == "passed");
    persist
        .ask(Ask::ExternalVerification {
            task_id: task_id.into(),
            report: Box::new(report),
        })
        .await
        .map_err(|_| "could not persist authoritative verification")?;
    if *cancel.borrow() {
        return Err("external verification was cancelled".into());
    }
    if !passed {
        return Err("required verification did not pass; see local evidence".into());
    }
    if authorized(config::active().as_ref(), &op).is_none() {
        return Err("external authorization was revoked during verification".into());
    }
    if metadata_digest(worktree).await? != metadata
        || git_text(worktree, &["rev-parse", "HEAD"]).await? != candidate
        || review_tree(worktree).await? != reviewed_tree
    {
        return Err("candidate or Git metadata changed during verification".into());
    }
    // This build has no external remote mutation path. A verified local
    // candidate stays available for independent review and manual inspection.
    Err(config::PUBLICATION_HOLD.into())
}

fn authorized<'a>(config: Option<&'a Config>, op: &Operation) -> Option<&'a Config> {
    let live = config?;
    (op.authorize_draft
        && live.deployment_isolation_confirmed
        && live.repository == op.repository
        && live.project == op.project
        && live.project_path == op.project_path
        && live.base == op.base
        && live.approved_operation.as_ref() == Some(&op.key)
        && live.approved_request_sha256.as_ref() == Some(&op.fingerprint)
        && live.checks == op.checks
        && !op.checks.is_empty()
        && !live.verification_change_paths.is_empty())
    .then_some(live)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stored_approval_cannot_resume_after_restart_without_matching_live_authority() {
        let mut live: Config = serde_json::from_value(json!({
            "port": 8787, "resource": "https://local.example/mcp",
            "issuer": "https://tenant.example/", "jwks": "https://tenant.example/jwks",
            "owner_subject": "auth0|fixture", "oauth_client_id": "pilot",
            "project": "fixture", "project_path": "/tmp/fixture",
            "repository": "owner/fixture", "base": "main",
            "approved_operation": "approved", "approved_request_sha256": "hash",
            "deployment_isolation_confirmed": true,
            "verification_change_paths": ["fixture.txt"],
            "checks": [{"program": "/usr/bin/true", "timeout_seconds": 2}],
        }))
        .unwrap();
        let operation = Operation {
            key: "approved".into(),
            fingerprint: "hash".into(),
            task_id: "fixture".into(),
            repository: live.repository.clone(),
            project: live.project.clone(),
            project_path: live.project_path.clone(),
            base: live.base.clone(),
            authorize_draft: true,
            checks: live.checks.clone(),
        };
        assert!(authorized(Some(&live), &operation).is_some());
        assert!(authorized(None, &operation).is_none());
        live.deployment_isolation_confirmed = false;
        assert!(authorized(Some(&live), &operation).is_none());
        live.deployment_isolation_confirmed = true;
        live.approved_operation = None;
        assert!(authorized(Some(&live), &operation).is_none());
    }
}
