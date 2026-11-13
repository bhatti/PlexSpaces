// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! # CompressionInterceptor - inert placeholder
//!
//! ## Status
//! This interceptor does **not** compress or decompress anything: interceptors see only
//! request metadata, never message bodies, so they cannot implement compression. It always
//! allows the request and ignores every `CompressionMiddlewareConfig` field.
//!
//! ## Where real compression lives
//! gRPC compression is a transport setting of tonic's generated servers and clients,
//! configured with `runtime.grpc.compression` (`mode`: `off`, `accept_only`, `enabled`;
//! `algorithm`: `gzip`, `zstd`). See `plexspaces_actor::GrpcCompression` and
//! `docs/configuration.md`.

use crate::chain::{Interceptor, InterceptorError};
use async_trait::async_trait;
use plexspaces_proto::grpc::v1::{
    CompressionMiddlewareConfig, InterceptorDecision, InterceptorRequest, InterceptorResponse,
    InterceptorResult,
};

/// Inert library placeholder; see the module docs for the transport setting that compresses.
pub struct CompressionInterceptor {
    _config: CompressionMiddlewareConfig,
}

impl CompressionInterceptor {
    /// Create CompressionInterceptor from proto config
    pub fn new(config: CompressionMiddlewareConfig) -> Self {
        Self { _config: config }
    }
}

impl Default for CompressionInterceptor {
    fn default() -> Self {
        Self::new(CompressionMiddlewareConfig::default())
    }
}

#[async_trait]
impl Interceptor for CompressionInterceptor {
    async fn before_request(
        &self,
        _context: &InterceptorRequest,
    ) -> Result<InterceptorResult, InterceptorError> {
        Ok(InterceptorResult {
            decision: InterceptorDecision::InterceptorDecisionAllow as i32,
            error_message: String::new(),
            modified_headers: std::collections::HashMap::new(),
            metrics: vec![],
        })
    }

    async fn after_response(
        &self,
        _context: &InterceptorResponse,
    ) -> Result<InterceptorResult, InterceptorError> {
        Ok(InterceptorResult {
            decision: InterceptorDecision::InterceptorDecisionAllow as i32,
            error_message: String::new(),
            modified_headers: std::collections::HashMap::new(),
            metrics: vec![],
        })
    }

    fn name(&self) -> &str {
        "compression"
    }

    fn priority(&self) -> i32 {
        50
    }
}
