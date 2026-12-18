//! A reserved answer stays in its queue until its reply is encoded.

use crate::server::{InputNotifiers, PortalHandle};
use crate::tools::InputPollLease;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{Mutex, MutexGuard};
use tze_hud_portal::hub::{Input, PortalHub, PortalKey};
use tze_hud_scene::{SceneGraph, SceneId, render_wake::RenderWakeNotifier};

pub(crate) struct WaitClaim {
    pub scene: Arc<Mutex<SceneGraph>>,
    pub id: SceneId,
    pub namespace: String,
    pub active: Arc<AtomicBool>,
    pub ready: RenderWakeNotifier,
}

impl Drop for WaitClaim {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        if let Ok(mut scene) = self.scene.try_lock() {
            scene.release_notification_wait(self.id);
        }
        // A concurrent input wait must observe any now-unclaimed answer even
        // when cancellation happened while another owner held the scene lock.
        self.ready.notify();
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PortalWaitEntry {
    pub token: u64,
    pub incarnation: u64,
    pub accepted_at_us: u64,
    pub preexisting_ids: HashSet<String>,
}

impl PortalWaitEntry {
    pub(crate) fn claimed_input<'a>(
        &self,
        hub: &'a PortalHub,
        owner: &str,
        pid: &str,
        now_us: u64,
    ) -> Option<&'a Input> {
        let key = PortalKey::new(owner, pid);
        if hub.incarnation(&key) != Some(self.incarnation) {
            return None;
        }
        let portal = hub.get(&key)?;
        portal.inputs.iter().find(|input| {
            !self.preexisting_ids.contains(&input.id)
                && input.at_us >= self.accepted_at_us
                && input.expires_us > now_us
        })
    }
}

pub(crate) type PortalWaitMap = Arc<StdMutex<HashMap<(String, String), PortalWaitEntry>>>;

pub(crate) struct PortalWaitClaim {
    pub waits: PortalWaitMap,
    pub owner: String,
    pub portal_id: String,
    pub entry: PortalWaitEntry,
    pub portals: PortalHandle,
    pub portal_wake: RenderWakeNotifier,
    pub input_notifiers: InputNotifiers,
}

impl PortalWaitClaim {
    pub(crate) fn claimed_input<'a>(&self, hub: &'a PortalHub, now_us: u64) -> Option<&'a Input> {
        self.entry
            .claimed_input(hub, &self.owner, &self.portal_id, now_us)
    }

    fn consume(&self, input_id: &str) {
        let changed = match self.portals.hub.lock() {
            Ok(mut hub) => {
                hub.poll_input_with_changes(
                    &self.owner,
                    &[input_id.to_owned()],
                    Some(0),
                    self.portals.clock.now_us(),
                )
                .1
            }
            Err(_) => false,
        };
        if changed {
            self.portal_wake.notify();
        }
    }
}

impl Drop for PortalWaitClaim {
    fn drop(&mut self) {
        let key = (self.owner.clone(), self.portal_id.clone());
        let mut waits = self.waits.lock().unwrap_or_else(|p| p.into_inner());
        if waits
            .get(&key)
            .is_some_and(|current| current.token == self.entry.token)
        {
            waits.remove(&key);
        }
        drop(waits);
        self.input_notifiers.notify_if_present(&self.owner);
    }
}

enum PreparedAnswer<'a> {
    Notification {
        // Drop the lock before the claim's post-unlock readiness callback.
        scene: MutexGuard<'a, SceneGraph>,
        claim: WaitClaim,
    },
    Portal {
        claim: PortalWaitClaim,
        input_id: String,
    },
}

/// Only dispatch can commit a prepared answer, after successful JSON encoding.
/// Dropping this value before then releases ownership without consuming input.
pub(crate) struct PublishReply<'a> {
    pub value: Value,
    answer: Option<PreparedAnswer<'a>>,
    _activity: Option<InputPollLease>,
}

impl<'a> PublishReply<'a> {
    pub(crate) fn plain(value: Value) -> Self {
        Self {
            value,
            answer: None,
            _activity: None,
        }
    }

    pub(crate) fn answered(
        value: Value,
        scene: MutexGuard<'a, SceneGraph>,
        claim: WaitClaim,
        activity: Option<InputPollLease>,
    ) -> Self {
        Self {
            value,
            answer: Some(PreparedAnswer::Notification { scene, claim }),
            _activity: activity,
        }
    }

    pub(crate) fn portal_answered(
        value: Value,
        claim: PortalWaitClaim,
        input_id: String,
        activity: Option<InputPollLease>,
    ) -> Self {
        Self {
            value,
            answer: Some(PreparedAnswer::Portal { claim, input_id }),
            _activity: activity,
        }
    }

    pub(crate) fn encoded(mut self) {
        match self.answer.as_mut() {
            Some(PreparedAnswer::Notification { scene, claim }) => {
                scene.consume_notification_wait_answer(claim.id, &claim.namespace);
            }
            Some(PreparedAnswer::Portal { claim, input_id }) => {
                claim.consume(input_id);
            }
            None => {}
        }
    }
}
