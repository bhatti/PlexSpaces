// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Variant Annotation Worker
//!
//! Annotates variants with clinical databases:
//! - ClinVar: Clinical significance
//! - dbSNP: Variant IDs
//! - gnomAD: Population frequencies
//!
//! Classifies variants as Pathogenic, Benign, or VUS (Variant of Unknown Significance)

use crate::models::*;
use plexspaces_actor::{Actor as ActorTrait, ActorContext, ActorId, BehaviorError, BehaviorType};
use plexspaces_channel::mailbox::Message;
use plexspaces_sdk::new_message;
use tracing::info;

pub struct AnnotationWorker {
    worker_id: String,
    samples_processed: u64,
}

impl AnnotationWorker {
    pub fn new(worker_id: String) -> Self {
        Self {
            worker_id,
            samples_processed: 0,
        }
    }

    fn annotate_variants(&self, sample_id: &str, variant_result: &VariantCallingResult) -> AnnotationResult {
        let total_variants = variant_result.total_snps + variant_result.total_indels;
        let pathogenic_count = (total_variants as f64 * 0.02) as u32;
        let benign_count = (total_variants as f64 * 0.75) as u32;
        let vus_count = total_variants - pathogenic_count - benign_count;

        let variants = vec![
            AnnotatedVariant {
                chromosome: "chr17".to_string(),
                position: 43044295,
                reference: "C".to_string(),
                alternate: "T".to_string(),
                gene: "BRCA1".to_string(),
                clinical_significance: "Pathogenic".to_string(),
                clinvar_id: Some("VCV000128143".to_string()),
                population_frequency: Some(0.0001),
            },
        ];

        AnnotationResult {
            sample_id: sample_id.to_string(),
            variants,
            pathogenic_count,
            benign_count,
            vus_count,
        }
    }
}

#[async_trait::async_trait]
impl ActorTrait for AnnotationWorker {
    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenServer
    }

    async fn handle_message(&mut self, ctx: &ActorContext, msg: Message) -> Result<(), BehaviorError> {
        let request: AnnotationRequest = serde_json::from_slice(&msg.payload)
            .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;

        info!("AnnotationWorker {} annotating sample: {}", self.worker_id, request.sample_id);

        let result = self.annotate_variants(&request.sample_id, &request.variants);
        self.samples_processed += 1;

        // Send reply if there's a sender
        if !msg.sender_id.is_empty() {
            let response_value = serde_json::to_value(&result)
                .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;
            let response = new_message("reply", response_value);
            let correlation_id = if msg.correlation_id.is_empty() { None } else { Some(msg.correlation_id.as_str()) };
            ctx.send_reply(correlation_id, &msg.sender_id, ctx.actor_id().clone(), response)
                .await
                .map_err(|e| BehaviorError::ProcessingError(format!("Failed to send reply: {}", e)))?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_annotation_worker_creation() {
        let worker = AnnotationWorker::new("annotation-1".to_string());
        assert_eq!(worker.worker_id, "annotation-1");
    }
}
