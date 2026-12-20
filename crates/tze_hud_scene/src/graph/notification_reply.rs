use super::{SceneGraph, overlay::NotificationReplyView};
use crate::types::{SceneId, ZoneContent, ZonePublishRecord};
use std::collections::HashMap;

/// Whether a visible answer-window card is currently frozen while the owner is away.
pub(super) fn is_answer_window_frozen(
    record: &ZonePublishRecord,
    choices: &HashMap<SceneId, String>,
    owner_away: bool,
) -> bool {
    owner_away && record.answer_window && !choices.contains_key(&record.publication_id)
}

/// A focused, nonempty reply field or owner-away state (for answer-window cards)
/// defers removal without rewriting the publisher's original wall deadline or
/// the independent MCP wait deadline.
pub(super) fn zone_publication_expiry(
    record: &ZonePublishRecord,
    reply_holding_expiry: Option<SceneId>,
    choices: &HashMap<SceneId, String>,
    owner_away: bool,
) -> Option<u64> {
    if reply_holding_expiry == Some(record.publication_id)
        || is_answer_window_frozen(record, choices, owner_away)
    {
        None
    } else {
        record.expires_at_wall_us
    }
}

impl SceneGraph {
    /// Whether the owner is currently away (locked, disconnected, console
    /// display off, or suspended).
    pub fn owner_away(&self) -> bool {
        self.overlay.owner_away_at_wall_us.is_some()
    }

    /// Transition the owner-away state at the current injected clock.
    /// Returns whether the state changed.
    pub fn set_owner_away(&mut self, away: bool) -> bool {
        if away {
            if self.overlay.owner_away_at_wall_us.is_some() {
                return false;
            }
            self.drain_expired_zone_publications();
            self.overlay.owner_away_at_wall_us = Some(self.now_wall_us());
            self.version += 1;
            true
        } else {
            let Some(away_start) = self.overlay.owner_away_at_wall_us.take() else {
                return false;
            };
            let now_us = self.now_wall_us();
            let elapsed = now_us.saturating_sub(away_start);
            let choices = &self.overlay.notification_choices;
            for record in self.zone_registry.active_publishes.values_mut().flatten() {
                if record.answer_window && !choices.contains_key(&record.publication_id) {
                    record.expires_at_wall_us = record
                        .expires_at_wall_us
                        .map(|at| at.saturating_add(elapsed));
                }
            }
            for scheduled in &mut self.scheduled_publications {
                if scheduled.is_answer_window() && scheduled.present_at_wall_us <= now_us {
                    scheduled.away_held = true;
                }
            }
            self.version += 1;
            true
        }
    }

    /// Wall deadline for stack animation and expiry processing.
    pub fn zone_publication_expiry(&self, record: &ZonePublishRecord) -> Option<u64> {
        zone_publication_expiry(
            record,
            self.overlay.notification_reply_holding_expiry(),
            &self.overlay.notification_choices,
            self.owner_away(),
        )
    }

    /// Wall expiry to report to agents (`hud_surfaces` and `wait_ms` deadline),
    /// preserving a frozen answer-window card's remaining time while away.
    pub fn reported_zone_publication_expiry(&self, record: &ZonePublishRecord) -> Option<u64> {
        if let Some(pause) = self.paused_live_ttl
            && pause.id == record.publication_id
        {
            return Some(self.now_wall_us().saturating_add(pause.remaining_us));
        }
        let expiry = record.expires_at_wall_us?;
        let pause = self
            .overlay
            .owner_away_at_wall_us
            .filter(|_| {
                record.answer_window
                    && !self
                        .overlay
                        .notification_choices
                        .contains_key(&record.publication_id)
            })
            .map_or(0, |start| self.now_wall_us().saturating_sub(start));
        Some(expiry.saturating_add(pause))
    }

    /// Open, redraw, or collapse the owner-local reply field. Closing a field
    /// that held its card past the original deadline expires it in this turn.
    pub fn set_notification_reply_view(&mut self, view: Option<NotificationReplyView>) -> bool {
        self.set_notification_reply_view_from(view, false)
    }

    pub fn set_notification_reply_preedit(
        &mut self,
        preedit: Option<(String, Option<(usize, usize)>)>,
    ) {
        if self.overlay.notification_reply_preedit != preedit {
            self.overlay.notification_reply_preedit = preedit;
            self.version += 1;
        }
    }

    pub fn set_notification_reply_scroll_row(&mut self, row: Option<usize>) {
        if self.overlay.notification_reply_scroll_row != row {
            self.overlay.notification_reply_scroll_row = row;
            self.version += 1;
        }
    }

    /// [`Self::set_notification_reply_view`]; `pressed` (the press's own
    /// activation of this reply action) also opens the field on a card that
    /// press holds past its deadline, and that field then keeps the card.
    pub(super) fn set_notification_reply_view_from(
        &mut self,
        view: Option<NotificationReplyView>,
        pressed: bool,
    ) -> bool {
        if self.overlay.notification_reply == view {
            return true;
        }
        let mut press_opened = false;
        if let Some(view) = &view
            && (self.owner_hidden().zones
                || self.overlay.notification_choices.contains_key(&view.publication_id)
                || !self.zone_registry.active_publishes.values().flatten().any(|record| {
                    let held = pressed
                        && record.expires_at_wall_us.is_some_and(|end| end <= self.now_wall_us())
                        && self.notification_press_holds(record);
                    press_opened |= record.publication_id == view.publication_id && held;
                    record.publication_id == view.publication_id
                        && (held || self.zone_publication_expiry(record).is_none_or(|end| end > self.now_wall_us()))
                        && matches!(&record.content, ZoneContent::Notification(card)
                            if card.actions.get(view.action_index).is_some_and(|action| action.reply.is_some()))
                }))
        {
            return false;
        }
        let previous_hold = self.overlay.notification_reply_holding_expiry();
        if press_opened {
            self.overlay.notification_reply_press_opened = view.as_ref().map(|v| v.publication_id);
        } else if view.as_ref().map(|v| v.publication_id)
            != self.overlay.notification_reply_press_opened
        {
            self.overlay.notification_reply_press_opened = None;
        }
        let prev_pub = self
            .overlay
            .notification_reply
            .as_ref()
            .map(|v| v.publication_id);
        let next_pub = view.as_ref().map(|v| v.publication_id);
        self.overlay.notification_reply = view;
        if next_pub.is_none() || next_pub != prev_pub {
            self.overlay.notification_reply_preedit = None;
            self.overlay.notification_reply_scroll_row = None;
        }
        self.version += 1;
        if previous_hold.is_some()
            && previous_hold != self.overlay.notification_reply_holding_expiry()
        {
            self.drain_expired_zone_publications();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        TestClock,
        graph::{NotificationGone, NotificationOutcome, PendingActionKind},
        render_wake::RenderWakeNotifier,
        types::{
            ContentionPolicy, NotificationAction, NotificationPayload, Rect, ZoneHitRegion,
            ZoneInteractionKind, ZoneRegistry,
        },
    };
    use std::sync::{Arc, atomic::AtomicBool};

    const ZONE: &str = "notification-area";
    const PUBLISHER: &str = "reply-agent";
    const EXPIRY_US: u64 = 10_000;
    const TEXT: &str = "use the staging DB";

    fn publish(scene: &mut SceneGraph, id: SceneId, key: &str, expiry: u64) {
        scene
            .publish_to_zone_inner(
                ZONE,
                ZoneContent::Notification(NotificationPayload {
                    text: "Which database?".into(),
                    actions: vec![NotificationAction {
                        label: "Other…".into(),
                        reply: Some("database".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                PUBLISHER,
                Some(key.into()),
                Some(expiry),
                None,
                Vec::new(),
                None,
                None,
                false,
                Some(id),
                None,
                None,
                false,
            )
            .unwrap();
    }

    fn fixture(text: &str) -> (SceneGraph, TestClock, ZoneHitRegion) {
        let clock = TestClock::from_us(1_000);
        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, Arc::new(clock.clone()));
        scene.zone_registry = ZoneRegistry::with_defaults();
        scene
            .zone_registry
            .zones
            .get_mut(ZONE)
            .unwrap()
            .contention_policy = ContentionPolicy::Stack { max_depth: 1 };
        let id = SceneId::new();
        scene.arm_notification_wait(
            id,
            PUBLISHER,
            Arc::new(AtomicBool::new(true)),
            100_000,
            RenderWakeNotifier::new(|| {}),
        );
        publish(&mut scene, id, "build", EXPIRY_US);
        let region = ZoneHitRegion {
            publication_id: id,
            zone_name: ZONE.into(),
            published_at_wall_us: scene.now_wall_us(),
            publisher_namespace: PUBLISHER.into(),
            bounds: Rect::new(0.0, 0.0, 100.0, 30.0),
            kind: ZoneInteractionKind::Action { index: 0 },
            interaction_id: "reply action".into(),
            tab_order: 0,
        };
        scene.overlay.zone_hit_regions.push(region.clone());
        assert!(
            scene.set_notification_reply_view(Some(NotificationReplyView {
                publication_id: id,
                action_index: 0,
                text: text.into(),
                cursor_byte: text.len(),
                selection_anchor: text.len(),
                at_capacity: false,
            }))
        );
        (scene, clock, region)
    }

    #[test]
    fn only_open_nonempty_field_defers_expiry_and_blur_expires_at_once() {
        for (text, active_when_due) in [("", false), (TEXT, true)] {
            let (mut scene, clock, region) = fixture(text);
            assert_eq!(
                scene.next_publication_expiry_wall_us(),
                (!active_when_due).then_some(EXPIRY_US)
            );
            clock.set_us(EXPIRY_US);
            assert_eq!(
                scene.drain_expired_zone_publications(),
                usize::from(!active_when_due)
            );
            if active_when_due {
                let record = &scene.zone_registry.active_for_zone(ZONE)[0];
                assert_eq!(record.expires_at_wall_us, Some(EXPIRY_US));
                assert!(scene.is_unanswered_question(record));
                assert_eq!(scene.notification_wait_outcome(region.publication_id), None);
                assert!(scene.set_notification_reply_view(None));
            }
            assert!(scene.zone_registry.active_for_zone(ZONE).is_empty());
            assert!(scene.overlay.notification_reply.is_none());
            assert_eq!(
                scene.notification_wait_outcome(region.publication_id),
                Some(NotificationOutcome::Gone(NotificationGone::Expired))
            );
        }
    }

    #[test]
    fn held_field_sends_once_after_ttl_and_preserves_the_answered_exit() {
        let (mut scene, clock, region) = fixture(TEXT);
        clock.set_us(EXPIRY_US);
        assert!(
            scene
                .submit_notification_reply(&region, TEXT.into(), 40)
                .is_some()
        );
        assert!(scene.overlay.notification_reply.is_none());
        assert_eq!(
            scene.next_publication_expiry_wall_us(),
            Some(EXPIRY_US + 40_000)
        );
        assert_eq!(
            scene.notification_wait_outcome(region.publication_id),
            Some(NotificationOutcome::Answered)
        );
        let action = scene
            .notification_wait_answer(region.publication_id, PUBLISHER)
            .unwrap();
        assert_eq!(
            action.kind,
            PendingActionKind::Reply {
                callback_id: "database".into(),
                text: TEXT.into()
            }
        );
        assert!(
            scene
                .submit_notification_reply(&region, TEXT.into(), 40)
                .is_none()
        );
    }

    #[test]
    fn dismissal_of_an_open_field_returns_the_existing_dismiss_receipt() {
        let (mut scene, clock, mut region) = fixture(TEXT);
        clock.set_us(EXPIRY_US);
        region.kind = ZoneInteractionKind::Dismiss;
        scene.overlay.zone_hit_regions.push(region.clone());
        assert!(matches!(
            scene.activate_notification(&region, 0),
            Some(crate::graph::NotificationActivation::Callback(_))
        ));
        assert!(scene.overlay.notification_reply.is_none());
        assert!(scene.zone_registry.active_for_zone(ZONE).is_empty());
        assert_eq!(
            scene
                .notification_wait_answer(region.publication_id, PUBLISHER)
                .unwrap()
                .kind,
            PendingActionKind::Dismiss
        );
    }

    #[test]
    fn exact_card_removal_drops_held_field_and_completes_existing_wait() {
        for reason in [
            NotificationGone::Replaced,
            NotificationGone::Cleared,
            NotificationGone::Displaced,
        ] {
            let (mut scene, clock, region) = fixture(TEXT);
            clock.set_us(EXPIRY_US);
            match reason {
                NotificationGone::Replaced => {
                    publish(&mut scene, SceneId::new(), "build", EXPIRY_US * 2)
                }
                NotificationGone::Cleared => scene
                    .clear_notification_key(ZONE, PUBLISHER, "build")
                    .unwrap(),
                NotificationGone::Displaced => {
                    publish(&mut scene, SceneId::new(), "second", EXPIRY_US * 2)
                }
                NotificationGone::Expired => unreachable!(),
            }
            assert!(scene.overlay.notification_reply.is_none());
            assert_eq!(
                scene.notification_wait_outcome(region.publication_id),
                Some(NotificationOutcome::Gone(reason))
            );
            assert!(
                scene
                    .submit_notification_reply(&region, TEXT.into(), 0)
                    .is_none()
            );
            assert!(scene.take_pending_actions(PUBLISHER).is_empty());
        }
    }

    /// A resident notification held unpresented while locked preserves its
    /// `PairingAuthorization`; revoking that pairing during lock rejects the
    /// card at unlock rather than presenting it.
    #[test]
    fn lock_held_resident_notification_honors_pairing_revocation_at_unlock() {
        use crate::config::agents::AgentDirectory;
        use crate::graph::publish::{Publication, Publisher};

        let clock = Arc::new(TestClock::from_us(1_000_000));
        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, clock.clone());
        scene.zone_registry = ZoneRegistry::with_defaults();
        assert!(scene.set_owner_away(true));

        let dir = AgentDirectory::unrestricted("dev");
        let auth = dir.resolve("dev", "resident-a").unwrap().authorization;
        let publisher = Publisher {
            namespace: "resident-a".into(),
            lease_id: None,
            origin: Some(SceneId::new()),
            resident_authorization: Some(auth),
            resident_raster: None,
        };
        let publication = Publication::Zone {
            zone_name: ZONE.into(),
            content: ZoneContent::Notification(NotificationPayload {
                text: "Ship?".into(),
                actions: vec![NotificationAction {
                    label: "Yes".into(),
                    callback_id: Some("yes".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            merge_key: None,
            expires_at_wall_us: Some(61_000_000),
            content_classification: None,
            breakpoints: Vec::new(),
            held: false,
            answer_window: true,
        };
        scene.publish(&publisher, &publication).unwrap();
        assert!(scene.zone_registry.active_for_zone(ZONE).is_empty());
        assert_eq!(scene.scheduled_publications.len(), 1);

        // Revoke the resident's pairing while the session is locked.
        let _ = dir.with_agent_change(dir.clone(), Some("resident-a"));
        clock.advance(60_000);
        assert!(scene.set_owner_away(false));
        let due = scene.apply_due_publications();
        assert_eq!(due.len(), 1);
        assert!(due[0].result.is_err());
        assert!(scene.zone_registry.active_for_zone(ZONE).is_empty());
    }
}
