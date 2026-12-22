// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Background task client over the node's task service (direct calls, no gRPC).

use plexspaces_common::task_service::{BackgroundTaskService, TaskServiceError};
use plexspaces_common::RequestContext;
use plexspaces_proto::tasks::v1::{TaskRecord, TaskSpec, TaskStatus};
use std::sync::Arc;

/// Client for background tasks (`runtime.tasks` queues).
///
/// Obtain it from the node's locator with [`TaskClient::from_service_locator`]. The scope of
/// every call is the tenant and namespace of `ctx`; a task of another scope is `NotFound`.
/// Delivery is at least once: give handlers that cannot repeat an `idempotency_key`.
pub struct TaskClient {
    service: Arc<dyn BackgroundTaskService>,
}

impl TaskClient {
    /// A client over `service`.
    pub fn new(service: Arc<dyn BackgroundTaskService>) -> Self {
        Self { service }
    }

    /// A client over the locator's task service.
    ///
    /// # Errors
    /// [`TaskServiceError::StoreUnavailable`] when the node has no task queues configured.
    pub async fn from_service_locator(
        locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
    ) -> Result<Self, TaskServiceError> {
        locator
            .get_task_service()
            .await
            .map(Self::new)
            .ok_or_else(|| {
                TaskServiceError::StoreUnavailable("no task queues are configured".to_string())
            })
    }

    /// Enqueue `spec`; returns the task id (the existing one for a repeated `idempotency_key`).
    pub async fn submit(
        &self,
        ctx: &RequestContext,
        spec: TaskSpec,
    ) -> Result<String, TaskServiceError> {
        self.service.submit(ctx, spec).await
    }

    /// The task's record: status, attempts and result.
    pub async fn get(
        &self,
        ctx: &RequestContext,
        task_id: &str,
    ) -> Result<TaskRecord, TaskServiceError> {
        self.service.get(ctx, task_id).await
    }

    /// Cancel a task that has not started; returns its resulting status.
    pub async fn cancel(
        &self,
        ctx: &RequestContext,
        task_id: &str,
    ) -> Result<TaskStatus, TaskServiceError> {
        self.service.cancel(ctx, task_id).await
    }

    /// One page of the caller's tasks in task-id order, and whether more follow.
    pub async fn list(
        &self,
        ctx: &RequestContext,
        offset: usize,
        limit: usize,
        status: Option<TaskStatus>,
    ) -> Result<(Vec<TaskRecord>, bool), TaskServiceError> {
        self.service.list(ctx, offset, limit, status).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use plexspaces_common::RequestContextExt;
    use std::time::Duration;

    /// Accepts every task, remembering the last spec.
    #[derive(Default)]
    struct Recording(std::sync::Mutex<Option<TaskSpec>>);

    #[async_trait]
    impl BackgroundTaskService for Recording {
        async fn submit(
            &self,
            _: &RequestContext,
            spec: TaskSpec,
        ) -> Result<String, TaskServiceError> {
            *self.0.lock().unwrap() = Some(spec);
            Ok("task-1".to_string())
        }
        async fn get(&self, _: &RequestContext, _: &str) -> Result<TaskRecord, TaskServiceError> {
            Err(TaskServiceError::NotFound)
        }
        async fn cancel(
            &self,
            _: &RequestContext,
            _: &str,
        ) -> Result<TaskStatus, TaskServiceError> {
            Ok(TaskStatus::TaskStatusCancelled)
        }
        async fn list(
            &self,
            _: &RequestContext,
            _: usize,
            _: usize,
            _: Option<TaskStatus>,
        ) -> Result<(Vec<TaskRecord>, bool), TaskServiceError> {
            Ok((Vec::new(), false))
        }
        async fn shutdown(&self, _: Duration) {}
    }

    #[tokio::test]
    async fn calls_reach_the_service_with_the_callers_scope() {
        let service = Arc::new(Recording::default());
        let client = TaskClient::new(service.clone());
        let ctx = RequestContext::new_without_auth("acme".to_string(), "ns".to_string());
        let spec = TaskSpec {
            queue_name: "jobs".into(),
            method: "run".into(),
            ..Default::default()
        };

        assert_eq!(client.submit(&ctx, spec).await.unwrap(), "task-1");
        assert_eq!(
            service.0.lock().unwrap().as_ref().unwrap().queue_name,
            "jobs"
        );
        assert_eq!(
            client.cancel(&ctx, "task-1").await.unwrap(),
            TaskStatus::TaskStatusCancelled
        );
        assert!(matches!(
            client.get(&ctx, "x").await,
            Err(TaskServiceError::NotFound)
        ));
        assert_eq!(
            client.list(&ctx, 0, 10, None).await.unwrap(),
            (Vec::new(), false)
        );
    }
}
