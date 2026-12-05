use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::process::Command;

use crate::external_mcp::config::{github_remote_matches, Config};
use crate::external_mcp::tasks::Operation;

pub async fn git_text(dir: &Path, args: &[&str]) -> Result<String, String> {
    Ok(git_output(git(dir, args)).await?.trim().to_owned())
}

async fn git_output(mut command: Command) -> Result<String, String> {
    let output = tokio::time::timeout(Duration::from_secs(8), command.output())
        .await
        .map_err(|_| "the Git checkout did not respond")?
        .map_err(|_| "git is unavailable")?;
    if !output.status.success() {
        return Err("Git rejected the checkout or candidate".into());
    }
    String::from_utf8(output.stdout).map_err(|_| "Git output is not valid UTF-8".into())
}

fn git(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("/usr/bin/git");
    command
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "protocol.allow=never",
            "-c",
            "core.quotePath=true",
        ])
        .args(args)
        .current_dir(dir)
        .kill_on_drop(true)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    command
}

async fn validate_origin(dir: &Path, repo: &str) -> Result<(), String> {
    for args in [
        &["remote", "get-url", "--all", "origin"][..],
        &["remote", "get-url", "--push", "--all", "origin"][..],
    ] {
        let url = git_text(dir, args).await?;
        if !github_remote_matches(url.trim(), repo) || url.lines().count() != 1 {
            return Err("the registered checkout's fetch/push origin differs from the approved GitHub repository".into());
        }
    }
    Ok(())
}

pub async fn check_repository(dir: &Path, config: &Config) -> Result<(), String> {
    if dir.canonicalize().ok().as_ref() != Some(&config.project_path) {
        return Err("registered project path differs from the approved canonical path".into());
    }
    standalone_git_dir(dir)?;
    metadata_digest(dir).await?;
    let top = git_text(dir, &["rev-parse", "--show-toplevel"]).await?;
    if Path::new(top.trim()).canonicalize().ok().as_ref() != Some(&config.project_path) {
        return Err("approved project path is not a Git checkout root".into());
    }
    validate_origin(dir, &config.repository).await?;
    git_text(
        dir,
        &["check-ref-format", &format!("refs/heads/{}", config.base)],
    )
    .await?;
    Ok(())
}

pub async fn validate_worktree(op: &Operation, worktree: &Path) -> Result<(), String> {
    let expected = crate::daemon::worktree::worktree_path(&op.project_path, &op.task_id);
    if worktree != expected || worktree.canonicalize().ok().as_deref() != Some(worktree) {
        return Err("task is missing its registered isolated worktree".into());
    }
    let root = standalone_git_dir(&op.project_path)?;
    let link = worktree_git_dir(worktree)?;
    if link.parent() != Some(root.join("worktrees").as_path()) || common_git_dir(&link)? != root {
        return Err("the task worktree is not linked to the approved repository".into());
    }
    metadata_digest(worktree).await?;
    let list = git_text(&op.project_path, &["worktree", "list", "--porcelain"]).await?;
    let anchor = format!("worktree {}", worktree.display());
    let branch = format!("branch refs/heads/warpforge/task/{}", op.task_id);
    if !list
        .split("\n\n")
        .any(|row| row.lines().next() == Some(&anchor) && row.lines().any(|line| line == branch))
    {
        return Err("Git no longer registers the exact Factory worktree and task branch".into());
    }
    validate_origin(worktree, &op.repository).await
}

fn plain_path(path: PathBuf, directory: bool) -> Result<PathBuf, String> {
    let kind = path
        .symlink_metadata()
        .map_err(|_| "Git metadata is unavailable")?
        .file_type();
    if (directory && !kind.is_dir()) || (!directory && !kind.is_file()) {
        return Err("unexpected Git metadata file type".into());
    }
    Ok(path)
}

fn standalone_git_dir(dir: &Path) -> Result<PathBuf, String> {
    plain_path(dir.join(".git"), true)
}

fn worktree_git_dir(dir: &Path) -> Result<PathBuf, String> {
    let dotgit = dir.join(".git");
    if dotgit.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return standalone_git_dir(dir);
    }
    let gitfile = std::fs::read_to_string(plain_path(dotgit, false)?)
        .map_err(|_| "cannot read worktree Git metadata")?;
    let link = gitfile
        .trim()
        .strip_prefix("gitdir: ")
        .ok_or("invalid worktree metadata")?;
    let link = dir.join(link);
    if link.canonicalize().ok().as_ref() != Some(&link) {
        return Err("unexpected linked worktree metadata path".into());
    }
    plain_path(link, true)
}

fn common_git_dir(link: &Path) -> Result<PathBuf, String> {
    let common = link.join("commondir");
    if common
        .symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(link.to_path_buf());
    }
    let value = std::fs::read_to_string(plain_path(common, false)?)
        .map_err(|_| "cannot read linked Git metadata")?;
    link.join(value.trim())
        .canonicalize()
        .map_err(|_| "invalid common Git directory".into())
}

pub async fn metadata_digest(dir: &Path) -> Result<String, String> {
    let link = worktree_git_dir(dir)?;
    let common = common_git_dir(&link)?;
    if link != common && link.parent() != Some(common.join("worktrees").as_path()) {
        return Err("unexpected linked worktree".into());
    }
    for path in [
        link.join("config.worktree"),
        common.join("objects/info/alternates"),
        common.join("info/attributes"),
    ] {
        if !path
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Err("external Git does not accept worktree overrides, object alternates or local attributes".into());
        }
    }
    let config = plain_path(common.join("config"), false)?;
    let config_path = config.to_str().ok_or("invalid Git config path")?;
    let before = std::fs::read(&config).map_err(|_| "cannot read Git configuration")?;
    let listing = git_text(
        Path::new("/"),
        &[
            "config",
            "--no-includes",
            "--file",
            config_path,
            "--null",
            "--list",
        ],
    )
    .await?;
    for entry in listing.split_terminator('\0') {
        let (key, value) = entry
            .split_once('\n')
            .ok_or("invalid Git configuration entry")?;
        if !matches!(
            key,
            "core.repositoryformatversion"
                | "core.filemode"
                | "core.bare"
                | "core.logallrefupdates"
                | "core.ignorecase"
                | "core.precomposeunicode"
                | "user.name"
                | "user.email"
                | "remote.origin.url"
                | "remote.origin.pushurl"
                | "remote.origin.fetch"
        ) && !(key.starts_with("branch.")
            && (key.ends_with(".remote") || key.ends_with(".merge")))
        {
            return Err(
                "external Git rejected repository configuration outside the safe set".into(),
            );
        }
        if (key == "core.bare" && value != "false")
            || (key == "core.repositoryformatversion" && value != "0")
        {
            return Err("unsupported external Git repository format".into());
        }
    }
    if std::fs::read(config).ok().as_ref() != Some(&before) {
        return Err("Git configuration changed during inspection".into());
    }
    let mut digest = Sha256::new();
    digest.update(Sha256::digest(before));
    let hooks = common.join("hooks");
    match plain_path(hooks.clone(), true) {
        Ok(_) => {
            let mut entries: Vec<_> = std::fs::read_dir(hooks)
                .map_err(|_| "cannot read Git hooks")?
                .collect::<Result<_, _>>()
                .map_err(|_| "cannot list Git hooks")?;
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                if !entry.file_name().to_string_lossy().ends_with(".sample") {
                    return Err("external Git rejected repository hooks".into());
                }
                let path = plain_path(entry.path(), false)?;
                digest.update(Sha256::digest(entry.file_name().as_encoded_bytes()));
                digest.update(Sha256::digest(
                    std::fs::read(path).map_err(|_| "cannot read Git hook")?,
                ));
            }
        }
        Err(_)
            if hooks
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {}
        Err(reason) => return Err(reason),
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub async fn review_tree(dir: &Path) -> Result<String, String> {
    let before = metadata_digest(dir).await?;
    let scratch = tempfile::tempdir().map_err(|_| "could not create a temporary review index")?;
    let index = scratch.path().join("index");
    let mut tree = String::new();
    for args in [
        &["read-tree", "HEAD"][..],
        &["add", "-A"][..],
        &["write-tree"][..],
    ] {
        tree = git_output_override(dir, args, "GIT_INDEX_FILE", &index).await?;
    }
    if metadata_digest(dir).await? != before {
        return Err("Git metadata changed during the review snapshot".into());
    }
    Ok(tree.trim().into())
}

pub async fn changed_paths(dir: &Path, base: &str, candidate: &str) -> Result<String, String> {
    if !object_id(base) || !object_id(candidate) {
        return Err("invalid candidate object identity".into());
    }
    git_output(git(
        dir,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-ext-diff",
            "--no-renames",
            base,
            candidate,
            "--",
        ],
    ))
    .await
}

pub async fn review_diff(dir: &Path, base: &str, tree: &str) -> Result<String, String> {
    if !object_id(base) || !object_id(tree) {
        return Err("invalid review object identity".into());
    }
    let diff = git_output(git(
        dir,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--full-index",
            "--binary",
            "--no-renames",
            "--no-color",
            "--ignore-submodules=none",
            base,
            tree,
            "--",
        ],
    ))
    .await?;
    if diff.len() > 64 * 1024 {
        return Err("the complete review diff exceeds the prompt budget".into());
    }
    Ok(diff)
}

pub(super) fn object_id(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|c| c.is_ascii_hexdigit())
}

pub(super) async fn git_output_override(
    dir: &Path,
    args: &[&str],
    key: &str,
    value: &Path,
) -> Result<String, String> {
    let mut command = git(dir, args);
    command.env(key, value);
    git_output(command).await
}

pub(super) async fn detached_checkout(
    source: &Path,
    target: &Path,
    sha: &str,
) -> Result<PathBuf, String> {
    if !object_id(sha) {
        return Err("invalid candidate SHA".into());
    }
    let objects = plain_path(standalone_git_dir(source)?.join("objects"), true)?;
    metadata_digest(source).await?;
    let kind = git_text(source, &["cat-file", "-t", sha]).await?;
    if kind.trim() != "commit" {
        return Err("candidate SHA must identify a commit".into());
    }
    git_text(target, &["init", "--template=", "--object-format=sha1"]).await?;
    git_output_override(
        target,
        &["checkout", "--detach", sha],
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        &objects,
    )
    .await?;
    let head = git_text(target, &["rev-parse", "HEAD"]).await?;
    if head.trim() != sha {
        return Err("detached checkout has a different SHA".into());
    }
    Ok(objects)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::diff::testsupport::{git as fixture_git, init_repo};

    #[tokio::test]
    async fn rejects_external_git_configuration_and_active_hooks() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        init_repo(&repo).await;
        let initial = metadata_digest(&repo).await.unwrap();
        for (key, value) in [
            ("core.fsmonitor", "/fixture/nonexistent"),
            ("core.hooksPath", ".githooks"),
            ("filter.fixture.clean", "/fixture/nonexistent"),
            ("url.https://example.test/.insteadOf", "https://github.com/"),
        ] {
            fixture_git(&repo, &["config", key, value]).await;
            assert!(metadata_digest(&repo).await.is_err(), "{key}");
            assert!(review_tree(&repo).await.is_err(), "{key}");
            fixture_git(&repo, &["config", "--unset", key]).await;
        }
        let hook = repo.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "inert fixture").unwrap();
        assert!(metadata_digest(&repo).await.is_err());
        std::fs::remove_file(hook).unwrap();
        assert_eq!(metadata_digest(&repo).await.unwrap(), initial);
        fixture_git(&repo, &["config", "user.name", "updated fixture"]).await;
        assert_ne!(metadata_digest(&repo).await.unwrap(), initial);
    }
}
