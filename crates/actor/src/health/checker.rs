// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Health checker implementations (trait lives in `plexspaces-service-traits`).

pub use plexspaces_service_traits::health::{
    run_health_check, HealthCheckContext, HealthCheckError, HealthCheckResult, HealthChecker,
};

/// Runs `checker` and fails with [`HealthCheckError::Timeout`] once `ctx.timeout` has elapsed
/// (no limit when the context sets none).
///
/// The one place a checker's timeout is enforced for callers that await a checker directly
/// (the node's circuit breaker, which therefore records a hung dependency as a failure, and
/// the startup probe). The reporter's evaluator adds its own backstop for checkers that are
/// not wrapped, see the `evaluation` module.
pub async fn check_within_timeout(
    checker: &dyn HealthChecker,
    ctx: &HealthCheckContext,
) -> HealthCheckResult {
    match ctx.timeout {
        Some(limit) => tokio::time::timeout(limit, checker.check(ctx))
            .await
            .unwrap_or_else(|_| {
                Err(HealthCheckError::Timeout(format!(
                    "no answer within {limit:?}"
                )))
            }),
        None => checker.check(ctx).await,
    }
}

/// Always passes; not critical. Useful as a placeholder or to test the wiring.
pub struct PingChecker;

#[async_trait::async_trait]
impl HealthChecker for PingChecker {
    fn name(&self) -> &str {
        "ping"
    }

    fn is_critical(&self) -> bool {
        false
    }

    async fn check(&self, _ctx: &HealthCheckContext) -> HealthCheckResult {
        Ok(())
    }
}

/// Fails once the watched shutdown flag turns true; critical, so readiness drops during shutdown.
pub struct ShutdownChecker {
    shutdown_tx: tokio::sync::watch::Receiver<bool>,
}

impl ShutdownChecker {
    /// Watches `shutdown_rx`; `true` means shutdown has begun.
    pub fn new(shutdown_rx: tokio::sync::watch::Receiver<bool>) -> Self {
        Self {
            shutdown_tx: shutdown_rx,
        }
    }
}

#[async_trait::async_trait]
impl HealthChecker for ShutdownChecker {
    fn name(&self) -> &str {
        "shutdown"
    }

    fn is_critical(&self) -> bool {
        true
    }

    async fn check(&self, _ctx: &HealthCheckContext) -> HealthCheckResult {
        if *self.shutdown_tx.borrow() {
            Err(HealthCheckError::CheckFailed(
                "Process is shutting down".to_string(),
            ))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::system::v1::HealthStatus;

    #[tokio::test]
    async fn test_ping_checker() {
        let checker = PingChecker;
        let ctx = HealthCheckContext::default();

        let result = checker.check(&ctx).await;
        assert!(result.is_ok());
        assert_eq!(checker.name(), "ping");
        assert!(!checker.is_critical());
    }

    #[tokio::test]
    async fn test_shutdown_checker_not_shutting_down() {
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let checker = ShutdownChecker::new(rx);
        let ctx = HealthCheckContext::default();

        let result = checker.check(&ctx).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_shutdown_checker_shutting_down() {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let checker = ShutdownChecker::new(rx);
        let ctx = HealthCheckContext::default();

        tx.send(true).unwrap();

        let result = checker.check(&ctx).await;
        assert!(result.unwrap_err().to_string().contains("shutting down"));
    }

    /// Never answers, so only the timeout ends it.
    struct HungChecker;

    #[async_trait::async_trait]
    impl HealthChecker for HungChecker {
        fn name(&self) -> &str {
            "hung"
        }

        fn is_critical(&self) -> bool {
            true
        }

        async fn check(&self, _ctx: &HealthCheckContext) -> HealthCheckResult {
            std::future::pending().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_checker_fails_with_a_timeout_error_at_the_limit() {
        let started = tokio::time::Instant::now();
        let ctx = HealthCheckContext {
            timeout: Some(std::time::Duration::from_secs(3)),
        };

        let result = check_within_timeout(&HungChecker, &ctx).await;

        assert!(
            matches!(result, Err(HealthCheckError::Timeout(_))),
            "{result:?}"
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(3));
    }

    #[tokio::test]
    async fn a_checker_that_answers_in_time_keeps_its_result() {
        let ctx = HealthCheckContext::default();
        assert!(check_within_timeout(&PingChecker, &ctx).await.is_ok());

        let (tx, rx) = tokio::sync::watch::channel(true);
        let failing = check_within_timeout(&ShutdownChecker::new(rx), &ctx).await;
        assert!(
            matches!(failing, Err(HealthCheckError::CheckFailed(_))),
            "{failing:?}"
        );
        drop(tx);

        let unlimited = HealthCheckContext { timeout: None };
        assert!(check_within_timeout(&PingChecker, &unlimited).await.is_ok());
    }

    #[tokio::test]
    async fn test_run_health_check_success() {
        let checker = PingChecker;
        let ctx = HealthCheckContext::default();

        let result = run_health_check(&checker, &ctx).await;
        assert_eq!(result.status, HealthStatus::HealthStatusHealthy as i32);
        assert!(result.error_message.is_empty());
        assert!(result.checked_at.is_some());
        assert!(result.response_time.is_some());
    }

    #[tokio::test]
    async fn test_run_health_check_failure() {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let checker = ShutdownChecker::new(rx);
        let ctx = HealthCheckContext::default();

        tx.send(true).unwrap();

        let result = run_health_check(&checker, &ctx).await;
        assert_eq!(result.status, HealthStatus::HealthStatusUnhealthy as i32);
        assert!(!result.error_message.is_empty());
        assert!(result.checked_at.is_some());
    }
}
