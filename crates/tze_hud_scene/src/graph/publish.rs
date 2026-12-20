//! Typed zone and widget publication: what agents send.
//!
//! [`SceneGraph::publish`] dispatches one [`Publication`] to the zone or widget
//! operation. A specified lease must be active. A successful commit gets a
//! sequence number and a presentation ID.

use std::collections::HashMap;

use super::SceneGraph;
use crate::types::{SceneId, WidgetParameterValue, ZoneContent};
use crate::validation::ValidationError;

/// A zone or widget publication.
#[derive(Clone, Debug, PartialEq)]
pub enum Publication {
    Zone {
        zone_name: String,
        content: ZoneContent,
        /// For MergeByKey contention: the key under which content is stored.
        merge_key: Option<String>,
        /// Wall-clock expiry (microseconds since epoch); cleared at or before it.
        expires_at_wall_us: Option<u64>,
        /// Optional opaque content classification tag.
        content_classification: Option<String>,
        /// Byte-offset breakpoints for word-by-word reveal of `StreamText`.
        breakpoints: Vec<u64>,
        /// No expiry at all: a notification skips its urgency-derived default
        /// and stays until cleared. Ignored when `expires_at_wall_us` is set.
        held: bool,
        /// `expires_at_wall_us` is the owner's answer window, not an agent
        /// expiry ([`crate::types::ZonePublishRecord::answer_window`]).
        answer_window: bool,
    },
    Widget {
        widget_name: String,
        params: HashMap<String, WidgetParameterValue>,
        merge_key: Option<String>,
        transition_ms: u32,
        /// Relative lifetime, counted from when the publication applies.
        ttl_us: Option<u64>,
        /// An explicit timestamp takes precedence over `ttl_us`.
        expires_at_wall_us: Option<u64>,
    },
}

impl Publication {
    /// The zone this publishes to, if it is a zone publication.
    pub fn zone_name(&self) -> Option<&str> {
        match self {
            Self::Zone { zone_name, .. } => Some(zone_name),
            Self::Widget { .. } => None,
        }
    }

    /// The widget instance this publishes to, if it is a widget publication.
    pub fn widget_name(&self) -> Option<&str> {
        match self {
            Self::Widget { widget_name, .. } => Some(widget_name),
            Self::Zone { .. } => None,
        }
    }
}

/// Who publishes: the namespace, and either the agent's lease (MCP) or the
/// resident session's publication origin (gRPC, unleased content only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publisher {
    pub namespace: String,
    pub lease_id: Option<SceneId>,
    pub origin: Option<SceneId>,
    /// Current resident pairing for immediate and scheduled verbs; MCP is None.
    pub resident_authorization: Option<crate::config::agents::PairingAuthorization>,
    pub resident_raster: Option<std::sync::Arc<crate::types::ResidentRasterSource>>,
}

impl Publisher {
    /// A publisher with neither lease nor session origin.
    pub fn namespace(namespace: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            lease_id: None,
            origin: None,
            resident_authorization: None,
            resident_raster: None,
        }
    }

    pub(crate) fn with_authorized<T>(&self, commit: impl FnOnce() -> T) -> Option<T> {
        if let Some(source) = &self.resident_raster {
            source.with_authorized(commit)
        } else if let Some(pairing) = &self.resident_authorization {
            pairing.with_live_grants(|_| commit())
        } else {
            Some(commit())
        }
    }
}

impl SceneGraph {
    /// Commit `publication` for `publisher` and return its present acknowledgement ID.
    pub fn publish(
        &mut self,
        publisher: &Publisher,
        publication: &Publication,
    ) -> Result<SceneId, ValidationError> {
        let id = SceneId::new();
        self.publish_with_id(id, publisher, publication, None)?;
        Ok(id)
    }

    pub(crate) fn publish_with_id(
        &mut self,
        id: SceneId,
        publisher: &Publisher,
        publication: &Publication,
        notification_id: Option<SceneId>,
    ) -> Result<(), ValidationError> {
        if let Publication::Zone { content, .. } = publication
            && content.image_resource_id().is_some()
            && publisher.resident_raster.is_none()
        {
            return Err(Self::raster_unavailable());
        }
        publisher
            .with_authorized(|| {
                if let Some(source) = &publisher.resident_raster {
                    self.validate_resident_raster(publication, source)?;
                }
                self.publish_with_id_inner(id, publisher, publication, notification_id)
            })
            .unwrap_or_else(|| Err(Self::resident_unavailable(publisher)))
    }

    pub(crate) fn resident_unavailable(publisher: &Publisher) -> ValidationError {
        if publisher.resident_raster.is_some() {
            Self::raster_unavailable()
        } else {
            ValidationError::InvalidField {
                field: "pairing".into(),
                reason: "pairing was revoked; pair again and reconnect with a fresh SessionInit"
                    .into(),
            }
        }
    }

    fn publish_with_id_inner(
        &mut self,
        id: SceneId,
        publisher: &Publisher,
        publication: &Publication,
        notification_id: Option<SceneId>,
    ) -> Result<(), ValidationError> {
        if let Some(lease_id) = publisher.lease_id {
            self.check_publishing_lease(lease_id)?;
        }
        self.apply_publication(publication, publisher, notification_id)?;
        self.next_sequence_number();
        self.record_present_ack_batch(id);
        Ok(())
    }

    /// Remove only resident rasters whose admitted pairing/grant was revoked.
    /// Run before frame selection and resident contention; generic content keeps
    /// its existing lifetime. Never call while holding a pairing guard.
    pub fn drain_revoked_resident_rasters(&mut self) -> usize {
        let mut removed = 0;
        let mut closed_waits = Vec::new();
        for records in self.zone_registry.active_publishes.values_mut() {
            let before = records.len();
            records.retain(|record| {
                let keep = record
                    .resident_raster
                    .as_ref()
                    .is_none_or(|source| source.is_authorized());
                if !keep {
                    closed_waits.push(record.publication_id);
                }
                keep
            });
            removed += before - records.len();
        }
        let before_sched = self.scheduled_publications.len();
        self.scheduled_publications.retain(|scheduled| {
            let keep = scheduled
                .publisher
                .resident_raster
                .as_ref()
                .is_none_or(|source| source.is_authorized());
            if !keep && let Some(notif_id) = scheduled.notification_publication {
                closed_waits.push(notif_id);
            }
            keep
        });
        removed += before_sched - self.scheduled_publications.len();
        if removed > 0 {
            for id in closed_waits {
                self.finish_notification_wait(
                    id,
                    super::NotificationOutcome::Gone(super::NotificationGone::Cleared),
                );
            }
            self.prune_publication_orphans();
            self.version += 1;
        }
        removed
    }

    /// Uniform rejection for unknown, foreign or unusable resident rasters.
    pub fn raster_unavailable() -> ValidationError {
        ValidationError::InvalidField {
            field: "resource".into(),
            reason:
                "resource is unknown, unauthorized or unusable; upload matching raster bytes first"
                    .into(),
        }
    }

    pub(crate) fn validate_resident_raster_for_zone(
        &self,
        zone_name: &str,
        content: &ZoneContent,
        source: &crate::types::ResidentRasterSource,
    ) -> Result<(), ValidationError> {
        let Some(id) = content.image_resource_id() else {
            return Err(Self::raster_unavailable());
        };
        if id != source.resource_id() {
            return Err(Self::raster_unavailable());
        }
        let zone = self
            .zone_registry
            .get_by_name(zone_name)
            .ok_or_else(Self::raster_unavailable)?;
        if !Self::zone_accepts_content(zone, content) {
            return Err(ValidationError::ZoneMediaTypeMismatch {
                zone: zone_name.to_string(),
            });
        }
        Ok(())
    }

    pub(crate) fn validate_resident_raster(
        &self,
        publication: &Publication,
        source: &crate::types::ResidentRasterSource,
    ) -> Result<(), ValidationError> {
        let Publication::Zone {
            zone_name, content, ..
        } = publication
        else {
            return Err(Self::raster_unavailable());
        };
        self.validate_resident_raster_for_zone(zone_name, content, source)
    }

    /// The lease a publication names must exist and be active.
    fn check_publishing_lease(&self, lease_id: SceneId) -> Result<(), ValidationError> {
        let Some(lease) = self.leases.get(&lease_id) else {
            return Err(ValidationError::LeaseNotFound { id: lease_id });
        };
        if !lease.is_mutations_allowed() {
            return Err(if lease.is_expired(self.now_millis()) {
                ValidationError::LeaseExpired { id: lease_id }
            } else {
                ValidationError::InvalidField {
                    field: "lease_state".into(),
                    reason: format!(
                        "lease {lease_id} is in {:?} state; mutations require Active state",
                        lease.state,
                    ),
                }
            });
        }
        Ok(())
    }

    /// The zone or widget operation itself.
    pub(crate) fn apply_publication(
        &mut self,
        publication: &Publication,
        publisher: &Publisher,
        notification_id: Option<SceneId>,
    ) -> Result<(), ValidationError> {
        let namespace = &publisher.namespace;
        let lease_id = publisher.lease_id;
        let origin = publisher.origin;
        match publication {
            Publication::Zone {
                zone_name,
                content,
                merge_key,
                expires_at_wall_us,
                content_classification,
                breakpoints,
                held,
                answer_window,
            } => {
                let breakpoints = if matches!(content, ZoneContent::StreamText(_)) {
                    breakpoints.clone()
                } else {
                    Vec::new()
                };
                self.publish_to_zone_inner(
                    zone_name,
                    content.clone(),
                    namespace,
                    merge_key.clone(),
                    *expires_at_wall_us,
                    content_classification.clone(),
                    breakpoints,
                    lease_id,
                    origin,
                    !*held,
                    notification_id,
                    publisher.resident_authorization.clone(),
                    publisher.resident_raster.clone(),
                    *answer_window,
                )
            }
            Publication::Widget {
                widget_name,
                params,
                merge_key,
                transition_ms,
                ttl_us,
                expires_at_wall_us,
            } => {
                let expiry = expires_at_wall_us
                    .or_else(|| ttl_us.map(|ttl| self.now_wall_us().saturating_add(ttl)));
                self.publish_to_widget_for_origin(
                    widget_name,
                    params.clone(),
                    namespace,
                    merge_key.clone(),
                    *transition_ms,
                    expiry,
                    lease_id,
                    origin,
                )
                .map(|_| ())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::{make_scene, make_scene_with_clock, scene_with_gauge};
    use super::super::tests::make_subtitle_zone;
    use super::*;
    use crate::types::ContentionPolicy;

    fn subtitle(text: &str) -> Publication {
        Publication::Zone {
            zone_name: "subtitle".into(),
            content: ZoneContent::StreamText(text.into()),
            merge_key: None,
            expires_at_wall_us: None,
            content_classification: None,
            breakpoints: Vec::new(),
            held: false,
            answer_window: false,
        }
    }

    #[test]
    fn publish_commits_only_with_an_active_lease_when_named() {
        let (mut scene, clock) = make_scene_with_clock();
        scene.register_zone(make_subtitle_zone());
        let lease = scene.grant_lease("agent", 60_000);
        let publisher = Publisher {
            lease_id: Some(lease),
            ..Publisher::namespace("agent")
        };
        let sequence = scene.sequence_number;
        let id = scene.publish(&publisher, &subtitle("one")).unwrap();
        assert_eq!(scene.sequence_number, sequence + 1);
        assert_eq!(scene.drain_present_ack_batch_ids(), vec![id]);
        assert_eq!(scene.zone_registry.active_for_zone("subtitle").len(), 1);

        scene.suspend_all_leases(scene.now_millis());
        let due_id =
            scene.schedule_publication(scene.now_wall_us(), publisher.clone(), subtitle("two"));
        let due = scene.apply_due_publications();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, due_id);
        assert!(matches!(
            due[0].result,
            Err(ValidationError::InvalidField { .. })
        ));
        scene.resume_all_leases(scene.now_millis());
        clock.advance(60_001);
        assert_eq!(scene.expire_leases()[0].lease_id, lease);
        assert!(matches!(
            scene.publish(&publisher, &subtitle("three")),
            Err(ValidationError::LeaseExpired { id }) if id == lease
        ));
        let unknown = Publisher {
            lease_id: Some(SceneId::new()),
            ..Publisher::namespace("agent")
        };
        let refused = scene.publish(&unknown, &subtitle("four"));
        assert!(matches!(
            refused,
            Err(ValidationError::LeaseNotFound { .. })
        ));
        assert_eq!(
            scene.sequence_number,
            sequence + 1,
            "refusals commit nothing"
        );
        assert!(scene.drain_present_ack_batch_ids().is_empty());
    }

    #[test]
    fn refused_first_stack_zone_publication_creates_no_entry() {
        let mut scene = make_scene();
        let mut zone = make_subtitle_zone();
        zone.contention_policy = ContentionPolicy::Stack { max_depth: 4 };
        zone.max_publishers = 0;
        scene.register_zone(zone);
        let version = scene.version;

        assert_eq!(
            scene.publish(&Publisher::namespace("agent"), &subtitle("refused")),
            Err(ValidationError::ZoneMaxPublishersReached {
                zone: "subtitle".into(),
                max: 0,
            }),
        );
        assert!(
            !scene
                .zone_registry
                .active_publishes
                .contains_key("subtitle")
        );
        assert_eq!(scene.version, version);
        assert!(scene.drain_present_ack_batch_ids().is_empty());
    }

    #[test]
    fn refused_first_stack_widget_publication_creates_no_entry() {
        let (mut scene, _) = scene_with_gauge(ContentionPolicy::Stack { max_depth: 4 });
        scene
            .widget_registry
            .definitions
            .get_mut("gauge")
            .unwrap()
            .max_publishers = 0;
        let version = scene.version;
        let publication = Publication::Widget {
            widget_name: "gauge".into(),
            params: HashMap::from([("level".into(), WidgetParameterValue::F32(0.5))]),
            merge_key: None,
            transition_ms: 0,
            ttl_us: None,
            expires_at_wall_us: None,
        };

        assert_eq!(
            scene.publish(&Publisher::namespace("agent"), &publication),
            Err(ValidationError::WidgetMaxPublishersReached {
                widget: "gauge".into(),
                max: 0,
            }),
        );
        assert!(!scene.widget_registry.active_publishes.contains_key("gauge"));
        assert_eq!(scene.version, version);
        assert_eq!(
            scene.widget_registry.instances["gauge"].current_params["level"],
            WidgetParameterValue::F32(0.0)
        );
        assert!(scene.drain_present_ack_batch_ids().is_empty());
    }
}
