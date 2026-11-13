// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Chromosome Variant Calling Worker
//!
//! Calls variants (SNPs and indels) for a single chromosome.
//! Uses GATK or FreeBayes algorithms.
//!
//! One worker per chromosome (24 total: chr1-22, X, Y)
//!
//! ## Durability Support
//! The external GATK/FreeBayes call runs through `ctx.run`. With the durability facet attached,
//! its result is journaled when the call completes and returned from the journal, without
//! calling GATK again, when the message is replayed after a restart.

use crate::models::*;
use plexspaces_actor::{Actor as ActorTrait, ActorContext, BehaviorError, BehaviorType};
use plexspaces_channel::mailbox::Message;
use plexspaces_journaling::SideEffectType;
use plexspaces_sdk::new_message;
use tracing::info;

pub struct ChromosomeWorker {
    worker_id: String,
    chromosome: String,
    samples_processed: u64,
}

impl ChromosomeWorker {
    pub fn new(worker_id: String, chromosome: String) -> Self {
        Self {
            worker_id,
            chromosome,
            samples_processed: 0,
        }
    }

    /// Calls variants through `ctx.run` so a replayed message reuses the journaled result.
    async fn call_variants(
        &self,
        ctx: &ActorContext,
        sample_id: &str,
        bam_path: &str,
    ) -> Result<ChromosomeVariants, BehaviorError> {
        let step = format!("gatk_call_{}_{}", sample_id, self.chromosome);
        let (sample_id, bam_path, chromosome) =
            (sample_id.to_string(), bam_path.to_string(), self.chromosome.clone());

        let bytes = ctx
            .run(&step, SideEffectType::SideEffectTypeExternalCall, move || async move {
                // Simulated GATK/FreeBayes call; in production this is the real external call.
                let variants = Self::simulate_gatk_call(&sample_id, &bam_path, &chromosome);
                serde_json::to_vec(&variants)
            })
            .await
            .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;

        serde_json::from_slice(&bytes).map_err(|e| BehaviorError::ProcessingError(e.to_string()))
    }

/// Simulate GATK variant calling (in production, this calls real GATK/FreeBayes)
    fn simulate_gatk_call(sample_id: &str, _bam_path: &str, chromosome: &str) -> ChromosomeVariants {
        // Simulate variant calling
        // Different chromosomes have different variant counts
        let base_snps = match chromosome {
            "chr1" => 500,
            "chr2" => 480,
            "chrX" => 200,
            "chrY" => 50,
            _ => 300,
        };

        ChromosomeVariants {
            sample_id: sample_id.to_string(),
            chromosome: chromosome.to_string(),
            snp_count: base_snps,
            indel_count: base_snps / 10,
            vcf_path: format!("/data/{}_{}.vcf", sample_id, chromosome),
        }
    }
}

#[async_trait::async_trait]
impl ActorTrait for ChromosomeWorker {
    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenServer
    }

    async fn handle_message(&mut self, ctx: &ActorContext, msg: Message) -> Result<(), BehaviorError> {
        let request: VariantCallingRequest = serde_json::from_slice(&msg.payload)
            .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;

        info!(
            "ChromosomeWorker {} calling variants for sample: {} ({})",
            self.worker_id, request.sample_id, self.chromosome
        );

        let result = self
            .call_variants(ctx, &request.sample_id, &request.alignment_bam)
            .await?;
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
    fn test_chromosome_worker_creation() {
        let worker = ChromosomeWorker::new("chr1-worker".to_string(), "chr1".to_string());
        assert_eq!(worker.chromosome, "chr1");
    }

    #[test]
    fn test_variant_calling_simulation() {
        let result = ChromosomeWorker::simulate_gatk_call("SAMPLE001", "/data/sample.bam", "chr1");
        assert_eq!(result.chromosome, "chr1");
        assert_eq!(result.snp_count, 500); // chr1 has 500 SNPs
        assert_eq!(result.indel_count, 50); // chr1 has 50 indels (500/10)
    }

    #[test]
    fn test_different_chromosomes_simulation() {
        let result1 = ChromosomeWorker::simulate_gatk_call("SAMPLE001", "/data/sample.bam", "chr1");
        let resultx = ChromosomeWorker::simulate_gatk_call("SAMPLE001", "/data/sample.bam", "chrX");

        // chr1 should have more variants than chrX
        assert!(result1.snp_count > resultx.snp_count);
        assert_eq!(result1.snp_count, 500);
        assert_eq!(resultx.snp_count, 200);
    }
}
