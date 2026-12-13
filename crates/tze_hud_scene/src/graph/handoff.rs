//! Private state for an orderly process replacement, after client reauthorization.
//! The live scene stays locked through transfer. Never serialize waits, drafts,
//! active presses, agent configuration or the replacement's layout policy.
use super::*;
use serde_json::Value;

#[derive(Serialize, Deserialize)]
struct Question {
    record: ZonePublishRecord,
    window: bool,
    display: Option<String>,
    caption: Option<String>,
    token: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Handoff {
    leases: Vec<Lease>,
    actions: Vec<PendingAction>,
    questions: Vec<Question>,
    widgets: Vec<(WidgetPublishRecord, String, bool)>,
}

impl SceneGraph {
    pub fn handoff(&self, owners: &HashSet<String>) -> Value {
        let leases = self
            .leases
            .values()
            .filter(|l| owners.contains(&l.namespace) && l.is_active())
            .cloned()
            .collect();
        // A synchronous wait owns a claimed answer until encoding or cancellation.
        let actions = self
            .pending_actions
            .values()
            .flatten()
            .filter(|a| {
                owners.contains(&a.publisher_namespace) && !self.notification_answer_is_claimed(a)
            })
            .cloned()
            .collect();
        let questions = self
            .zone_registry
            .active_publishes
            .values()
            .flatten()
            .filter(|r| {
                owners.contains(&r.publisher_namespace)
                    && r.merge_key.is_some()
                    && self.is_unanswered_question(r)
            })
            .map(|r| {
                let mut record = r.clone();
                record.expires_at_wall_us = self.reported_zone_publication_expiry(r);
                Question {
                    record,
                    window: r.answer_window,
                    display: r.display.clone(),
                    caption: r.caption.clone(),
                    token: r.window_token.clone(),
                }
            })
            .collect();
        // Keep row and column order, independent of hash iteration.
        let dock: Vec<_> = self.dock_rows().iter().flat_map(|r| &r.widgets).collect();
        let mut widgets: Vec<_> = self
            .widget_registry
            .active_publishes
            .values()
            .flatten()
            .filter(|r| owners.contains(&r.publisher_namespace))
            .filter_map(|r| {
                let instance = self.widget_registry.instances.get(&r.widget_name)?;
                let mut saved = r.clone();
                saved.expires_at_wall_us = self.widget_expiry(r);
                Some((
                    saved,
                    instance.widget_type_name.clone(),
                    self.is_dock_widget(&r.widget_name),
                ))
            })
            .collect();
        widgets.sort_by_key(|(r, _, _)| dock.iter().position(|w| w.instance_name == r.widget_name));
        serde_json::to_value(Handoff {
            leases,
            actions,
            questions,
            widgets,
        })
        .unwrap_or_default()
    }

    /// Restore only under a still-live lease and current admission policy.
    pub fn restore_handoff(&mut self, owners: &HashSet<String>, data: Value) -> bool {
        let Ok(saved) = serde_json::from_value::<Handoff>(data) else {
            return false;
        };
        let now = self.now_wall_us();
        for l in saved.leases {
            if owners.contains(&l.namespace)
                && l.is_active()
                && !l.is_expired(now / 1000)
                && self.leases.len() < Self::MAX_RUNTIME_LEASES
            {
                self.leases.entry(l.id).or_insert(l);
            }
        }
        for action in saved.actions {
            if owners.contains(&action.publisher_namespace) {
                self.push_pending_action(action);
            }
        }
        for q in saved.questions {
            let r = q.record;
            let Some(id) = r.lease_id else { continue };
            if owners.contains(&r.publisher_namespace)
                && r.merge_key.is_some()
                && self.is_unanswered_question(&r)
                && self
                    .publish_notification_until_with_id(
                        &r.zone_name,
                        r.content,
                        &r.publisher_namespace,
                        id,
                        r.merge_key,
                        r.expires_at_wall_us,
                        r.publication_id,
                        q.window,
                    )
                    .is_ok()
                && let Some(active) = self.zone_registry.active_publishes.get_mut(&r.zone_name)
                && let Some(card) = active
                    .iter_mut()
                    .find(|p| p.publication_id == r.publication_id)
            {
                card.display = q.display;
                card.caption = q.caption;
                card.window_token = q.token;
                card.published_at_wall_us = r.published_at_wall_us;
            }
        }
        for (mut r, kind, dock) in saved.widgets {
            let owner = &r.publisher_namespace;
            if !owners.contains(owner)
                || r.expires_at_wall_us.is_some_and(|end| end <= now)
                || !r
                    .lease_id
                    .is_some_and(|id| self.check_zone_publish_lease(owner, id).is_ok())
            {
                continue;
            }
            if dock {
                if self
                    .publish_to_dock(&kind, r.params.clone(), owner, r.lease_id, 0, 0)
                    .is_err()
                {
                    continue;
                }
                r.widget_name = self
                    .dock_instance(owner, &kind)
                    .unwrap()
                    .instance_name
                    .clone();
            } else if self
                .widget_registry
                .instances
                .get(&r.widget_name)
                .is_none_or(|i| i.widget_type_name != kind)
                || self
                    .publish_to_widget_for_lease(
                        &r.widget_name,
                        r.params.clone(),
                        owner,
                        r.merge_key.clone(),
                        0,
                        r.expires_at_wall_us,
                        r.lease_id,
                    )
                    .is_err()
            {
                continue;
            }
            // Admission snapshots relative timers anew. Put the original
            // absolute countdown, elapsed anchor and auto-clear age back.
            let name = r.widget_name.clone();
            if let Some(records) = self.widget_registry.active_publishes.get_mut(&name)
                && let Some(last) = records
                    .iter_mut()
                    .rev()
                    .find(|v| v.publisher_namespace == *owner && v.merge_key == r.merge_key)
            {
                *last = r;
                self.refresh_widget_current_params(&name);
            }
        }
        self.drain_expired_widget_publications();
        true
    }
}
