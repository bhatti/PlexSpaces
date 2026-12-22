// SPDX-License-Identifier: AGPL-3.0-or-later

//! An actor factory for tests that records which actors were asked to stop, and can refuse or hang.

use async_trait::async_trait;
use plexspaces_actor::{ActorFactory, ActorId, MessageSender, RequestContext};
use std::sync::{Arc, Mutex};

type Failure = plexspaces_actor::ActorFactoryError;

/// Records every stop in call order; each stop fails with `refusal` when it is set.
#[derive(Default)]
pub(crate) struct RecordingStopFactory {
    stopped: Mutex<Vec<String>>,
    refusal: Option<&'static str>,
    hangs: bool,
}

impl RecordingStopFactory {
    /// A factory whose every stop fails with `refusal`.
    pub(crate) fn refusing(refusal: &'static str) -> Self {
        Self {
            stopped: Mutex::default(),
            refusal: Some(refusal),
            hangs: false,
        }
    }

    /// A factory whose every stop never finishes, like a teardown that never ends.
    pub(crate) fn hanging() -> Self {
        Self {
            stopped: Mutex::default(),
            refusal: None,
            hangs: true,
        }
    }

    /// The ids of the stops asked so far, in call order.
    pub(crate) fn stopped(&self) -> Vec<String> {
        self.stopped.lock().unwrap().clone()
    }
}

#[async_trait]
impl ActorFactory for RecordingStopFactory {
    async fn activate_virtual_actor(&self, _: &RequestContext, _: &ActorId) -> Result<(), Failure> {
        Err("not used".into())
    }

    async fn spawn_actor(
        &self,
        _: &RequestContext,
        _: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        _: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<Arc<dyn MessageSender>, Failure> {
        Err("not used".into())
    }

    async fn stop_actor(&self, _: &RequestContext, actor_id: &ActorId) -> Result<(), Failure> {
        self.stopped.lock().unwrap().push(actor_id.to_string());
        if self.hangs {
            std::future::pending::<()>().await;
        }
        self.refusal.map_or(Ok(()), |text| Err(text.into()))
    }
}
