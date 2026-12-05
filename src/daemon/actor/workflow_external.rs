use std::path::Path;

use crate::daemon::workflow::{StageKind, WorkflowRun};

pub(super) fn held(run: &WorkflowRun) -> bool {
    run.external_review.is_some()
}

impl crate::daemon::actor::Daemon {
    pub(super) async fn workflow_hold_external(&mut self, parent_id: &str) {
        let _ = self
            .workflow_finalize(
                parent_id,
                crate::daemon::workflow::WorkflowOutcome::Error(
                    crate::external_mcp::config::PUBLICATION_HOLD.into(),
                ),
            )
            .await;
    }
}

pub(super) async fn checkpoint(
    run: &mut WorkflowRun,
    stage: StageKind,
    worktree: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(checkpoint) = run.external_review.as_mut() else {
        return Ok(None);
    };
    let worktree = Path::new(worktree.ok_or("external Factory requires an isolated worktree")?);
    let metadata = crate::external_mcp::verify::metadata_digest(worktree).await?;
    if checkpoint.base_sha.is_empty() {
        checkpoint.git_metadata_sha256 = Some(metadata.clone());
        checkpoint.base_sha =
            crate::external_mcp::verify::git_text(worktree, &["rev-parse", "HEAD"]).await?;
    }
    if checkpoint.git_metadata_sha256.as_ref() != Some(&metadata) {
        return Err("Git configuration or hooks changed since implementation started".into());
    }
    if stage == StageKind::Fix {
        checkpoint.tree_sha = None;
    } else if stage == StageKind::Review {
        let tree = crate::external_mcp::verify::review_tree(worktree).await?;
        if checkpoint
            .tree_sha
            .as_ref()
            .is_some_and(|prior| *prior != tree)
        {
            return Err("the candidate changed while independent review was interrupted".into());
        }
        let diff =
            crate::external_mcp::verify::review_diff(worktree, &checkpoint.base_sha, &tree).await?;
        checkpoint.tree_sha = Some(tree);
        return Ok(Some(diff));
    }
    Ok(None)
}

pub(super) async fn reviewer_preserved_candidate(
    run: &WorkflowRun,
    worktree: Option<&str>,
) -> Result<(), String> {
    let Some(checkpoint) = &run.external_review else {
        return Ok(());
    };
    let worktree = Path::new(worktree.ok_or("independent review lost its isolated worktree")?);
    let metadata = crate::external_mcp::verify::metadata_digest(worktree).await?;
    if checkpoint.git_metadata_sha256.as_ref() != Some(&metadata) {
        return Err("Git configuration or hooks changed during independent review".into());
    }
    let tree = crate::external_mcp::verify::review_tree(worktree).await?;
    if checkpoint.tree_sha.as_ref() != Some(&tree) {
        return Err(
            "worktree changed during independent review; the candidate needs a new review".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::diff::testsupport::{git, init_repo};

    #[tokio::test]
    async fn review_round_cannot_change_or_rebind_its_candidate() {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join("repo");
        init_repo(&repo).await;
        std::fs::write(repo.join("fixture"), "base").unwrap();
        git(&repo, &["add", "fixture"]).await;
        git(&repo, &["commit", "-m", "base"]).await;
        let mut run = WorkflowRun::new(
            "task".into(),
            "fixture".into(),
            crate::external_mcp::workflow().spec.unwrap(),
            "codex".into(),
            None,
            Vec::new(),
            false,
            Default::default(),
        );
        run.external_review = Some(Default::default());
        let path = repo.to_str();
        checkpoint(&mut run, StageKind::Implement, path)
            .await
            .unwrap();
        std::fs::write(repo.join("committed.txt"), "already committed\n").unwrap();
        git(&repo, &["add", "committed.txt"]).await;
        git(&repo, &["commit", "-m", "implementer commit"]).await;
        std::fs::write(repo.join("fixture"), "implemented").unwrap();
        let diff = checkpoint(&mut run, StageKind::Review, path)
            .await
            .unwrap()
            .unwrap();
        assert!(diff.contains("+++ b/committed.txt"));
        assert!(diff.contains("+already committed"));
        assert!(diff.contains("+++ b/fixture"));
        reviewer_preserved_candidate(&run, path).await.unwrap();

        std::fs::write(repo.join("untracked"), "reviewer change").unwrap();
        assert!(reviewer_preserved_candidate(&run, path).await.is_err());
        assert!(checkpoint(&mut run, StageKind::Review, path).await.is_err());

        std::fs::remove_file(repo.join("untracked")).unwrap();
        checkpoint(&mut run, StageKind::Fix, path).await.unwrap();
        std::fs::write(repo.join("fixture"), "fixed by implementation provider").unwrap();
        checkpoint(&mut run, StageKind::Review, path).await.unwrap();
        reviewer_preserved_candidate(&run, path).await.unwrap();
    }
}
