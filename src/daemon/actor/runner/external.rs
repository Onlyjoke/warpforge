use serde_json::{json, Value};
use warpforge_protocol as wire;

use super::{now_secs, NewFactoryTask};
use crate::daemon::actor::{Daemon, Event};
use crate::daemon::runtime::{store_read, Ask};
use crate::external_mcp::{
    config::{self, Config},
    tasks::{CreateTask, Operation, TAG},
};

impl Daemon {
    pub(super) fn runner_external_task(&self, id: &str) -> bool {
        self.tasks
            .get(id)
            .is_some_and(|task| task.tags.iter().any(|tag| tag == TAG))
    }

    pub(super) fn runner_hold_external_recovery(&mut self, entry: &wire::RunnerEntry) {
        if let Some(mut run) = entry
            .run_id
            .as_ref()
            .and_then(|id| self.runner.runs.get(id))
            .cloned()
        {
            run.outcome = wire::ItemRunOutcome::DeliveryFailed;
            run.detail = Some(config::PUBLICATION_HOLD.into());
            self.runner_put_run(run, false);
        }
        self.runner_end_entry(&entry.task_id);
        self.runner_emit(&entry.project);
    }

    pub(super) async fn runner_external_create(
        &mut self,
        config: &Config,
        request: CreateTask,
    ) -> Result<Value, String> {
        request.validate(config)?;
        let fingerprint = request.fingerprint().map_err(|error| error.to_string())?;
        let key = request.operation_key.clone();
        let existing = store_read(self.store.clone(), move |store| {
            store.external_operation(&key)
        })
        .await
        .ok_or("Factory database unavailable")?
        .map_err(|_| "could not read operation identity")?;
        if let Some(existing) = existing {
            if existing.fingerprint != fingerprint || !allowed(config, &existing) {
                return Err("this operation key is already bound to different parameters".into());
            }
            return Ok(json!({ "task_id": existing.task_id, "replayed": true }));
        }
        if config.approved_operation.as_deref() != Some(&request.operation_key)
            || config.approved_request_sha256.as_deref() != Some(&fingerprint)
        {
            return Err(
                "the owner has not approved this exact request in the local pilot configuration"
                    .into(),
            );
        }
        if request.authorize_draft {
            return Err(crate::external_mcp::config::PUBLICATION_HOLD.into());
        }
        let project_path = self
            .project_path(&config.project)
            .ok_or("register the pilot project in Warpforge")?;
        if std::path::Path::new(&project_path) != config.project_path {
            return Err("registered project path differs from the approved canonical path".into());
        }
        if self.runner_settings(&config.project).max_concurrent != 2 {
            return Err("configure the registered project's Factory concurrency to 2".into());
        }
        for id in [config::IMPLEMENTER, config::REVIEWER] {
            if !self
                .configured_agents
                .iter()
                .any(|agent| agent.enabled && agent.id == id)
            {
                return Err(format!("enable and sign in to {id} in Warpforge"));
            }
        }
        let (mut task, mut entry) = self.runner_build_task(
            NewFactoryTask {
                project: config.project.clone(),
                prompt: format!(
                    "{}\n\nWork only in this task checkout. Leave Git publication to Factory. {}",
                    request.instructions,
                    "Preserve tests, deployment configuration and unrelated changes."
                ),
                agent: Some(request.implementer),
                workflow: Some(request.workflow),
                run_location: wire::EntryRunLocation::Worktree,
                deliver: request.authorize_draft,
                tags: vec![TAG.into()],
                ..Default::default()
            },
            None,
        )?;
        task.title = request.title;
        entry.title = task.title.clone();
        entry.updated_at = now_secs();
        let operation = Operation {
            key: request.operation_key,
            fingerprint,
            task_id: task.id.clone(),
            repository: config.repository.clone(),
            project: config.project.clone(),
            project_path: config.project_path.clone(),
            base: request.base,
            authorize_draft: request.authorize_draft,
            checks: config.checks.clone(),
        };
        // All three rows must commit before installing the live task or replying.
        self.persist
            .ask(Ask::ExternalTask {
                operation: Box::new(operation),
                task: Box::new(task.clone()),
                entry: Box::new(entry.clone()),
            })
            .await
            .map_err(|_| "failed to persist the Factory task and operation key")?;
        let id = task.id.clone();
        self.runner_install_task(task, entry);
        self.runner_emit(&config.project);
        self.runner_schedule_dispatch(config.project.clone());
        Ok(json!({ "task_id": id, "replayed": false }))
    }

    pub(super) async fn runner_external_list(&mut self, config: &Config) -> Result<Value, String> {
        let project = config.project.clone();
        let operations = store_read(self.store.clone(), move |store| {
            store.external_tasks(&project)
        })
        .await
        .ok_or("Factory database unavailable")?
        .map_err(|_| "could not list external tasks")?;
        let tasks: Vec<_> = operations
            .iter()
            .filter(|op| allowed(config, op))
            .map(|op| {
                let task = self.tasks.get(&op.task_id);
                json!({
                    "task_id": op.task_id,
                    "status": task.map(|task| task.status.to_string()),
                })
            })
            .collect();
        Ok(json!({ "tasks": tasks }))
    }

    pub(super) async fn runner_external_get(
        &mut self,
        config: &Config,
        id: &str,
    ) -> Result<Value, String> {
        let owned_id = id.to_owned();
        let (operation, stored_run, report) = store_read(self.store.clone(), move |store| {
            anyhow::Ok((
                store.external_task(&owned_id)?,
                store.latest_item_run_of_task(&owned_id)?,
                store.external_verification(&owned_id)?,
            ))
        })
        .await
        .ok_or("Factory database unavailable")?
        .map_err(|_| "could not read task")?;
        operation
            .filter(|op| allowed(config, op))
            .ok_or("external task not found")?;
        let task = self.tasks.get(id);
        let entry = self.runner.entries.get(id);
        let run = self.workflow_runs.get(id);
        let active_attempt = entry
            .and_then(|entry| entry.run_id.as_ref())
            .and_then(|id| self.runner.runs.get(id));
        let attempt = active_attempt.or(stored_run.as_ref());
        let checkpoint = run.and_then(|r| r.external_review.as_ref());
        let stage = match entry.map(|entry| entry.state) {
            Some(wire::RunnerEntryState::Queued) => json!("queued"),
            Some(wire::RunnerEntryState::Delivering) => json!("verification"),
            _ => json!(run.map(|run| run.wire_info().stage)),
        };
        Ok(json!({
            "task_id": id,
            "status": task.map(|task| task.status.to_string()),
            "stage": stage,
            "implementer": config::IMPLEMENTER,
            "reviewer": config::REVIEWER,
            "base_sha": checkpoint.map(|c| &c.base_sha),
            "recorded_candidate_sha": report.as_ref().map(|r| &r.candidate_sha),
            "verification": report.as_ref().map(|r| r.external_view()),
            "review": run.and_then(|run| run.last_verdict.map(|verdict| verdict.wire())),
            "finding_count": checkpoint.map(|c| c.findings.len()),
            "fix_attempts": run.map(|r| r.history.iter().filter(|stage| stage.kind == crate::daemon::workflow::StageKind::Fix).count()),
            "draft_pr_number": attempt.and_then(|r| r.pr_number),
            "blocked": entry.is_some_and(|e| e.wait.is_some()),
            "blocked_kind": task.and_then(|t| t.blocked_kind),
            "outcome": attempt.map(|run| run.outcome),
            "delivery_authorized": false
        }))
    }

    pub(super) async fn runner_external_cancel(
        &mut self,
        config: &Config,
        id: &str,
    ) -> Result<Value, String> {
        let op = self.external_operation_for_task(id).await?;
        if !allowed(config, &op) {
            return Err("external task not found".into());
        }
        if let Some(entry) = self.runner.entries.get(id) {
            match entry.state {
                wire::RunnerEntryState::Queued => {
                    // Preserve the task's identity and history on cancellation.
                    self.runner_drop_entry(id);
                    if let Some(task) = self.tasks.get_mut(id) {
                        task.set_status(crate::daemon::task::TaskStatus::Interrupted);
                        let task = task.clone();
                        self.persist(&task);
                        self.emit(Event::TaskUpdated(task));
                    }
                    self.runner_emit(&op.project);
                }
                wire::RunnerEntryState::Running => {
                    self.workflow_finalize(id, crate::daemon::workflow::WorkflowOutcome::Stopped)
                        .await?;
                }
                wire::RunnerEntryState::Delivering => {
                    self.runner_cancel_external_delivery(id, &op.project);
                }
                _ => return Err("the task is already terminal".into()),
            }
        }
        self.persist.flush().await;
        Ok(json!({ "task_id": id, "active": false }))
    }

    pub(super) fn runner_cancel_external_delivery(&mut self, id: &str, project: &str) {
        if let Some(cancel) = self.runner.external_cancels.get(id) {
            cancel.send_replace(true);
        }
        let run = self
            .runner
            .entries
            .get(id)
            .and_then(|entry| entry.run_id.as_ref())
            .and_then(|id| self.runner.runs.get(id))
            .cloned();
        self.runner_drop_entry(id);
        if let Some(mut run) = run {
            run.outcome = wire::ItemRunOutcome::Stopped;
            run.detail = Some(
                "External verification or recovery cancelled. Local work was retained.".into(),
            );
            self.runner_put_run(run, false);
        }
        self.runner_emit(project);
        self.runner_schedule_dispatch(project.into());
    }

    pub(crate) async fn external_operation_for_task(
        &mut self,
        id: &str,
    ) -> Result<Operation, String> {
        let id = id.to_owned();
        store_read(self.store.clone(), move |store| store.external_task(&id))
            .await
            .ok_or("Factory database unavailable")?
            .map_err(|_| "could not read external task authority")?
            .ok_or_else(|| "external task not found".into())
    }
}

fn allowed(config: &Config, operation: &Operation) -> bool {
    operation.repository == config.repository
        && operation.project == config.project
        && operation.project_path == config.project_path
}
