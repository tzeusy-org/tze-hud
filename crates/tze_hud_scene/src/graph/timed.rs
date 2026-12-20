//! Schedule zone and widget publications for `present_at`.
//!
//! Arrival time is not presentation time (invariant 1). A publication whose
//! `present_at` is in the future waits in
//! [`SceneGraph::scheduled_publications`] and is applied by
//! [`SceneGraph::apply_due_publications`] in the frame commit stage once due.
//! [`SceneGraph::next_timed_content_wall_us`] gives the scheduler the earliest
//! eligible publication time.

use super::SceneGraph;
use super::publish::{Publication, Publisher};
use crate::types::SceneId;
use crate::validation::ValidationError;

/// A publication held until its `present_at` wall-clock time.
#[derive(Clone, Debug)]
pub struct ScheduledPublication {
    pub id: SceneId,
    pub present_at_wall_us: u64,
    pub publisher: Publisher,
    pub publication: Publication,
    pub notification_publication: Option<SceneId>,
    /// Answer-window card held past its nominal `present_at` while the owner is
    /// away; its full answer window starts at presentation.
    pub away_held: bool,
}

impl ScheduledPublication {
    /// Preserve an already accepted widget publication until it can present.
    fn waits_for_widget_resume(&self, widgets_paused: bool) -> bool {
        widgets_paused && matches!(self.publication, Publication::Widget { .. })
    }

    /// Whether this scheduled publication is an answer-window notification card.
    pub(crate) fn is_answer_window(&self) -> bool {
        matches!(
            &self.publication,
            Publication::Zone {
                content: crate::types::ZoneContent::Notification(_),
                answer_window: true,
                expires_at_wall_us: Some(_),
                ..
            }
        )
    }

    /// Preserve an answer-window notification until the owner returns.
    fn waits_for_owner_return(&self, owner_away: bool) -> bool {
        owner_away && self.is_answer_window()
    }

    /// Whether this is the agent's still-unleased resident-session content.
    pub(crate) fn has_origin(&self, origin: SceneId) -> bool {
        self.publisher.lease_id.is_none() && self.publisher.origin == Some(origin)
    }
}

/// The outcome of one due publication, reported so callers can log late
/// rejections.
#[derive(Clone, Debug)]
pub struct DuePublication {
    pub id: SceneId,
    pub result: Result<(), ValidationError>,
}

impl SceneGraph {
    /// Hold `publication` until `present_at_wall_us`, then apply it on the
    /// first commit at or after that time. Validation happens at apply time.
    /// A session origin is kept only for unleased content. Returns its id.
    pub fn schedule_publication(
        &mut self,
        present_at_wall_us: u64,
        mut publisher: Publisher,
        publication: Publication,
    ) -> SceneId {
        if publisher.lease_id.is_some() {
            publisher.origin = None;
        }
        self.cancel_superseded_scheduled_notification(&publisher, &publication);
        let id = SceneId::new();
        self.scheduled_publications.push(ScheduledPublication {
            id,
            present_at_wall_us,
            publisher,
            publication,
            notification_publication: None,
            away_held: false,
        });
        id
    }

    /// Admit a resident action before enqueue and recheck its pairing when due.
    /// Generic schedules retain their existing policy.
    pub fn schedule_resident_publication(
        &mut self,
        at: u64,
        publisher: Publisher,
        publication: Publication,
    ) -> Result<SceneId, ValidationError> {
        if let Publication::Zone { content, .. } = &publication
            && content.image_resource_id().is_some()
            && publisher.resident_raster.is_none()
        {
            return Err(Self::raster_unavailable());
        }
        let rejected = Self::resident_unavailable(&publisher);
        publisher
            .with_authorized(|| {
                if let Some(source) = &publisher.resident_raster {
                    self.validate_resident_raster(&publication, source)?;
                }
                Ok(self.schedule_publication(at, publisher.clone(), publication))
            })
            .unwrap_or(Err(rejected))
    }

    /// Admit a scheduled notification (preserving `notification_publication` for
    /// `wait_ms`) after atomically verifying any attached `ResidentRasterSource`.
    pub fn schedule_resident_notification(
        &mut self,
        at: u64,
        publisher: Publisher,
        publication: Publication,
        notification_id: SceneId,
    ) -> Result<SceneId, ValidationError> {
        if let Publication::Zone { content, .. } = &publication
            && content.image_resource_id().is_some()
            && publisher.resident_raster.is_none()
        {
            return Err(Self::raster_unavailable());
        }
        let rejected = Self::resident_unavailable(&publisher);
        publisher
            .with_authorized(|| {
                if let Some(source) = &publisher.resident_raster {
                    self.validate_resident_raster(&publication, source)?;
                }
                Ok(self.schedule_notification(at, publisher.clone(), publication, notification_id))
            })
            .unwrap_or(Err(rejected))
    }

    /// Reserve identity only for one notification publication. It never
    /// enters the resident protocol's origin identity.
    pub fn schedule_notification(
        &mut self,
        at: u64,
        publisher: Publisher,
        publication: Publication,
        notification_id: SceneId,
    ) -> SceneId {
        assert!(matches!(
            publication,
            Publication::Zone {
                content: crate::types::ZoneContent::Notification(_),
                ..
            }
        ));
        self.cancel_superseded_scheduled_notification(&publisher, &publication);
        let id = SceneId::new();
        self.scheduled_publications.push(ScheduledPublication {
            id,
            present_at_wall_us: at,
            publisher: Publisher {
                origin: None,
                ..publisher
            },
            publication,
            notification_publication: Some(notification_id),
            away_held: false,
        });
        id
    }

    /// Hold an immediate answer-window notification while the owner is away.
    pub(crate) fn schedule_away_held_notification(
        &mut self,
        at: u64,
        mut publisher: Publisher,
        publication: Publication,
        notification_id: Option<SceneId>,
    ) -> SceneId {
        if publisher.lease_id.is_some() {
            publisher.origin = None;
        }
        self.cancel_superseded_scheduled_notification(&publisher, &publication);
        let id = SceneId::new();
        self.scheduled_publications.push(ScheduledPublication {
            id,
            present_at_wall_us: at,
            publisher,
            publication,
            notification_publication: notification_id,
            away_held: true,
        });
        id
    }

    fn cancel_superseded_scheduled_notification(
        &mut self,
        publisher: &Publisher,
        publication: &Publication,
    ) {
        if let Publication::Zone {
            zone_name,
            content: crate::types::ZoneContent::Notification(_),
            merge_key: Some(key),
            ..
        } = publication
            && !key.is_empty()
        {
            self.cancel_scheduled_notification_key(
                zone_name,
                &publisher.namespace,
                key,
                super::NotificationGone::Replaced,
            );
        }
    }

    /// Remove the pending publications `cancel` selects, closing any
    /// notification wait they carried with `reason`. Returns how many were removed.
    fn cancel_scheduled_with_reason(
        &mut self,
        reason: super::NotificationGone,
        cancel: impl Fn(&ScheduledPublication) -> bool,
    ) -> usize {
        let before = self.scheduled_publications.len();
        let mut closed = Vec::new();
        self.scheduled_publications.retain(|scheduled| {
            let keep = !cancel(scheduled);
            if !keep {
                closed.extend(scheduled.notification_publication);
            }
            keep
        });
        for id in closed {
            self.finish_notification_wait(id, super::NotificationOutcome::Gone(reason));
        }
        self.prune_publication_orphans();
        before - self.scheduled_publications.len()
    }

    /// Remove the pending publications `cancel` selects, closing any
    /// notification wait they carried as cleared. Returns how many were removed.
    fn cancel_scheduled(&mut self, cancel: impl Fn(&ScheduledPublication) -> bool) -> usize {
        self.cancel_scheduled_with_reason(super::NotificationGone::Cleared, cancel)
    }

    /// Drop `namespace`'s pending publishes to `zone` (they have not
    /// materialized, so `clear` has nothing else to remove). Other agents'
    /// publications are untouched. Returns how many publishes were cancelled.
    pub fn cancel_scheduled_zone_publishes(&mut self, zone: &str, namespace: &str) -> usize {
        self.cancel_scheduled(|s| {
            s.publisher.namespace == namespace && s.publication.zone_name() == Some(zone)
        })
    }

    pub(crate) fn cancel_scheduled_notification_key(
        &mut self,
        zone: &str,
        namespace: &str,
        key: &str,
        reason: super::NotificationGone,
    ) -> usize {
        if key.is_empty() {
            return 0;
        }
        self.cancel_scheduled_with_reason(reason, |s| {
            s.publisher.namespace == namespace
                && matches!(&s.publication, Publication::Zone {
                    zone_name, content: crate::types::ZoneContent::Notification(_),
                    merge_key: Some(candidate), ..
                } if zone_name == zone && candidate == key)
        })
    }

    /// Cancel only this publisher's pending widget content, preserving peers.
    pub fn cancel_scheduled_widget_publishes(&mut self, widget: &str, namespace: &str) -> usize {
        self.cancel_scheduled(|s| {
            s.publisher.namespace == namespace && s.publication.widget_name() == Some(widget)
        })
    }

    /// A held pending widget starts its new TTL at actual presentation.
    pub fn hold_scheduled_widget_publishes(
        &mut self,
        widget: &str,
        namespace: &str,
        ttl_us: Option<u64>,
    ) -> bool {
        let mut held = false;
        for scheduled in &mut self.scheduled_publications {
            if scheduled.publisher.namespace != namespace {
                continue;
            }
            if let Publication::Widget {
                widget_name,
                ttl_us: pending_ttl,
                expires_at_wall_us,
                ..
            } = &mut scheduled.publication
                && widget_name == widget
            {
                *pending_ttl = ttl_us;
                *expires_at_wall_us = None;
                held = true;
            }
        }
        held
    }

    /// Nominal pending expiry for discovery; a late drain starts relative TTL
    /// afresh. Owner auto-clear applies to pending and active content alike.
    pub fn scheduled_widget_publication_expiries<'a>(
        &'a self,
        widget: &'a str,
        namespace: &'a str,
    ) -> impl Iterator<Item = Option<u64>> + 'a {
        let auto_clear_us = self
            .widget_registry
            .instances
            .get(widget)
            .and_then(|instance| instance.auto_clear_ms)
            .map(|ms| ms.saturating_mul(1_000));
        self.scheduled_publications
            .iter()
            .filter(move |scheduled| scheduled.publisher.namespace == namespace)
            .filter_map(move |scheduled| match &scheduled.publication {
                Publication::Widget {
                    widget_name,
                    ttl_us,
                    expires_at_wall_us,
                    ..
                } if widget_name == widget => {
                    let expiry = expires_at_wall_us.or_else(|| {
                        ttl_us.map(|ttl| scheduled.present_at_wall_us.saturating_add(ttl))
                    });
                    let cap =
                        auto_clear_us.map(|ttl| scheduled.present_at_wall_us.saturating_add(ttl));
                    Some(match (expiry, cap) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    })
                }
                _ => None,
            })
    }

    /// Retime `namespace`'s pending publishes to `zone` as a hold would an
    /// active one, except that the expiry counts from presentation
    /// (`present_at + ttl_ms`; `None` holds until cleared). Returns whether
    /// any were pending.
    pub fn hold_scheduled_zone_publishes(
        &mut self,
        zone: &str,
        namespace: &str,
        ttl_us: Option<u64>,
    ) -> bool {
        let now = self.now_wall_us();
        let owner_away = self.owner_away();
        let mut held = false;
        for s in &mut self.scheduled_publications {
            if s.publisher.namespace != namespace {
                continue;
            }
            if let Publication::Zone {
                zone_name,
                expires_at_wall_us,
                held: is_held,
                answer_window,
                ..
            } = &mut s.publication
                && zone_name == zone
            {
                let base = if s.away_held || (owner_away && *answer_window) {
                    s.present_at_wall_us.max(now)
                } else {
                    s.present_at_wall_us
                };
                *expires_at_wall_us = ttl_us.map(|t| base.saturating_add(t));
                *is_held = ttl_us.is_none();
                *answer_window = false;
                s.away_held = false;
                held = true;
            }
        }
        held
    }

    /// Wall expiry to report for a scheduled zone publication; an away-held
    /// answer-window card reports its full answer window from now.
    pub fn reported_scheduled_zone_expiry(&self, scheduled: &ScheduledPublication) -> Option<u64> {
        match &scheduled.publication {
            Publication::Zone {
                expires_at_wall_us,
                answer_window,
                ..
            } => {
                let expiry = (*expires_at_wall_us)?;
                let now = self.now_wall_us();
                if *answer_window
                    && (scheduled.away_held
                        || (self.owner_away() && scheduled.present_at_wall_us <= now))
                {
                    let ttl = expiry.saturating_sub(scheduled.present_at_wall_us);
                    Some(now.saturating_add(ttl))
                } else {
                    Some(expiry)
                }
            }
            Publication::Widget { .. } => None,
        }
    }

    /// Expiry of each caller-owned pending publication, for holding discovery.
    pub fn scheduled_zone_publication_expiries<'a>(
        &'a self,
        zone: &'a str,
        namespace: &'a str,
    ) -> impl Iterator<Item = Option<u64>> + 'a {
        self.scheduled_publications
            .iter()
            .filter(move |s| {
                s.publisher.namespace == namespace && s.publication.zone_name() == Some(zone)
            })
            .map(move |s| self.reported_scheduled_zone_expiry(s))
    }

    /// Count unanswered questions currently held unpresented while the owner is away.
    pub fn away_held_question_count(&self) -> usize {
        if !self.owner_away() {
            return 0;
        }
        let now = self.now_wall_us();
        self.scheduled_publications
            .iter()
            .filter(|s| {
                s.is_answer_window()
                    && (s.away_held || s.present_at_wall_us <= now)
                    && matches!(
                        &s.publication,
                        Publication::Zone {
                            content: crate::types::ZoneContent::Notification(payload),
                            ..
                        } if payload.actions.iter().any(|action| {
                            (action.callback_id.is_some() || action.reply.is_some())
                                && action.validate().is_ok()
                        })
                    )
            })
            .count()
    }

    /// Apply every scheduled publication whose `present_at` has arrived,
    /// oldest deadline first. Returns each one's outcome so callers can
    /// report late rejections.
    pub fn apply_due_publications(&mut self) -> Vec<DuePublication> {
        // Grace cancellation precedes materializing due content in every runtime.
        self.reap_orphaned_publications(self.clock.now_millis());
        let now_us = self.clock.now_us();
        let widgets_paused = self.widget_time_paused();
        let owner_away = self.owner_away();
        let can_present_now = |scheduled: &ScheduledPublication| {
            scheduled.present_at_wall_us <= now_us
                && !scheduled.waits_for_widget_resume(widgets_paused)
                && !scheduled.waits_for_owner_return(owner_away)
        };
        if !self.scheduled_publications.iter().any(can_present_now) {
            return Vec::new();
        }
        let (mut due, pending): (Vec<_>, Vec<_>) = std::mem::take(&mut self.scheduled_publications)
            .into_iter()
            .partition(can_present_now);
        self.scheduled_publications = pending;
        due.sort_by_key(|s| s.present_at_wall_us);
        // Defer orphan pruning until all due origins have had a chance to apply.
        let orphan_deadlines = std::mem::take(&mut self.publication_orphans);
        let results = due
            .into_iter()
            .map(|mut s| {
                if s.away_held
                    && let Publication::Zone {
                        expires_at_wall_us: Some(expiry),
                        answer_window: true,
                        ..
                    } = &mut s.publication
                {
                    let ttl = expiry.saturating_sub(s.present_at_wall_us);
                    *expiry = now_us.saturating_add(ttl);
                }
                let result = self.publish_with_id(
                    s.id,
                    &s.publisher,
                    &s.publication,
                    s.notification_publication,
                );
                if result.is_err()
                    && let Some(id) = s.notification_publication
                {
                    self.finish_notification_wait(
                        id,
                        super::NotificationOutcome::Gone(super::NotificationGone::Cleared),
                    );
                }
                DuePublication { id: s.id, result }
            })
            .collect();
        self.publication_orphans = orphan_deadlines;
        self.prune_publication_orphans();
        results
    }

    /// Earliest wall-clock deadline among scheduled publications.
    pub fn next_timed_content_wall_us(&self) -> Option<u64> {
        let widgets_paused = self.widget_time_paused();
        let owner_away = self.owner_away();
        self.scheduled_publications
            .iter()
            .filter(|scheduled| {
                !scheduled.waits_for_widget_resume(widgets_paused)
                    && !scheduled.waits_for_owner_return(owner_away)
            })
            .map(|s| s.present_at_wall_us)
            .chain(self.next_scheduled_callout_wall_us())
            .min()
    }
}
