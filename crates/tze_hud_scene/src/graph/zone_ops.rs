use super::notification_wait::is_unanswered_question;
use super::*;
use std::collections::hash_map::Entry;

type AdmissionMeasure<'a> = dyn FnMut(&SceneGraph, &ZoneContent, Option<&str>, Option<&str>) + 'a;

enum AdmissionTiming<'a> {
    Absolute {
        expiry: Option<u64>,
        urgency_default: bool,
    },
    AfterMeasurement {
        ttl_us: Option<u64>,
        measure: &'a mut AdmissionMeasure<'a>,
    },
}

impl SceneGraph {
    /// Agent writes cannot change owner configuration or runtime-local widget state.
    pub fn validate_widget_param_audience(
        widget: &str,
        declaration: &crate::types::WidgetParameterDeclaration,
    ) -> Result<(), ValidationError> {
        use crate::types::WidgetParamAudience;
        let reason = match declaration.audience {
            WidgetParamAudience::Model => return Ok(()),
            WidgetParamAudience::Owner if declaration.name == "fill_color" => {
                "owner-set via initial_params; publish severity instead"
            }
            WidgetParamAudience::Owner => "owner-set via initial_params; omit it",
            WidgetParamAudience::Runtime => "runtime-set; omit it",
        };
        Err(ValidationError::WidgetParameterInvalidValue {
            widget: widget.to_string(),
            param: declaration.name.clone(),
            reason: reason.into(),
        })
    }
    /// Notification routing keys are exact UTF-8 bytes, with empty meaning absent.
    const MAX_NOTIFICATION_KEY_BYTES: usize = 256;

    pub fn validate_notification_key(key: Option<&str>) -> Result<(), ValidationError> {
        if key.is_some_and(|key| key.len() > Self::MAX_NOTIFICATION_KEY_BYTES) {
            return Err(ValidationError::InvalidField {
                field: "key".into(),
                reason: "notification key must be at most 256 UTF-8 bytes".into(),
            });
        }
        Ok(())
    }

    /// Validate before narrowing JSON f64 values, so rounding cannot hide a
    /// range violation. Typed f32 callers use the same check.
    pub fn validate_widget_f32_value(
        widget: &str,
        param: &str,
        decl: &crate::types::WidgetParameterDeclaration,
        value: f64,
    ) -> Result<f32, ValidationError> {
        let min = decl.constraints.as_ref().and_then(|c| c.f32_min);
        let max = decl.constraints.as_ref().and_then(|c| c.f32_max);
        let invalid = !value.is_finite()
            || value.abs() > f64::from(f32::MAX)
            || min.is_some_and(|min| value < f64::from(min))
            || max.is_some_and(|max| value > f64::from(max));
        // A whole-number count is refused (checked before narrowing, so a
        // fraction too small for f32 still fails), and every refusal of one
        // names the integer bound.
        if decl.constraints.as_ref().is_some_and(|c| c.f32_integer)
            && (invalid || value.fract() != 0.0)
        {
            return Err(ValidationError::WidgetParameterTypeMismatch {
                widget: widget.to_string(),
                param: param.to_string(),
                expected: decl.value_hint(),
            });
        }
        if invalid {
            let range = match (min, max) {
                (Some(min), Some(max)) => format!("{min}..{max} inclusive"),
                (Some(min), None) => format!("at least {min}"),
                (None, Some(max)) => format!("at most {max}"),
                (None, None) => format!("within +/-{}", f64::from(f32::MAX)),
            };
            return Err(ValidationError::WidgetParameterInvalidValue {
                widget: widget.to_string(),
                param: param.to_string(),
                reason: format!("f32 must be finite and {range}"),
            });
        }
        Ok(value as f32)
    }

    fn validate_widget_param_value(
        widget_name: &str,
        param_name: &str,
        decl: &crate::types::WidgetParameterDeclaration,
        submitted_value: &crate::types::WidgetParameterValue,
    ) -> Result<crate::types::WidgetParameterValue, ValidationError> {
        use crate::types::{WidgetParamConstraints, WidgetParamType, WidgetParameterValue};

        let empty_constraints = WidgetParamConstraints::default();
        let constraints = decl.constraints.as_ref().unwrap_or(&empty_constraints);

        match (&decl.param_type, submitted_value) {
            (WidgetParamType::Deadline, WidgetParameterValue::Deadline(d)) if d.valid() => {
                // A supplied runtime snapshot is never an agent-set absolute
                // time; the direction comes from the declaration.
                Ok(WidgetParameterValue::Deadline(crate::WidgetDeadline {
                    counts_up: decl.deadline_counts_up(),
                    ..crate::WidgetDeadline::relative(d.ends_in_ms)
                }))
            }
            (WidgetParamType::Deadline, _) => Err(ValidationError::WidgetParameterTypeMismatch {
                widget: widget_name.to_string(),
                param: param_name.to_string(),
                expected: decl.value_hint(),
            }),
            (WidgetParamType::F32, WidgetParameterValue::F32(v)) => {
                Self::validate_widget_f32_value(widget_name, param_name, decl, f64::from(*v))
                    .map(WidgetParameterValue::F32)
            }
            (WidgetParamType::F32, _) => Err(ValidationError::WidgetParameterTypeMismatch {
                widget: widget_name.to_string(),
                param: param_name.to_string(),
                expected: decl.value_hint(),
            }),
            (WidgetParamType::String, WidgetParameterValue::String(s)) => {
                let mut max_bytes = constraints.string_max_bytes.unwrap_or(1024) as usize;
                if max_bytes == 0 {
                    max_bytes = 1024;
                }
                if s.len() > max_bytes {
                    return Err(ValidationError::WidgetParameterInvalidValue {
                        widget: widget_name.to_string(),
                        param: param_name.to_string(),
                        reason: format!(
                            "string value of {} bytes exceeds max_length of {}",
                            s.len(),
                            max_bytes
                        ),
                    });
                }
                Ok(WidgetParameterValue::String(s.clone()))
            }
            (WidgetParamType::String, _) => Err(ValidationError::WidgetParameterTypeMismatch {
                widget: widget_name.to_string(),
                param: param_name.to_string(),
                expected: decl.value_hint(),
            }),
            (WidgetParamType::Color, WidgetParameterValue::Color(c)) => {
                for (channel, value) in [("r", c.r), ("g", c.g), ("b", c.b), ("a", c.a)] {
                    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                        return Err(ValidationError::WidgetParameterInvalidValue {
                            widget: widget_name.to_string(),
                            param: param_name.to_string(),
                            reason: format!("color.{channel} must be finite in 0..1 inclusive"),
                        });
                    }
                }
                Ok(WidgetParameterValue::Color(*c))
            }
            (WidgetParamType::Color, _) => Err(ValidationError::WidgetParameterTypeMismatch {
                widget: widget_name.to_string(),
                param: param_name.to_string(),
                expected: decl.value_hint(),
            }),
            (WidgetParamType::Enum, WidgetParameterValue::Enum(v)) => {
                if !constraints.enum_allowed_values.is_empty()
                    && !constraints.enum_allowed_values.contains(v)
                {
                    return Err(ValidationError::WidgetParameterInvalidValue {
                        widget: widget_name.to_string(),
                        param: param_name.to_string(),
                        reason: format!(
                            "must be one of {}",
                            constraints.enum_allowed_values.join("|")
                        ),
                    });
                }
                Ok(WidgetParameterValue::Enum(v.clone()))
            }
            (WidgetParamType::Enum, _) => Err(ValidationError::WidgetParameterTypeMismatch {
                widget: widget_name.to_string(),
                param: param_name.to_string(),
                expected: decl.value_hint(),
            }),
        }
    }

    // ─── Zone operations ─────────────────────────────────────────────────

    pub fn zone_by_id(&self, id: SceneId) -> Option<&ZoneDefinition> {
        self.zone_registry.zones.values().find(|z| z.id == id)
    }

    /// Live owner placement takes precedence without rewriting the definition.
    pub fn effective_zone_geometry(&self, zone: &ZoneDefinition) -> GeometryPolicy {
        self.overlay
            .zone_placements
            .get(&zone.id)
            .copied()
            .unwrap_or(zone.geometry_policy)
    }

    /// Apply a session-only relative placement. No publication/version change.
    pub fn set_zone_placement(&mut self, id: SceneId, placement: GeometryPolicy) -> bool {
        if !matches!(placement, GeometryPolicy::Relative { .. })
            || self
                .zone_by_id(id)
                .is_none_or(|zone| self.effective_zone_geometry(zone) == placement)
        {
            return false;
        }
        self.overlay.zone_placements.insert(id, placement);
        self.bump_geometry_epoch();
        true
    }

    pub fn reset_zone_placement(&mut self, id: SceneId) -> bool {
        if self.overlay.zone_placements.remove(&id).is_none() {
            return false;
        }
        self.bump_geometry_epoch();
        true
    }

    /// Register a zone definition in the zone registry.
    pub fn register_zone(&mut self, zone: ZoneDefinition) {
        self.zone_registry.register(zone);
        self.prune_publication_orphans();
        self.version += 1;
    }

    /// Unregister a zone by name. Returns the removed definition if found.
    pub fn unregister_zone(&mut self, name: &str) -> Option<ZoneDefinition> {
        let removed = self.zone_registry.unregister(name);
        if removed.is_some() {
            self.prune_publication_orphans();
            self.version += 1;
        }
        removed
    }

    /// Publish content to a zone. Applies contention policy.
    ///
    /// Token validation is out-of-scope for the pure scene graph layer;
    /// callers (e.g., the gRPC server) must validate the token before calling this.
    ///
    /// # Arguments
    /// - `zone_name` — zone type name, resolved in the global `zone_registry` (v1: publishes
    ///   are global, not tab-scoped; tab-scoped zone instances are not supported)
    /// - `content` — content payload; must match one of the zone's accepted_media_types
    /// - `publisher_namespace` — the publishing agent's namespace
    /// - `merge_key` — key for MergeByKey contention (ignored for other policies)
    /// - `expires_at_wall_us` — optional wall-clock expiry (µs since epoch)
    /// - `content_classification` — optional opaque content classification tag
    pub fn publish_to_zone(
        &mut self,
        zone_name: &str,
        content: ZoneContent,
        publisher_namespace: &str,
        merge_key: Option<String>,
        expires_at_wall_us: Option<u64>,
        content_classification: Option<String>,
    ) -> Result<(), ValidationError> {
        self.publish_to_zone_for_lease(
            zone_name,
            content,
            publisher_namespace,
            merge_key,
            expires_at_wall_us,
            content_classification,
            Vec::new(),
            None,
        )
    }

    /// Publish to a zone, recording `lease_id` as the publishing lease.
    ///
    /// The core of every zone publish. A terminal lease clears exactly the
    /// publications recorded under its id ([`Self::clear_publications_for_lease`]);
    /// `None` means the publication belongs to no lease and survives every reap.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_to_zone_for_lease(
        &mut self,
        zone_name: &str,
        content: ZoneContent,
        publisher_namespace: &str,
        merge_key: Option<String>,
        expires_at_wall_us: Option<u64>,
        content_classification: Option<String>,
        breakpoints: Vec<u64>,
        lease_id: Option<SceneId>,
    ) -> Result<(), ValidationError> {
        self.publish_to_zone_inner(
            zone_name,
            content,
            publisher_namespace,
            merge_key,
            expires_at_wall_us,
            content_classification,
            breakpoints,
            lease_id,
            None,
            true,
            None,
            None,
            None,
            false,
        )
    }

    /// `urgency_default` gives a notification with no explicit expiry its
    /// urgency-derived one; `false` leaves it held until cleared.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_to_zone_inner(
        &mut self,
        zone_name: &str,
        content: ZoneContent,
        publisher_namespace: &str,
        merge_key: Option<String>,
        expires_at_wall_us: Option<u64>,
        content_classification: Option<String>,
        breakpoints: Vec<u64>,
        lease_id: Option<SceneId>,
        publication_origin: Option<SceneId>,
        urgency_default: bool,
        publication_id: Option<SceneId>,
        resident_authorization: Option<crate::config::agents::PairingAuthorization>,
        resident_raster: Option<std::sync::Arc<ResidentRasterSource>>,
        answer_window: bool,
    ) -> Result<(), ValidationError> {
        self.publish_to_zone_with_timing(
            zone_name,
            content,
            publisher_namespace,
            merge_key,
            content_classification,
            breakpoints,
            lease_id,
            publication_origin,
            publication_id,
            resident_authorization,
            resident_raster,
            answer_window,
            AdmissionTiming::Absolute {
                expiry: expires_at_wall_us,
                urgency_default,
            },
        )
        .map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_to_zone_with_timing(
        &mut self,
        zone_name: &str,
        content: ZoneContent,
        publisher_namespace: &str,
        merge_key: Option<String>,
        content_classification: Option<String>,
        breakpoints: Vec<u64>,
        lease_id: Option<SceneId>,
        publication_origin: Option<SceneId>,
        publication_id: Option<SceneId>,
        resident_authorization: Option<crate::config::agents::PairingAuthorization>,
        resident_raster: Option<std::sync::Arc<ResidentRasterSource>>,
        answer_window: bool,
        timing: AdmissionTiming<'_>,
    ) -> Result<(u64, Option<u64>), ValidationError> {
        // Check zone exists and content type is accepted
        let (contention_policy, max_publishers, accepted) = {
            let zone = self.zone_registry.get_by_name(zone_name).ok_or_else(|| {
                ValidationError::ZoneNotFound {
                    name: zone_name.to_string(),
                }
            })?;
            let accepted = Self::content_media_type(&content)
                .map(|mt| zone.accepted_media_types.contains(&mt))
                .unwrap_or(true);
            (zone.contention_policy, zone.max_publishers, accepted)
        };

        if !accepted {
            return Err(ValidationError::ZoneMediaTypeMismatch {
                zone: zone_name.to_string(),
            });
        }

        let notification = matches!(&content, ZoneContent::Notification(_));
        let merge_key = if notification {
            Self::validate_notification_key(merge_key.as_deref())?;
            merge_key.filter(|key| !key.is_empty())
        } else {
            merge_key
        };
        let now_us = self.clock.now_us();

        // Auto-dismiss: if no explicit expires_at is provided and the content is a
        // Notification, derive expires_at from the urgency level.
        //
        // Urgency → default TTL mapping (per NotificationPayload semantics):
        //   0 (low)         → 8 s
        //   1 (normal)      → 8 s
        //   2 (urgent)      → 15 s
        //   3+ (critical)   → 30 s
        //
        // A publisher-supplied expires_at always takes precedence.
        let effective_expires_at = match &timing {
            AdmissionTiming::Absolute {
                expiry,
                urgency_default,
            } => expiry.or_else(|| match &content {
                ZoneContent::Notification(payload) if *urgency_default => {
                    let ttl_us = match payload.urgency {
                        0 | 1 => Self::NOTIFICATION_TTL_INFO_US,
                        2 => Self::NOTIFICATION_TTL_WARNING_US,
                        _ => Self::NOTIFICATION_TTL_CRITICAL_US,
                    };
                    Some(now_us.saturating_add(ttl_us))
                }
                _ => None,
            }),
            AdmissionTiming::AfterMeasurement { .. } => None,
        };

        // Only a card with actions and an expiry (set below once measured)
        // can use the owner's answer window.
        let answer_window = answer_window
            && matches!(&content, ZoneContent::Notification(n) if !n.actions.is_empty());
        let has_expiry = match &timing {
            AdmissionTiming::AfterMeasurement { ttl_us, .. } => ttl_us.is_some(),
            AdmissionTiming::Absolute { .. } => effective_expires_at.is_some(),
        };
        if self.session_locked() && answer_window && has_expiry {
            let (held_now_us, held_expires_at) = match timing {
                AdmissionTiming::AfterMeasurement { ttl_us, measure } => {
                    measure(self, &content, merge_key.as_deref(), None);
                    let now = self.clock.now_us();
                    (now, ttl_us.map(|ttl| now.saturating_add(ttl)))
                }
                AdmissionTiming::Absolute { .. } => (now_us, effective_expires_at),
            };
            let publisher = super::publish::Publisher {
                namespace: publisher_namespace.to_string(),
                lease_id,
                origin: publication_origin.filter(|_| lease_id.is_none()),
                resident_authorization,
                resident_raster,
            };
            let publication = super::publish::Publication::Zone {
                zone_name: zone_name.to_string(),
                content,
                merge_key,
                expires_at_wall_us: held_expires_at,
                content_classification,
                breakpoints,
                held: false,
                answer_window: true,
            };
            self.schedule_lock_held_notification(
                held_now_us,
                publisher,
                publication,
                publication_id,
            );
            return Ok((held_now_us, held_expires_at));
        }

        let publication_id = publication_id.unwrap_or_default();
        let waiting_before: Vec<_> = self
            .notification_waits
            .keys()
            .filter_map(|id| {
                self.zone_registry
                    .active_for_zone(zone_name)
                    .iter()
                    .any(|r| r.publication_id == *id)
                    .then_some(*id)
            })
            .collect();
        let label = self.session_labels.get(publisher_namespace);
        let record = ZonePublishRecord {
            publication_id,
            answer_window: false,
            zone_name: zone_name.to_string(),
            publisher_namespace: publisher_namespace.to_string(),
            content,
            published_at_wall_us: now_us,
            merge_key: merge_key.clone(),
            expires_at_wall_us: effective_expires_at,
            content_classification,
            breakpoints,
            lease_id,
            publication_origin: publication_origin.filter(|_| lease_id.is_none()),
            resident_raster,
            caption: label.map(|label| label.caption.clone()),
            window_token: label.and_then(|label| label.window_token.clone()),
            display: None,
        };
        let mut record = record;

        let publishes = self.zone_registry.active_for_zone(zone_name);
        let replacement = notification.then_some(()).and_then(|()| {
            merge_key.as_ref().and_then(|key| {
                publishes.iter().position(|old| {
                    old.publisher_namespace == publisher_namespace
                        && matches!(&old.content, ZoneContent::Notification(_))
                        && old.merge_key.as_ref() == Some(key)
                })
            })
        });
        let replaced_id = replacement.map(|index| publishes[index].publication_id);
        // A question is placed once, when presented; a same-key replacement
        // keeps the display its card already has.
        let reply_holding_expiry = self.overlay.notification_reply_holding_expiry();
        let session_locked = self.session_locked();
        record.display = match replacement {
            Some(index) => publishes[index].display.clone(),
            None if zone_name == "notification-area"
                && is_unanswered_question(
                    &record,
                    &self.overlay.notification_choices,
                    now_us,
                    reply_holding_expiry,
                    session_locked,
                ) =>
            {
                self.overlay
                    .question_placer
                    .as_ref()
                    .and_then(|placer| placer.place())
            }
            None => None,
        };
        if let AdmissionTiming::AfterMeasurement { ttl_us, measure } = timing {
            measure(
                self,
                &record.content,
                record.merge_key.as_deref(),
                record.display.as_deref(),
            );
            // Measurement holds the scene lock. Start the presentation
            // lifetime only after shaping so it can reach a renderer.
            record.published_at_wall_us = self.clock.now_us();
            record.expires_at_wall_us =
                ttl_us.map(|ttl| record.published_at_wall_us.saturating_add(ttl));
        }
        record.answer_window = answer_window && record.expires_at_wall_us.is_some();
        let now_us = record.published_at_wall_us;
        let expires_at = record.expires_at_wall_us;
        let mut new_records = Vec::new();
        let mut slot = self
            .zone_registry
            .active_publishes
            .entry(zone_name.to_string());
        let publishes = match &mut slot {
            Entry::Occupied(entry) => entry.get_mut(),
            Entry::Vacant(_) => &mut new_records,
        };
        let mut trimmed = Vec::new();
        if let Some(index) = replacement {
            // Keep the visual slot, but never transfer the old activation or
            // chosen-feedback identity. This also works at publisher capacity.
            publishes[index] = record;
        } else if notification
            && merge_key.is_some()
            && let ContentionPolicy::MergeByKey { max_keys } = contention_policy
        {
            // Generic MergeByKey matches raw keys (and also serves widgets).
            // Notification keys are scoped to their authenticated publisher.
            if max_keys > 0 && publishes.len() >= max_keys as usize {
                publishes.remove(0);
            }
            publishes.push(record);
        } else {
            let choices = &self.overlay.notification_choices;
            trimmed = apply_contention(
                publishes,
                record,
                contention_policy,
                max_publishers,
                |max| ValidationError::ZoneMaxPublishersReached {
                    zone: zone_name.to_string(),
                    max,
                },
                // A full notification stack spares unanswered questions.
                |r| {
                    is_unanswered_question(r, choices, now_us, reply_holding_expiry, session_locked)
                },
            )?;
        }

        if let Entry::Vacant(entry) = slot {
            entry.insert(new_records);
        }

        if let Some(wait) = self.notification_waits.get_mut(&publication_id) {
            wait.materialized = true;
        }
        for id in waiting_before
            .into_iter()
            .chain(std::iter::once(publication_id))
        {
            if !self
                .zone_registry
                .active_for_zone(zone_name)
                .iter()
                .any(|r| r.publication_id == id)
            {
                let reason = if replaced_id == Some(id) {
                    super::NotificationGone::Replaced
                } else {
                    super::NotificationGone::Displaced
                };
                self.finish_notification_wait(id, super::NotificationOutcome::Gone(reason));
            }
        }
        for victim in trimmed {
            self.queue_displaced_receipt(victim, now_us);
        }
        if notification && let Some(key) = merge_key.as_deref() {
            self.cancel_scheduled_notification_key(
                zone_name,
                publisher_namespace,
                key,
                super::NotificationGone::Replaced,
            );
        }
        self.prune_publication_orphans();
        self.version += 1;
        Ok((now_us, expires_at))
    }

    /// Resolve the "best" lease state for a given namespace.
    ///
    /// Selection priority:
    ///
    /// 1. `Active` — if any Active lease exists, return it immediately.
    /// 2. First non-terminal lease — for accurate error reporting when no
    ///    Active lease exists but the agent is still in-flight (e.g. Orphaned,
    ///    Suspended).
    /// 3. First terminal lease — for accurate error reporting when all leases
    ///    are terminal.
    /// 4. `None` — the namespace has never held a lease.
    ///
    /// This helper is the canonical source of namespace→lease-state resolution
    /// used by all lease-enforcing zone publish paths.
    fn resolve_lease_state_for_namespace(&self, publisher_namespace: &str) -> Option<LeaseState> {
        let all_leases_for_ns: Vec<_> = self
            .leases
            .values()
            .filter(|l| l.namespace == publisher_namespace)
            .map(|l| l.state)
            .collect();

        if all_leases_for_ns.is_empty() {
            None
        } else {
            // Prefer Active; fall back to the first non-terminal; otherwise use first terminal.
            all_leases_for_ns
                .iter()
                .copied()
                .find(|&s| s == LeaseState::Active)
                .or_else(|| all_leases_for_ns.iter().copied().find(|s| !s.is_terminal()))
                .or_else(|| all_leases_for_ns.first().copied())
        }
    }

    /// Publish content to a zone under `lease_id`, enforcing its state.
    ///
    /// Zone Publish Requires Active Lease:
    ///
    /// - ACTIVE lease → accepted, recorded under `lease_id`.
    /// - ORPHANED lease → rejected with `ZonePublishLeaseOrphaned`; existing
    ///   content remains visible with stale badge.
    /// - SUSPENDED lease → rejected with `ZonePublishSafeModeActive`.
    /// - Terminal lease → `ZonePublishLeaseNotActive`.
    /// - Unknown lease, or one held by another namespace →
    ///   `ZonePublishLeaseNotFound`.
    ///
    /// `ttl_us` is the caller-supplied content time-to-live (microseconds). When
    /// `Some`, it is converted here into an absolute `expires_at_wall_us`
    /// (`clock.now_us() + ttl_us`) so the per-frame expiry sweep, which reads
    /// the same `clock`, clears the content at its deadline.
    pub fn publish_to_zone_with_lease(
        &mut self,
        zone_name: &str,
        content: ZoneContent,
        publisher_namespace: &str,
        lease_id: SceneId,
        merge_key: Option<String>,
        ttl_us: Option<u64>,
    ) -> Result<(), ValidationError> {
        self.check_zone_publish_lease(publisher_namespace, lease_id)?;
        let expires_at_wall_us = ttl_us.map(|t| self.clock.now_us().saturating_add(t));
        self.publish_to_zone_for_lease(
            zone_name,
            content,
            publisher_namespace,
            merge_key,
            expires_at_wall_us,
            None,
            Vec::new(),
            Some(lease_id),
        )
    }

    /// Publish under an active, namespace-owned lease using an already resolved
    /// absolute deadline. `None` means held, including notifications; no urgency
    /// default is applied. This touches only publication state, not tile topology.
    pub fn publish_to_zone_until_with_lease(
        &mut self,
        zone_name: &str,
        content: ZoneContent,
        publisher_namespace: &str,
        lease_id: SceneId,
        merge_key: Option<String>,
        expires_at_wall_us: Option<u64>,
    ) -> Result<(), ValidationError> {
        self.check_zone_publish_lease(publisher_namespace, lease_id)?;
        self.publish_to_zone_inner(
            zone_name,
            content,
            publisher_namespace,
            merge_key,
            expires_at_wall_us,
            None,
            Vec::new(),
            Some(lease_id),
            None,
            false,
            None,
            None,
            None,
            false,
        )
    }

    /// Admit an MCP notification under a pre-reserved, runtime-only identity.
    /// `answer_window`: `expiry` is the owner's answer window, not the
    /// agent's ([`ZonePublishRecord::answer_window`]).
    #[allow(clippy::too_many_arguments)]
    pub fn publish_notification_until_with_id(
        &mut self,
        zone: &str,
        content: ZoneContent,
        namespace: &str,
        lease: SceneId,
        key: Option<String>,
        expiry: Option<u64>,
        id: SceneId,
        answer_window: bool,
    ) -> Result<(), ValidationError> {
        self.check_zone_publish_lease(namespace, lease)?;
        self.publish_to_zone_inner(
            zone,
            content,
            namespace,
            key,
            expiry,
            None,
            Vec::new(),
            Some(lease),
            None,
            false,
            Some(id),
            None,
            None,
            answer_window,
        )
    }

    /// Place an immediate MCP publication and measure it before presentation.
    /// Returns the presentation time and optional absolute expiry in wall µs.
    /// `answer_window`: `ttl_us` is the owner's answer window
    /// ([`ZonePublishRecord::answer_window`]).
    #[allow(clippy::too_many_arguments)]
    pub fn publish_to_zone_with_measurement<'measure>(
        &mut self,
        zone: &str,
        content: ZoneContent,
        namespace: &str,
        lease: SceneId,
        key: Option<String>,
        ttl_us: Option<u64>,
        publication_id: Option<SceneId>,
        answer_window: bool,
        measure: &'measure mut AdmissionMeasure<'measure>,
    ) -> Result<(u64, Option<u64>), ValidationError> {
        self.check_zone_publish_lease(namespace, lease)?;
        self.publish_to_zone_with_timing(
            zone,
            content,
            namespace,
            key,
            None,
            Vec::new(),
            Some(lease),
            None,
            publication_id,
            None,
            None,
            answer_window,
            AdmissionTiming::AfterMeasurement { ttl_us, measure },
        )
    }

    pub(crate) fn check_zone_publish_lease(
        &self,
        publisher_namespace: &str,
        lease_id: SceneId,
    ) -> Result<(), ValidationError> {
        let state = self
            .leases
            .get(&lease_id)
            .filter(|l| l.namespace == publisher_namespace)
            .map(|l| l.state)
            .ok_or_else(|| ValidationError::ZonePublishLeaseNotFound {
                namespace: publisher_namespace.to_string(),
            })?;
        let namespace = publisher_namespace.to_string();
        match state {
            LeaseState::Active => Ok(()),
            LeaseState::Orphaned => Err(ValidationError::ZonePublishLeaseOrphaned { namespace }),
            LeaseState::Suspended => Err(ValidationError::ZonePublishSafeModeActive { namespace }),
            _ => Err(ValidationError::ZonePublishLeaseNotActive {
                namespace,
                state: format!("{state:?}"),
            }),
        }
    }

    /// Publish content to a zone with optional streaming breakpoints (unchecked,
    /// recorded under no lease).
    ///
    /// Breakpoints identify byte offsets in the StreamText where the compositor
    /// pauses progressive reveal.
    #[allow(clippy::too_many_arguments)]
    #[cfg(any(test, feature = "test-support"))]
    pub fn publish_to_zone_with_breakpoints(
        &mut self,
        zone_name: &str,
        content: ZoneContent,
        publisher_namespace: &str,
        merge_key: Option<String>,
        expires_at_wall_us: Option<u64>,
        content_classification: Option<String>,
        breakpoints: Vec<u64>,
    ) -> Result<(), ValidationError> {
        self.publish_to_zone_for_lease(
            zone_name,
            content,
            publisher_namespace,
            merge_key,
            expires_at_wall_us,
            content_classification,
            breakpoints,
            None,
        )
    }

    /// Publish parameter values to a named widget instance.
    ///
    /// This is the scene-level implementation for both gRPC WidgetPublish and the
    /// MCP `hud_publish` tool (widget surfaces). It validates all parameters against the widget
    /// type's schema and applies the contention policy.
    ///
    /// # Capability
    ///
    /// This method does NOT check the `publish_widget:<widget_name>` capability —
    /// that check MUST be performed by the transport layer (gRPC session handler or
    /// MCP server) before calling this method.  The session layer checks capability
    /// strings directly against `session.capabilities` for gRPC, or grants a
    /// `PublishWidget` lease capability for MCP calls.
    ///
    /// # Parameter validation
    ///
    /// - Unknown parameter names → `WidgetUnknownParameter`
    /// - Type mismatch → `WidgetParameterTypeMismatch`
    /// - NaN/infinity (f32) → `WidgetParameterInvalidValue`
    /// - String exceeds max_length → `WidgetParameterInvalidValue`
    /// - Enum value not in allowed_values → `WidgetParameterInvalidValue`
    /// - f32 outside declared inclusive bounds, or color outside finite 0..1
    ///   → `WidgetParameterInvalidValue` (no clamping)
    ///
    /// # Contention
    ///
    /// Follows the widget instance's contention policy (LatestWins, Replace,
    /// Stack, MergeByKey), parallel to zone publishing.
    #[cfg(any(test, feature = "test-support"))]
    pub fn publish_to_widget(
        &mut self,
        widget_name: &str,
        params: std::collections::HashMap<String, crate::types::WidgetParameterValue>,
        publisher_namespace: &str,
        merge_key: Option<String>,
        transition_ms: u32,
        expires_at_wall_us: Option<u64>,
    ) -> Result<bool, ValidationError> {
        self.publish_to_widget_for_lease(
            widget_name,
            params,
            publisher_namespace,
            merge_key,
            transition_ms,
            expires_at_wall_us,
            None,
        )
    }

    /// Publish widget content, recording `lease_id` as the publishing
    /// lease. A terminal lease clears exactly its own publications; `None`
    /// belongs to no lease and survives every reap.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_to_widget_for_lease(
        &mut self,
        widget_name: &str,
        params: std::collections::HashMap<String, crate::types::WidgetParameterValue>,
        publisher_namespace: &str,
        merge_key: Option<String>,
        transition_ms: u32,
        expires_at_wall_us: Option<u64>,
        lease_id: Option<SceneId>,
    ) -> Result<bool, ValidationError> {
        self.publish_to_widget_for_origin(
            widget_name,
            params,
            publisher_namespace,
            merge_key,
            transition_ms,
            expires_at_wall_us,
            lease_id,
            None,
        )
    }

    /// The gRPC preclaim path supplies its stable in-memory session origin.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_to_widget_for_origin(
        &mut self,
        widget_name: &str,
        params: std::collections::HashMap<String, crate::types::WidgetParameterValue>,
        publisher_namespace: &str,
        merge_key: Option<String>,
        transition_ms: u32,
        expires_at_wall_us: Option<u64>,
        lease_id: Option<SceneId>,
        publication_origin: Option<SceneId>,
    ) -> Result<bool, ValidationError> {
        self.check_widget_publish_safe_mode(publisher_namespace)?;
        let instance = self.named_widget_instance(widget_name)?.clone();

        let definition = self
            .widget_registry
            .definitions
            .get(&instance.widget_type_name)
            .ok_or_else(|| ValidationError::WidgetNotFound {
                name: widget_name.to_string(),
            })?
            .clone();

        let record = WidgetPublishRecord {
            ttl_paused_us: 0,
            widget_name: widget_name.to_string(),
            publisher_namespace: publisher_namespace.to_string(),
            params: Self::validate_widget_params_for_definition(widget_name, &definition, &params)?,
            published_at_wall_us: self.now_wall_us(),
            merge_key,
            expires_at_wall_us,
            transition_ms,
            lease_id,
            publication_origin: publication_origin.filter(|_| lease_id.is_none()),
        };
        self.commit_widget_publication(instance, &definition, record)
    }

    pub(crate) fn check_widget_publish_safe_mode(
        &self,
        publisher_namespace: &str,
    ) -> Result<(), ValidationError> {
        // A suspended lease means the human paused this agent. A caller can
        // also publish without a lease.
        if self.resolve_lease_state_for_namespace(publisher_namespace)
            == Some(LeaseState::Suspended)
        {
            return Err(ValidationError::ZonePublishSafeModeActive {
                namespace: publisher_namespace.to_string(),
            });
        }
        Ok(())
    }

    pub(crate) fn commit_widget_publication(
        &mut self,
        mut instance: WidgetInstance,
        definition: &WidgetDefinition,
        mut record: WidgetPublishRecord,
    ) -> Result<bool, ValidationError> {
        let widget_name = &instance.instance_name;
        let contention_policy = instance
            .contention_override
            .unwrap_or(definition.default_contention_policy);
        let max_publishers = definition.max_publishers;

        // Preserve an omitted deadline only within this publication's owner/key.
        // Store it in the record too, so later expiry/clear recomputation cannot
        // replace a running deadline with the relative schema default.
        let previous = self
            .widget_registry
            .active_publishes
            .get(widget_name)
            .and_then(|records| {
                records.iter().rev().find(|r| {
                    r.publisher_namespace == record.publisher_namespace
                        && r.merge_key == record.merge_key
                        && r.lease_id == record.lease_id
                        && r.publication_origin == record.publication_origin
                })
            });
        // Partial updates belong to this publication, not the shared instance.
        // Keep ordinary model fields in the record so occupancy and cleanup can
        // restore them. Deadlines retain their separate snapshot rules below.
        if contention_policy != ContentionPolicy::Replace
            && let Some(previous) = previous
        {
            for decl in &definition.parameter_schema {
                if decl.audience != crate::WidgetParamAudience::Model
                    || decl.param_type == WidgetParamType::Deadline
                {
                    continue;
                }
                if let Some(value) = previous.params.get(&decl.name) {
                    record
                        .params
                        .entry(decl.name.clone())
                        .or_insert_with(|| value.clone());
                }
            }
        }
        for decl in &definition.parameter_schema {
            if decl.param_type != WidgetParamType::Deadline
                || decl.audience != crate::WidgetParamAudience::Model
            {
                continue;
            }
            if let Some(WidgetParameterValue::Deadline(d)) = record.params.get_mut(&decl.name) {
                d.snapshot(record.published_at_wall_us);
            } else if let Some(WidgetParameterValue::Deadline(d)) =
                previous.and_then(|r| r.params.get(&decl.name))
            {
                record
                    .params
                    .insert(decl.name.clone(), WidgetParameterValue::Deadline(d.clone()));
            } else if let WidgetParameterValue::Deadline(mut d) = decl.default_value.clone() {
                d.counts_up = decl.deadline_counts_up();
                d.snapshot(record.published_at_wall_us);
                record
                    .params
                    .insert(decl.name.clone(), WidgetParameterValue::Deadline(d));
            }
        }

        let mut new_records = Vec::new();
        let mut slot = self
            .widget_registry
            .active_publishes
            .entry(widget_name.clone());
        let publishes = match &mut slot {
            Entry::Occupied(entry) => entry.get_mut(),
            Entry::Vacant(_) => &mut new_records,
        };

        let validated_params = record.params.clone();
        apply_contention(
            publishes,
            record,
            contention_policy,
            max_publishers,
            |max| ValidationError::WidgetMaxPublishersReached {
                widget: widget_name.clone(),
                max,
            },
            |_| false,
        )?;

        if let Entry::Vacant(entry) = slot {
            entry.insert(new_records);
        }

        instance.current_params.extend(validated_params);
        if let Some(current) = self.widget_registry.instances.get_mut(widget_name) {
            *current = instance;
        } else {
            self.widget_registry.register_instance(instance);
        }
        self.prune_publication_orphans();
        self.version += 1;
        // Return true for durable, false for ephemeral (caller decides whether to send ack)
        Ok(!definition.ephemeral)
    }

    /// Set a widget instance parameter from runtime-local behavior (non-agent publication).
    ///
    /// This updates `instance.current_params` directly after schema/type/constraint
    /// validation. No publication record is created and contention policy is not
    /// consulted. Intended for local runtime UI state such as hover/tooltip reveals.
    pub fn set_widget_param_local(
        &mut self,
        widget_name: &str,
        param_name: &str,
        value: crate::types::WidgetParameterValue,
    ) -> Result<(), ValidationError> {
        let instance = self
            .widget_registry
            .instances
            .get(widget_name)
            .ok_or_else(|| ValidationError::WidgetNotFound {
                name: widget_name.to_string(),
            })?
            .clone();

        let definition = self
            .widget_registry
            .definitions
            .get(&instance.widget_type_name)
            .ok_or_else(|| ValidationError::WidgetNotFound {
                name: widget_name.to_string(),
            })?
            .clone();

        let decl = definition
            .parameter_schema
            .iter()
            .find(|d| d.name == param_name)
            .ok_or_else(|| ValidationError::WidgetUnknownParameter {
                widget: widget_name.to_string(),
                param: param_name.to_string(),
            })?;

        let mut validated =
            Self::validate_widget_param_value(widget_name, param_name, decl, &value)?;
        if let WidgetParameterValue::Deadline(d) = &mut validated {
            d.snapshot(self.now_wall_us());
        }

        if let Some(inst) = self.widget_registry.instances.get_mut(widget_name) {
            inst.current_params
                .insert(param_name.to_string(), validated);
            self.prune_publication_orphans();
            self.version += 1;
            return Ok(());
        }

        Err(ValidationError::WidgetNotFound {
            name: widget_name.to_string(),
        })
    }

    /// Validate without effects, so transports can reject before renewing a lease.
    pub fn validate_widget_params(
        &self,
        widget_name: &str,
        params: &std::collections::HashMap<String, WidgetParameterValue>,
    ) -> Result<std::collections::HashMap<String, WidgetParameterValue>, ValidationError> {
        let instance = self.named_widget_instance(widget_name)?;
        let definition = self
            .widget_registry
            .definitions
            .get(&instance.widget_type_name)
            .ok_or_else(|| ValidationError::WidgetNotFound {
                name: widget_name.to_string(),
            })?;
        Self::validate_widget_params_for_definition(widget_name, definition, params)
    }

    fn named_widget_instance(&self, name: &str) -> Result<&WidgetInstance, ValidationError> {
        self.widget_registry
            .instances
            .get(name)
            .filter(|_| !self.is_dock_widget(name))
            .ok_or_else(|| ValidationError::WidgetNotFound { name: name.into() })
    }

    pub(crate) fn validate_widget_params_for_definition(
        widget_name: &str,
        definition: &WidgetDefinition,
        params: &HashMap<String, WidgetParameterValue>,
    ) -> Result<HashMap<String, WidgetParameterValue>, ValidationError> {
        params
            .iter()
            .map(|(name, value)| {
                let decl = definition
                    .parameter_schema
                    .iter()
                    .find(|d| d.name == *name)
                    .ok_or_else(|| ValidationError::WidgetUnknownParameter {
                        widget: widget_name.to_string(),
                        param: name.clone(),
                    })?;
                Ok((name.clone(), {
                    Self::validate_widget_param_audience(widget_name, decl)?;
                    Self::validate_widget_param_value(widget_name, name, decl, value)?
                }))
            })
            .collect()
    }

    /// Clear all active publishes for a zone (regardless of publisher).
    ///
    /// This removes ALL publications from the zone. For per-publisher clearing,
    /// use [`clear_zone_for_publisher`](Self::clear_zone_for_publisher).
    pub fn clear_zone(&mut self, zone_name: &str) -> Result<(), ValidationError> {
        if !self.zone_registry.zones.contains_key(zone_name) {
            return Err(ValidationError::ZoneNotFound {
                name: zone_name.to_string(),
            });
        }
        self.zone_registry.active_publishes.remove(zone_name);
        self.prune_publication_orphans();
        self.version += 1;
        Ok(())
    }

    /// Expire every publication `publisher_namespace` holds on `zone` `ttl_us`
    /// from now (`None` = until cleared). Its not-yet-presented scheduled
    /// publishes take the same ttl counted from presentation. Returns whether
    /// it held any.
    pub fn hold_zone_publications(
        &mut self,
        zone: &str,
        publisher_namespace: &str,
        ttl_us: Option<u64>,
    ) -> bool {
        let expires_at_wall_us = ttl_us.map(|t| self.clock.now_us().saturating_add(t));
        let mut held = self.hold_scheduled_zone_publishes(zone, publisher_namespace, ttl_us);
        let choices = &self.overlay.notification_choices;
        for r in self
            .zone_registry
            .active_publishes
            .get_mut(zone)
            .into_iter()
            .flatten()
            .filter(|r| r.publisher_namespace == publisher_namespace)
        {
            if choices.contains_key(&r.publication_id) {
                continue;
            }
            r.expires_at_wall_us = expires_at_wall_us;
            r.answer_window = false;
            held = true;
        }
        if held {
            self.prune_publication_orphans();
            self.version += 1;
        }
        held
    }

    /// Widget counterpart of [`Self::hold_zone_publications`].
    pub fn hold_widget_publications(
        &mut self,
        widget: &str,
        publisher_namespace: &str,
        expires_at_wall_us: Option<u64>,
    ) -> bool {
        if self.is_dock_widget(widget) {
            return false;
        }
        self.hold_widget_publications_inner(widget, publisher_namespace, expires_at_wall_us)
    }

    pub(crate) fn hold_widget_publications_inner(
        &mut self,
        widget: &str,
        publisher_namespace: &str,
        expires_at_wall_us: Option<u64>,
    ) -> bool {
        let ttl_us = expires_at_wall_us.map(|at| at.saturating_sub(self.now_wall_us()));
        let mut held = self.hold_scheduled_widget_publishes(widget, publisher_namespace, ttl_us);
        for r in self
            .widget_registry
            .active_publishes
            .get_mut(widget)
            .into_iter()
            .flatten()
            .filter(|r| r.publisher_namespace == publisher_namespace)
        {
            r.expires_at_wall_us = expires_at_wall_us;
            held = true;
        }
        if held {
            self.prune_publication_orphans();
            self.version += 1;
        }
        held
    }

    /// Clear all active publishes for a zone made by a specific publisher.
    ///
    /// "ClearZone clears all publications by the agent in the specified zone."
    /// If no publications exist for the publisher, this is a no-op (but still succeeds).
    /// Pending scheduled publishes are untouched (a batch `ClearZone` followed by
    /// a later batch's publish is the replace pattern); the verbs use
    /// [`Self::clear_zone_and_cancel_pending`].
    pub fn clear_zone_for_publisher(
        &mut self,
        zone_name: &str,
        publisher_namespace: &str,
    ) -> Result<(), ValidationError> {
        if !self.zone_registry.zones.contains_key(zone_name) {
            return Err(ValidationError::ZoneNotFound {
                name: zone_name.to_string(),
            });
        }
        if let Some(publishes) = self.zone_registry.active_publishes.get_mut(zone_name) {
            let before = publishes.len();
            publishes.retain(|r| r.publisher_namespace != publisher_namespace);
            if publishes.len() != before {
                self.prune_publication_orphans();
                self.version += 1;
            }
        }
        Ok(())
    }

    /// The `hud_clear` / `Clear` verb: [`Self::clear_zone_for_publisher`] plus
    /// cancelling the publisher's not-yet-presented publishes to the zone.
    pub fn clear_zone_and_cancel_pending(
        &mut self,
        zone_name: &str,
        publisher_namespace: &str,
    ) -> Result<(), ValidationError> {
        self.clear_zone_for_publisher(zone_name, publisher_namespace)?;
        self.cancel_scheduled_zone_publishes(zone_name, publisher_namespace);
        Ok(())
    }

    /// Clear only this publisher's exact notification routing key, including
    /// delayed publishes. Accepted input remains authoritative until ACK.
    pub fn clear_notification_key(
        &mut self,
        zone_name: &str,
        publisher_namespace: &str,
        key: &str,
    ) -> Result<(), ValidationError> {
        Self::validate_notification_key(Some(key))?;
        if key.is_empty() {
            return self.clear_zone_and_cancel_pending(zone_name, publisher_namespace);
        }
        let zone = self.zone_registry.get_by_name(zone_name).ok_or_else(|| {
            ValidationError::ZoneNotFound {
                name: zone_name.into(),
            }
        })?;
        if !zone
            .accepted_media_types
            .contains(&ZoneMediaType::ShortTextWithIcon)
        {
            return Err(ValidationError::InvalidField {
                field: "key".into(),
                reason: "keyed clear requires a notification zone".into(),
            });
        }
        let mut removed = false;
        if let Some(records) = self.zone_registry.active_publishes.get_mut(zone_name) {
            let before = records.len();
            records.retain(|record| {
                !(record.publisher_namespace == publisher_namespace
                    && matches!(&record.content, ZoneContent::Notification(_))
                    && record.merge_key.as_deref() == Some(key))
            });
            removed = records.len() != before;
            if records.is_empty() {
                self.zone_registry.active_publishes.remove(zone_name);
            }
        }
        self.cancel_scheduled_notification_key(
            zone_name,
            publisher_namespace,
            key,
            super::NotificationGone::Cleared,
        );
        self.prune_publication_orphans();
        if removed {
            self.version += 1;
        }
        Ok(())
    }

    /// Dismiss a single notification by its publication key.
    ///
    /// Removes the publication identified by `(zone_name, publication_id,
    /// publisher_namespace)` from `zone_registry.active_publishes`.  This is the
    /// primitive used by the zone interaction layer when the user clicks or
    /// activates a notification's dismiss (×) button.
    ///
    /// Returns `true` if a matching publication was found and removed, `false` if
    /// the zone does not exist or no matching publication was found.
    ///
    /// # Local feedback
    ///
    /// ("local feedback first"), this method immediately removes
    /// matching hit regions from `zone_hit_regions` so that the stale dismiss
    /// affordance is gone before the next rendered frame.  Empty zone entries
    /// are pruned from `active_publishes` for consistency with other cleanup
    /// helpers.
    pub fn dismiss_notification(
        &mut self,
        zone_name: &str,
        publication_id: SceneId,
        publisher_namespace: &str,
    ) -> bool {
        let publishes = match self.zone_registry.active_publishes.get_mut(zone_name) {
            Some(v) => v,
            None => return false,
        };
        let before = publishes.len();
        publishes.retain(|r| {
            !(r.publication_id == publication_id && r.publisher_namespace == publisher_namespace)
        });
        let removed = publishes.len() < before;
        if removed {
            // Prune empty zone entry (consistent with other cleanup helpers).
            if publishes.is_empty() {
                self.zone_registry.active_publishes.remove(zone_name);
            }
            // Remove stale hit regions for this publication immediately so
            // pointer/keyboard events can no longer land on them this frame.
            // Their hover/press feedback goes with them.
            let overlay = &mut self.overlay;
            overlay.zone_hit_regions.retain(|r| {
                let stale = r.zone_name == zone_name
                    && r.publication_id == publication_id
                    && r.publisher_namespace == publisher_namespace;
                if stale {
                    overlay.chrome_states.remove(&r.interaction_id);
                }
                !stale
            });
            self.prune_publication_orphans();
            self.version += 1;
        }
        removed
    }

    /// Resolve a region's index only within its exact publication and publisher.
    pub fn notification_action(&self, region: &ZoneHitRegion) -> Option<&NotificationAction> {
        let ZoneInteractionKind::Action { index } = region.kind else {
            return None;
        };
        self.zone_registry
            .active_for_zone(&region.zone_name)
            .iter()
            .find(|r| {
                r.publication_id == region.publication_id
                    && r.publisher_namespace == region.publisher_namespace
            })
            .and_then(|r| match &r.content {
                ZoneContent::Notification(n) => n.actions.get(index),
                _ => None,
            })
    }

    /// Whether `region` is a destructive action, taken only by a completed
    /// hold.
    pub fn notification_needs_hold(&self, region: &ZoneHitRegion) -> bool {
        self.notification_action(region)
            .is_some_and(NotificationAction::is_destructive)
    }

    /// Start holding `region` (a destructive action) with the pointer
    /// (`key` = `None`) or a key. A new press replaces any hold or drain.
    pub fn begin_notification_hold(&mut self, region: ZoneHitRegion, key: Option<String>) {
        self.overlay.notification_hold_drain = None;
        self.overlay.notification_hold = Some(super::NotificationHold {
            region,
            key,
            started_mono_us: self.now_monotonic_us(),
        });
        self.bump_geometry_epoch();
    }

    /// End the hold, if any, without activating it: its fill drains from
    /// where it reached over `drain_ms` (0: at once). Returns whether a hold
    /// ended.
    pub fn cancel_notification_hold(&mut self, hold_ms: u32, drain_ms: u32) -> bool {
        let Some(hold) = self.overlay.notification_hold.take() else {
            return false;
        };
        let now = self.now_monotonic_us();
        let progress = hold_progress(hold.started_mono_us, now, hold_ms);
        self.overlay.notification_hold_drain =
            (drain_ms > 0 && progress > 0.0).then_some(super::NotificationHoldDrain {
                interaction_id: hold.region.interaction_id,
                progress,
                released_mono_us: now,
            });
        self.bump_geometry_epoch();
        true
    }

    /// The hold that has lasted `hold_ms`, removed so it completes once.
    /// The caller activates its region ([`Self::activate_notification`]),
    /// which refuses a control that was replaced, cleared or expired.
    pub fn take_completed_notification_hold(
        &mut self,
        hold_ms: u32,
    ) -> Option<super::NotificationHold> {
        let hold = self.overlay.notification_hold.as_ref()?;
        let due = hold
            .started_mono_us
            .saturating_add(u64::from(hold_ms) * 1_000);
        if self.now_monotonic_us() < due {
            return None;
        }
        self.bump_geometry_epoch();
        self.overlay.notification_hold.take()
    }

    /// Scene monotonic time at which the current hold completes.
    pub fn notification_hold_due_mono_us(&self, hold_ms: u32) -> Option<u64> {
        self.overlay.notification_hold.as_ref().map(|hold| {
            hold.started_mono_us
                .saturating_add(u64::from(hold_ms) * 1_000)
        })
    }

    /// The live record behind `region`. `pressed` (the press in progress began
    /// on this control) also admits a card that press holds past its deadline.
    fn live_notification_control(
        &self,
        region: &ZoneHitRegion,
        pressed: bool,
    ) -> Option<&ZonePublishRecord> {
        if !self
            .overlay
            .zone_hit_regions
            .iter()
            .any(|live| live == region)
        {
            return None;
        }
        if self
            .overlay
            .notification_choices
            .contains_key(&region.publication_id)
        {
            return None;
        }
        let now = self.now_wall_us();
        self.zone_registry
            .active_for_zone(&region.zone_name)
            .iter()
            .find(|record| {
                record.publication_id == region.publication_id
                    && record.publisher_namespace == region.publisher_namespace
                    && (self
                        .zone_publication_expiry(record)
                        .is_none_or(|expiry| expiry > now)
                        || pressed && self.notification_press_holds(record))
            })
    }

    /// Activate one exact, visible and unexpired notification control by
    /// keyboard (answer chord digit or Enter). The FIFO remains the
    /// authoritative answer; its readiness callback must run after unlocking.
    pub fn activate_notification(
        &mut self,
        region: &ZoneHitRegion,
        exit_ms: u32,
    ) -> Option<super::NotificationActivation> {
        self.activate_notification_from(region, exit_ms, false)
    }

    /// [`Self::activate_notification`] by the pointer press in progress: its
    /// release on the control, or its completed destructive hold. Only this
    /// path is the press's own activation, so only it can answer a card the
    /// press holds past its deadline.
    pub fn activate_pressed_notification(
        &mut self,
        region: &ZoneHitRegion,
        exit_ms: u32,
    ) -> Option<super::NotificationActivation> {
        self.activate_notification_from(region, exit_ms, true)
    }

    fn activate_notification_from(
        &mut self,
        region: &ZoneHitRegion,
        exit_ms: u32,
        from_press: bool,
    ) -> Option<super::NotificationActivation> {
        self.prune_notification_feedback();
        let key = region.publication_id;
        // Past its deadline, a card held by a press takes only that press's
        // own activation of its own control.
        let pressed = from_press
            && self
                .overlay
                .notification_press
                .as_ref()
                .is_some_and(|press| press.region.interaction_id == region.interaction_id);
        let record = self.live_notification_control(region, pressed)?;
        let ZoneContent::Notification(payload) = &record.content else {
            return None;
        };
        let kind = match &region.kind {
            ZoneInteractionKind::GoTo => {
                let token = record.window_token.clone()?;
                let mono = self.now_monotonic_us();
                let state = self.overlay.notification_go_to.get_mut(&key)?;
                if !state.available
                    || state
                        .attempted_at_mono_us
                        .is_some_and(|last| mono.saturating_sub(last) < 2_000_000)
                {
                    return None;
                }
                state.attempted_at_mono_us = Some(mono);
                if state.cue.take().is_some() {
                    self.bump_geometry_epoch();
                }
                return Some(super::NotificationActivation::GoTo {
                    publication_id: key,
                    token,
                    attempted_at_mono_us: mono,
                    bounds: region.bounds,
                });
            }
            ZoneInteractionKind::Dismiss => super::PendingActionKind::Dismiss,
            ZoneInteractionKind::Action { index } => {
                let action = payload.actions.get(*index)?;
                action.validate().ok()?;
                if action.reply.is_some() {
                    if self
                        .overlay
                        .notification_reply
                        .as_ref()
                        .is_none_or(|reply| reply.publication_id != key)
                        && !self.set_notification_reply_view_from(
                            Some(super::overlay::NotificationReplyView {
                                publication_id: key,
                                action_index: *index,
                                text: String::new(),
                                cursor_byte: 0,
                                selection_anchor: 0,
                                at_capacity: false,
                            }),
                            pressed,
                        )
                    {
                        return None;
                    }
                    return Some(super::NotificationActivation::Reply(region.clone()));
                }
                if let Some(text) = &action.copy {
                    return Some(super::NotificationActivation::Copy {
                        text: text.clone(),
                        publication_id: key,
                        index: *index,
                    });
                }
                if action.url.is_some() {
                    let url = action.encoded_url().ok()?;
                    let mono = self.now_monotonic_us();
                    let stamp = (key, *index);
                    if self
                        .overlay
                        .notification_link_attempts
                        .get(&stamp)
                        .is_some_and(|last| mono.saturating_sub(*last) < 2_000_000)
                    {
                        return None;
                    }
                    self.overlay.notification_link_attempts.insert(stamp, mono);
                    return Some(super::NotificationActivation::OpenUrl {
                        url,
                        publication_id: key,
                        index: *index,
                    });
                }
                super::PendingActionKind::Callback(action.callback_id.clone()?)
            }
            _ => return None,
        };
        let notification_key = record.merge_key.clone().filter(|key| !key.is_empty());
        let wake = self.finish_notification_action(region, notification_key, kind, exit_ms)?;
        Some(super::NotificationActivation::Callback(wake))
    }

    /// Submit the committed text from the exact card's local reply field.
    /// Notify readiness after releasing the scene lock, as with a button answer.
    pub fn submit_notification_reply(
        &mut self,
        region: &ZoneHitRegion,
        text: String,
        exit_ms: u32,
    ) -> Option<RenderWakeNotifier> {
        if text.trim().is_empty()
            || text.len() > crate::types::NOTIFICATION_REPLY_MAX_BYTES
            || text.contains(crate::types::NOTIFICATION_REPLY_LINE_BREAKS)
        {
            return None;
        }
        self.prune_notification_feedback();
        let ZoneInteractionKind::Action { index } = region.kind else {
            return None;
        };
        let record = self.live_notification_control(region, false)?;
        let ZoneContent::Notification(payload) = &record.content else {
            return None;
        };
        let action = payload.actions.get(index)?;
        action.validate().ok()?;
        let callback_id = action.reply.clone()?;
        let notification_key = record.merge_key.clone().filter(|key| !key.is_empty());
        self.finish_notification_action(
            region,
            notification_key,
            super::PendingActionKind::Reply { callback_id, text },
            exit_ms,
        )
    }

    fn finish_notification_action(
        &mut self,
        region: &ZoneHitRegion,
        notification_key: Option<String>,
        kind: super::PendingActionKind,
        exit_ms: u32,
    ) -> Option<RenderWakeNotifier> {
        let key = region.publication_id;
        let now = self.now_wall_us();
        if self
            .overlay
            .notification_reply
            .as_ref()
            .is_some_and(|reply| reply.publication_id == key)
        {
            self.overlay.clear_notification_reply();
        }
        self.finish_notification_wait(key, super::NotificationOutcome::Answered);
        if matches!(region.kind, ZoneInteractionKind::Dismiss) || exit_ms == 0 {
            if !self.dismiss_notification(
                &region.zone_name,
                region.publication_id,
                &region.publisher_namespace,
            ) {
                return None;
            }
        } else {
            // Reuse the existing Stack fade/deadline scheduler. A held answer
            // cannot extend this local, finite exit with hud_hold.
            let record = self
                .zone_registry
                .active_publishes
                .get_mut(&region.zone_name)?
                .iter_mut()
                .find(|r| {
                    r.publication_id == region.publication_id
                        && r.publisher_namespace == region.publisher_namespace
                })?;
            let exit_at = now.saturating_add(u64::from(exit_ms) * 1_000);
            // A card held past its deadline (by its reply field or a press)
            // leaves by the answered exit.
            record.expires_at_wall_us = Some(
                record
                    .expires_at_wall_us
                    .filter(|expiry| *expiry > now)
                    .map_or(exit_at, |expiry| expiry.min(exit_at)),
            );
            self.overlay
                .notification_choices
                .insert(key, region.interaction_id.clone());
            self.focus_notification(None);
            self.overlay.zone_hit_regions.retain(|r| {
                !(r.zone_name == region.zone_name
                    && r.publication_id == region.publication_id
                    && r.publisher_namespace == region.publisher_namespace)
            });
            self.overlay.chrome_states.insert(
                region.interaction_id.clone(),
                ChromeLocalState {
                    pressed: true,
                    ..Default::default()
                },
            );
            self.prune_notification_feedback();
            self.version += 1;
        }
        self.overlay.notification_owner_activated = Some(region.publication_id);
        Some(self.push_pending_action(super::PendingAction {
            publication_id: Some(region.publication_id),
            publisher_namespace: region.publisher_namespace.clone(),
            zone_name: region.zone_name.clone(),
            kind,
            key: notification_key,
        }))
    }

    /// Drop ephemeral feedback whenever its exact publication is gone, hidden or
    /// expired. Called by lifetime mutation owners and before input geometry.
    pub fn prune_notification_feedback(&mut self) {
        let now = self.now_wall_us();
        let hidden = self.owner_hidden().zones;
        if self
            .overlay
            .notification_reply
            .as_ref()
            .is_some_and(|reply| {
                hidden
                    || !self
                        .zone_registry
                        .active_publishes
                        .values()
                        .flatten()
                        .any(|record| {
                            record.publication_id == reply.publication_id
                                && self
                                    .zone_publication_expiry(record)
                                    .is_none_or(|expiry| expiry > now)
                        })
            })
        {
            self.overlay.clear_notification_reply();
            self.version += 1;
        }
        // Showing publications, including one a reply field or a press holds
        // past its deadline.
        let live_ids: std::collections::HashSet<SceneId> = self
            .zone_registry
            .active_publishes
            .values()
            .flatten()
            .filter(|r| self.publication_live(r, now))
            .map(|r| r.publication_id)
            .collect();
        let live = |zone: &str, id: SceneId, publisher: &str| {
            self.zone_registry.active_for_zone(zone).iter().any(|r| {
                r.publication_id == id
                    && r.publisher_namespace == publisher
                    && self.publication_live(r, now)
            })
        };
        let keys: std::collections::HashSet<_> = self
            .overlay
            .notification_choices
            .keys()
            .filter(|id| {
                self.zone_registry
                    .active_publishes
                    .values()
                    .flatten()
                    .any(|r| {
                        r.publication_id == **id
                            && r.expires_at_wall_us.is_none_or(|expiry| expiry > now)
                    })
            })
            .cloned()
            .collect();
        let valid: std::collections::HashSet<_> = self
            .overlay
            .zone_hit_regions
            .iter()
            .filter(|r| {
                // Native chrome shares this list but has no notification publication.
                !matches!(
                    r.kind,
                    ZoneInteractionKind::Dismiss
                        | ZoneInteractionKind::GoTo
                        | ZoneInteractionKind::ReplyField
                        | ZoneInteractionKind::Action { .. }
                ) || (!hidden && live(&r.zone_name, r.publication_id, &r.publisher_namespace))
            })
            .map(|r| r.interaction_id.clone())
            .collect();
        self.overlay
            .notification_link_attempts
            .retain(|(id, _), _| {
                self.zone_registry
                    .active_publishes
                    .values()
                    .flatten()
                    .any(|r| r.publication_id == *id && live_ids.contains(id))
                    && !keys.contains(id)
            });
        self.overlay.notification_go_to.retain(|id, _| {
            !keys.contains(id)
                && self
                    .zone_registry
                    .active_publishes
                    .values()
                    .flatten()
                    .any(|record| record.publication_id == *id && live_ids.contains(id))
        });
        self.overlay
            .notification_choices
            .retain(|key, _| keys.contains(key));
        self.overlay
            .zone_hit_regions
            .retain(|r| valid.contains(&r.interaction_id));
        self.overlay.notification_reveal_regions.retain(|region| {
            let id = region.target.publication_id;
            !hidden
                && !keys.contains(&id)
                && self
                    .zone_registry
                    .active_publishes
                    .values()
                    .flatten()
                    .any(|record| record.publication_id == id && live_ids.contains(&id))
        });
        if self.overlay.notification_reveal.is_some_and(|request| {
            !self
                .overlay
                .notification_reveal_regions
                .iter()
                .any(|region| region.target == request.target)
        }) {
            self.overlay.notification_reveal = None;
            self.overlay.notification_reveal_panel = None;
            self.bump_geometry_epoch();
        }
        self.overlay.chrome_states.retain(|id, _| {
            !id.starts_with("zone:")
                || valid.contains(id)
                || self
                    .overlay
                    .notification_choices
                    .values()
                    .any(|chosen| chosen == id)
        });
        if self.overlay.notification_focus.as_ref().is_some_and(|id| {
            !valid.contains(id)
                && !self
                    .overlay
                    .notification_reveal_regions
                    .iter()
                    .any(|region| &region.focus_id == id)
        }) {
            self.focus_notification(None);
        }
        // A held control that was replaced, cleared, expired or hidden ends
        // its hold with no callback.
        if self
            .overlay
            .notification_hold
            .as_ref()
            .is_some_and(|hold| !valid.contains(&hold.region.interaction_id))
        {
            self.overlay.notification_hold = None;
            self.bump_geometry_epoch();
        }
    }

    /// Whether current content or a pending unleased batch still owns this origin.
    pub(crate) fn has_publications_for_origin(&self, origin: SceneId) -> bool {
        self.zone_registry
            .active_publishes
            .values()
            .flatten()
            .any(|r| r.lease_id.is_none() && r.publication_origin == Some(origin))
            || self
                .widget_registry
                .active_publishes
                .values()
                .flatten()
                .any(|r| r.lease_id.is_none() && r.publication_origin == Some(origin))
            || self
                .scheduled_publications
                .iter()
                .any(|s| s.has_origin(origin))
    }

    /// Keep orphan state bounded by the current publications, never request history.
    pub(crate) fn prune_publication_orphans(&mut self) {
        self.prune_notification_waits();
        self.overlay
            .zone_placements
            .retain(|id, _| self.zone_registry.zones.values().any(|z| z.id == *id));
        self.prune_notification_feedback();
        if self.publication_orphans.is_empty() {
            return;
        }
        let empty: Vec<_> = self
            .publication_orphans
            .keys()
            .copied()
            .filter(|origin| !self.has_publications_for_origin(*origin))
            .collect();
        for origin in empty {
            self.publication_orphans.remove(&origin);
        }
    }

    /// Clear only this resident origin's unleased active and scheduled content.
    /// Independently leased content and newer replacement origins survive.
    /// Returns whether retained publications changed.
    pub fn clear_publications_for_origin(&mut self, origin: SceneId) -> bool {
        if !self.has_publications_for_origin(origin) {
            return false;
        }
        let active_waits: Vec<_> = self
            .zone_registry
            .active_publishes
            .values()
            .flatten()
            .filter(|r| r.publication_origin == Some(origin) && r.lease_id.is_none())
            .map(|r| r.publication_id)
            .collect();
        for publishes in self.zone_registry.active_publishes.values_mut() {
            publishes.retain(|r| r.publication_origin != Some(origin) || r.lease_id.is_some());
        }
        self.zone_registry
            .active_publishes
            .retain(|_, v| !v.is_empty());
        let mut touched = Vec::new();
        for (name, publishes) in &mut self.widget_registry.active_publishes {
            let before = publishes.len();
            publishes.retain(|r| r.publication_origin != Some(origin) || r.lease_id.is_some());
            if before != publishes.len() {
                touched.push(name.clone());
            }
        }
        self.widget_registry
            .active_publishes
            .retain(|_, v| !v.is_empty());
        for name in touched {
            self.refresh_widget_current_params(&name);
        }
        let pending_waits: Vec<_> = self
            .scheduled_publications
            .iter()
            .filter(|s| s.has_origin(origin))
            .filter_map(|s| s.notification_publication)
            .collect();
        self.scheduled_publications
            .retain(|s| !s.has_origin(origin));
        for id in active_waits.into_iter().chain(pending_waits) {
            self.finish_notification_wait(
                id,
                super::NotificationOutcome::Gone(super::NotificationGone::Cleared),
            );
        }
        self.publication_orphans.remove(&origin);
        self.prune_notification_waits();
        self.prune_notification_feedback();
        self.version += 1;
        true
    }

    /// Clear active and scheduled publications owned by `lease_id`.
    ///
    /// Called when a lease reaches a terminal state (expired after grace,
    /// revoked). Publications by the same namespace under another lease
    /// (e.g. an operator session's MCP notifications) are untouched.
    pub fn clear_publications_for_lease(&mut self, lease_id: SceneId) {
        let pending_before = self.scheduled_publications.len();
        let pending_waits: Vec<_> = self
            .scheduled_publications
            .iter()
            .filter(|s| s.publisher.lease_id == Some(lease_id))
            .filter_map(|s| s.notification_publication)
            .collect();
        self.scheduled_publications
            .retain(|s| s.publisher.lease_id != Some(lease_id));
        for id in pending_waits {
            self.finish_notification_wait(
                id,
                super::NotificationOutcome::Gone(super::NotificationGone::Cleared),
            );
        }
        let pending_changed = self.scheduled_publications.len() != pending_before;
        let mut zone_changed = false;
        for publishes in self.zone_registry.active_publishes.values_mut() {
            let before = publishes.len();
            publishes.retain(|r| r.lease_id != Some(lease_id));
            zone_changed |= publishes.len() != before;
        }
        self.zone_registry
            .active_publishes
            .retain(|_, v| !v.is_empty());

        let mut touched_widgets = Vec::new();
        for (widget_name, publishes) in self.widget_registry.active_publishes.iter_mut() {
            let before = publishes.len();
            publishes.retain(|r| r.lease_id != Some(lease_id));
            if publishes.len() != before {
                touched_widgets.push(widget_name.clone());
            }
        }
        self.widget_registry
            .active_publishes
            .retain(|_, v| !v.is_empty());
        // Removed zone records can end a materialized question wait and
        // leave stale placement/feedback entries; prune and re-render.
        if pending_changed || zone_changed || !touched_widgets.is_empty() {
            for widget_name in touched_widgets {
                self.refresh_widget_current_params(&widget_name);
            }
            self.prune_publication_orphans();
            self.version += 1;
        }
    }

    /// "ClearWidget clears all publications by the agent in the specified widget."
    /// If no publications exist for the publisher, this is a no-op (but still succeeds).
    /// When all publishers have been cleared the widget reverts to its default params.
    ///
    /// Returns `Err(WidgetNotFound)` if the widget instance is not registered.
    pub fn clear_widget_for_publisher(
        &mut self,
        widget_name: &str,
        publisher_namespace: &str,
    ) -> Result<(), ValidationError> {
        self.named_widget_instance(widget_name)?;
        self.clear_widget_for_publisher_inner(widget_name, publisher_namespace);
        Ok(())
    }

    pub(crate) fn clear_widget_for_publisher_inner(
        &mut self,
        widget_name: &str,
        publisher_namespace: &str,
    ) {
        if self.cancel_scheduled_widget_publishes(widget_name, publisher_namespace) > 0 {
            self.version += 1;
        }
        if let Some(publishes) = self.widget_registry.active_publishes.get_mut(widget_name) {
            let before = publishes.len();
            publishes.retain(|r| r.publisher_namespace != publisher_namespace);
            if publishes.len() != before {
                if publishes.is_empty() {
                    self.widget_registry.active_publishes.remove(widget_name);
                }
                self.refresh_widget_current_params(widget_name);
                self.prune_publication_orphans();
                self.version += 1;
            }
        }
    }

    pub(crate) fn refresh_widget_current_params(&mut self, widget_name: &str) {
        if self
            .widget_registry
            .active_publishes
            .get(widget_name)
            .is_none_or(Vec::is_empty)
            && self
                .dock
                .as_mut()
                .is_some_and(|dock| dock.remove_instance(widget_name))
        {
            self.widget_registry.instances.remove(widget_name);
            self.sync_dock_roster();
            return;
        }
        let tab_id = match self.widget_registry.instances.get(widget_name) {
            Some(instance) => instance.tab_id,
            None => return,
        };
        let effective_params = match self.widget_registry.get_occupancy(widget_name, tab_id) {
            Some(occupancy) => occupancy.effective_params,
            None => return,
        };
        if let Some(instance) = self.widget_registry.instances.get_mut(widget_name) {
            instance.current_params = effective_params;
        }
    }

    /// Map ZoneContent to its ZoneMediaType, if deterministic.
    fn content_media_type(content: &ZoneContent) -> Option<ZoneMediaType> {
        match content {
            ZoneContent::StreamText(_) => Some(ZoneMediaType::StreamText),
            ZoneContent::Notification(_) => Some(ZoneMediaType::ShortTextWithIcon),
            ZoneContent::StatusBar(_) => Some(ZoneMediaType::KeyValuePairs),
            ZoneContent::SolidColor(_) => Some(ZoneMediaType::SolidColor),
            ZoneContent::StaticImage(_) => Some(ZoneMediaType::StaticImage),
        }
    }

    // ─── Zone publication expiry ─────────────────────────────────────────

    /// Remove zone publications whose `expires_at_wall_us` has passed.
    ///
    /// A focused, nonempty reply field defers its exact card's removal.
    ///
    /// Returns the number of expired publications removed.
    ///
    /// Call this once per frame before rendering (Stage 4: Scene Commit).
    pub fn drain_expired_zone_publications(&mut self) -> usize {
        let now_us = self.clock.now_us();
        let mut total_removed = 0usize;
        let expired: Vec<_> = self
            .zone_registry
            .active_publishes
            .values()
            .flatten()
            .filter(|r| !self.publication_live(r, now_us))
            .map(|r| r.publication_id)
            .collect();
        for &id in &expired {
            self.finish_notification_wait(
                id,
                super::NotificationOutcome::Gone(super::NotificationGone::Expired),
            );
        }

        for publishes in self.zone_registry.active_publishes.values_mut() {
            let before = publishes.len();
            publishes.retain(|r| !expired.contains(&r.publication_id));
            total_removed += before - publishes.len();
        }

        // Clean up empty entries and bump version if anything changed.
        if total_removed > 0 {
            self.zone_registry
                .active_publishes
                .retain(|_, v| !v.is_empty());
            self.prune_publication_orphans();
            self.version += 1;
        }

        total_removed
    }

    /// Earliest absolute wall-clock expiry across active zone and widget
    /// publications. The windowed scheduler uses this to arm one exact wake
    /// instead of polling the expiry sweeps every display interval.
    pub fn next_publication_expiry_wall_us(&self) -> Option<u64> {
        let zone_expiry = self
            .zone_registry
            .active_publishes
            .values()
            .flatten()
            .filter_map(|record| self.publication_due_wall_us(record))
            .min();
        let widget_expiry = self
            .widget_registry
            .active_publishes
            .values()
            .flatten()
            .filter(|_| !self.widget_time_paused())
            .filter_map(|record| self.widget_expiry(record))
            .min();
        zone_expiry.into_iter().chain(widget_expiry).min()
    }

    // ─── Widget publication expiry ───────────────────────────────────────

    /// When `record` clears: its own expiry or its widget's auto-clear limit,
    /// whichever comes first. The owner's limit wins over an agent's hold, so
    /// this, not `expires_at_wall_us`, is what agents are told.
    pub fn widget_expiry(&self, record: &WidgetPublishRecord) -> Option<u64> {
        let auto_clear = self
            .widget_registry
            .instances
            .get(&record.widget_name)
            .and_then(|i| i.auto_clear_ms);
        effective_expiry(record, auto_clear).map(|at| {
            at.saturating_add(
                self.overlay
                    .widget_ttls_paused_at_wall_us
                    .map_or(0, |start| self.now_wall_us().saturating_sub(start)),
            )
        })
    }

    /// Move or resize a widget instance (the owner's layout). `false` when
    /// there is no such instance.
    pub fn set_widget_geometry(&mut self, instance_name: &str, geometry: GeometryPolicy) -> bool {
        let Some(instance) = self.widget_registry.instances.get_mut(instance_name) else {
            return false;
        };
        if instance.geometry_override != Some(geometry) {
            instance.geometry_override = Some(geometry);
            self.version += 1;
        }
        true
    }

    /// Set how long a widget's publications stay up (`None`: until the agent
    /// clears them). Applies to what is showing now. `false` when there is no
    /// such instance.
    pub fn set_widget_auto_clear(
        &mut self,
        instance_name: &str,
        auto_clear_ms: Option<u64>,
    ) -> bool {
        if self.is_dock_widget(instance_name) {
            return false;
        }
        let Some(instance) = self.widget_registry.instances.get_mut(instance_name) else {
            return false;
        };
        if instance.auto_clear_ms != auto_clear_ms {
            instance.auto_clear_ms = auto_clear_ms;
            // The next expiry may have moved: the scheduler re-reads it.
            self.version += 1;
        }
        true
    }

    /// Remove widget publications whose `expires_at_wall_us` has passed.
    ///
    /// Mirrors `drain_expired_zone_publications` for the widget registry.
    /// `WidgetPublishRecord` contract: "When present, the runtime MUST clear
    /// this publication at or before this time."
    ///
    /// Returns the number of expired publications removed.
    ///
    /// Call this once per frame before rendering (Stage 4: Scene Commit),
    /// alongside `drain_expired_zone_publications`.
    pub fn drain_expired_widget_publications(&mut self) -> usize {
        if self.widget_time_paused() {
            return 0;
        }
        let now_us = self.clock.now_us();
        let mut total_removed = 0usize;
        let mut touched_widgets = Vec::new();

        let instances = &self.widget_registry.instances;
        for (widget_name, publishes) in self.widget_registry.active_publishes.iter_mut() {
            let before = publishes.len();
            let auto_clear = instances.get(widget_name).and_then(|i| i.auto_clear_ms);
            publishes.retain(|r| effective_expiry(r, auto_clear).is_none_or(|exp| exp > now_us));
            let removed = before - publishes.len();
            if removed > 0 {
                total_removed += removed;
                touched_widgets.push(widget_name.clone());
            }
        }

        // Clean up empty entries and bump version if anything changed.
        if total_removed > 0 {
            self.widget_registry
                .active_publishes
                .retain(|_, v| !v.is_empty());
            for widget_name in touched_widgets {
                self.refresh_widget_current_params(&widget_name);
            }
            self.prune_publication_orphans();
            self.version += 1;
        }

        total_removed
    }
}

/// When `record` clears, given its widget's auto-clear limit.
pub(super) fn effective_expiry(
    record: &WidgetPublishRecord,
    auto_clear_ms: Option<u64>,
) -> Option<u64> {
    let limit = auto_clear_ms.map(|ms| {
        record
            .published_at_wall_us
            .saturating_add(ms.saturating_mul(1000))
            .saturating_add(record.ttl_paused_us)
    });
    match (record.expires_at_wall_us, limit) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Fill fraction of a hold started at `started` after `hold_ms`, at `now`.
pub fn hold_progress(started: u64, now: u64, hold_ms: u32) -> f32 {
    if hold_ms == 0 {
        return 1.0;
    }
    (now.saturating_sub(started) as f32 / (hold_ms as f32 * 1_000.0)).clamp(0.0, 1.0)
}
