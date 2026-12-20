//! Decode protobuf inputs into scene types.

use crate::proto;
use tze_hud_scene::*;

// ─── Resource identity ─────────────────────────────────────────────────────

/// Encode a `ResourceId` as a `ResourceIdProto` (32 raw bytes, never hex).
#[cfg(test)]
fn resource_id_to_proto(id: ResourceId) -> proto::ResourceIdProto {
    proto::ResourceIdProto {
        bytes: id.as_bytes().to_vec(),
    }
}

/// Decode a `ResourceIdProto` back to a `ResourceId`.
///
/// Returns `None` if the `bytes` field is not exactly 32 bytes.
#[cfg(any(test, feature = "dev-mode"))]
pub fn proto_to_resource_id(p: &proto::ResourceIdProto) -> Option<ResourceId> {
    ResourceId::from_slice(&p.bytes)
}

// ─── Colors ───────────────────────────────────────────────────────────────────

/// Convert a protobuf Rgba to a scene Rgba.
pub fn proto_rgba_to_scene(c: &proto::Rgba) -> Rgba {
    Rgba::new(c.r, c.g, c.b, c.a)
}

// ─── Zone conversions ─────────────────────────────────────────────────────────

fn proto_block_tone_to_scene(raw: i32, field: &str) -> Result<BlockTone, String> {
    match proto::BlockToneProto::try_from(raw) {
        Ok(
            proto::BlockToneProto::BlockToneUnspecified | proto::BlockToneProto::BlockToneNeutral,
        ) => Ok(BlockTone::Neutral),
        Ok(proto::BlockToneProto::BlockToneMuted) => Ok(BlockTone::Muted),
        Ok(proto::BlockToneProto::BlockTonePrimary) => Ok(BlockTone::Primary),
        Ok(proto::BlockToneProto::BlockToneOk) => Ok(BlockTone::Ok),
        Ok(proto::BlockToneProto::BlockToneWarn) => Ok(BlockTone::Warn),
        Ok(proto::BlockToneProto::BlockToneError) => Ok(BlockTone::Error),
        Err(_) => Err(format!(
            "{field} must be a valid block tone (neutral|muted|primary|ok|warn|error)"
        )),
    }
}

fn proto_annotation_to_scene(
    a: &proto::ImageAnnotationProto,
    idx: usize,
) -> Result<ImageAnnotation, String> {
    use proto::image_annotation_proto::Shape;
    let tone = proto_block_tone_to_scene(a.tone, &format!("annotations[{idx}].tone"))?;
    let label = a.label.clone();
    match a.shape.as_ref() {
        Some(Shape::Box(b)) => Ok(ImageAnnotation::Box {
            rect: [b.x, b.y, b.w, b.h],
            label,
            tone,
        }),
        Some(Shape::Ring(r)) => Ok(ImageAnnotation::Ring {
            point: [r.x, r.y],
            r: r.r,
            label,
            tone,
        }),
        Some(Shape::Spot(s)) => Ok(ImageAnnotation::Spot {
            point: [s.x, s.y],
            label,
            tone,
        }),
        Some(Shape::Arrow(ar)) => Ok(ImageAnnotation::Arrow {
            from: [ar.x1, ar.y1],
            to: [ar.x2, ar.y2],
            label,
            tone,
        }),
        None => Err(format!(
            "annotations[{idx}] needs a shape (box|ring|spot|arrow)"
        )),
    }
}

fn proto_block_to_scene(b: &proto::CardBlockProto, idx: usize) -> Result<CardBlock, String> {
    use proto::card_block_proto::Block;
    match b.block.as_ref() {
        Some(Block::Text(t)) => {
            let max_lines = match t.max_lines {
                Some(n) => Some(u8::try_from(n).map_err(|_| {
                    format!("blocks[{idx}].max_lines must be in 1..={MAX_BLOCK_TEXT_LINES}")
                })?),
                None => None,
            };
            Ok(CardBlock::Text {
                text: t.text.clone(),
                tone: proto_block_tone_to_scene(t.tone, &format!("blocks[{idx}].tone"))?,
                max_lines,
            })
        }
        Some(Block::Kv(kv)) => {
            let mut rows = Vec::with_capacity(kv.rows.len());
            for (r_idx, r) in kv.rows.iter().enumerate() {
                rows.push(KvRow {
                    k: r.k.clone(),
                    v: r.v.clone(),
                    tone: proto_block_tone_to_scene(
                        r.tone,
                        &format!("blocks[{idx}].rows[{r_idx}].tone"),
                    )?,
                });
            }
            Ok(CardBlock::Kv { rows })
        }
        Some(Block::Sparkline(s)) => Ok(CardBlock::Sparkline {
            values: s.values.clone(),
            label: s.label.clone(),
            unit: s.unit.clone(),
            tone: proto_block_tone_to_scene(s.tone, &format!("blocks[{idx}].tone"))?,
            y_min: s.y_min,
            y_max: s.y_max,
        }),
        Some(Block::Bar(bar)) => {
            let mut segments = Vec::with_capacity(bar.segments.len());
            for (s_idx, seg) in bar.segments.iter().enumerate() {
                segments.push(BarSegment {
                    value: seg.value,
                    tone: proto_block_tone_to_scene(
                        seg.tone,
                        &format!("blocks[{idx}].segments[{s_idx}].tone"),
                    )?,
                    label: seg.label.clone(),
                });
            }
            Ok(CardBlock::Bar {
                segments,
                label: bar.label.clone(),
            })
        }
        Some(Block::Image(img)) => {
            let resource_id = ResourceId::from_slice(&img.resource_id).ok_or_else(|| {
                format!("blocks[{idx}].resource_id must be a 32-byte BLAKE3 hash")
            })?;
            let mut annotations = Vec::with_capacity(img.annotations.len());
            for (a_idx, ann) in img.annotations.iter().enumerate() {
                annotations.push(proto_annotation_to_scene(ann, a_idx)?);
            }
            Ok(CardBlock::Image(ImageBlock {
                resource_id,
                aspect_ratio: img.aspect_ratio,
                max_height_dp: img.max_height_dp,
                caption: img.caption.clone(),
                annotations,
            }))
        }
        None => Err(format!(
            "blocks[{idx}] needs a block variant (text|kv|sparkline|bar|image)"
        )),
    }
}

/// Convert a protobuf ZoneContent to a scene ZoneContent, returning an
/// actionable hint for `INVALID_ARGUMENT` when a field is malformed.
pub fn proto_zone_content_to_scene(c: &proto::ZoneContent) -> Result<ZoneContent, String> {
    use proto::zone_content::Payload;
    let payload = c
        .payload
        .as_ref()
        .ok_or_else(|| "zone publish needs content".to_string())?;
    match payload {
        Payload::StreamText(s) => Ok(ZoneContent::StreamText(s.clone())),
        Payload::Notification(n) => {
            let mut blocks = Vec::with_capacity(n.blocks.len());
            for (idx, b) in n.blocks.iter().enumerate() {
                blocks.push(proto_block_to_scene(b, idx)?);
            }
            Ok(ZoneContent::Notification(NotificationPayload {
                text: n.text.clone(),
                icon: n.icon.clone(),
                urgency: n.urgency,
                // The legacy inner member controls no expiry/fade. Both transports
                // use the top-level Publish TTL/expiry, counted from presentation.
                ttl_ms: None,
                title: n.title.clone(),
                progress: n.progress,
                actions: n
                    .actions
                    .iter()
                    .map(|a| NotificationAction {
                        label: a.label.clone(),
                        callback_id: (!a.callback_id.is_empty()).then(|| a.callback_id.clone()),
                        url: (!a.url.is_empty()).then(|| a.url.clone()),
                        copy: a.copy.clone(),
                        reply: a.reply.clone(),
                        role: None,
                    })
                    .collect(),
                blocks,
            }))
        }
        Payload::StatusBar(sb) => Ok(ZoneContent::StatusBar(StatusBarPayload {
            entries: sb.entries.clone(),
        })),
        Payload::SolidColor(c) => Ok(ZoneContent::SolidColor(proto_rgba_to_scene(c))),
        // StaticImageRef → ZoneContent::StaticImage (WM-S2b types.proto delta; resource identity).
        // The resource_id carries the 32-byte BLAKE3 hash identifying the uploaded resource.
        Payload::StaticImageRef(r) => ResourceId::from_slice(&r.resource_id)
            .map(ZoneContent::StaticImage)
            .ok_or_else(|| {
                "static_image_ref.resource_id must be a 32-byte BLAKE3 hash".to_string()
            }),
        Payload::BlockCard(bc) => {
            let mut blocks = Vec::with_capacity(bc.blocks.len());
            for (idx, b) in bc.blocks.iter().enumerate() {
                blocks.push(proto_block_to_scene(b, idx)?);
            }
            Ok(ZoneContent::BlockCard(BlockCardPayload {
                title: bc.title.clone(),
                blocks,
            }))
        }
    }
}

// ─── Widget conversions ───────────────────────────────────────────────────────

/// Convert a proto WidgetParameterValueProto to a scene (name, WidgetParameterValue) pair.
///
/// Returns `None` if the value variant is absent.
pub fn proto_to_widget_param_value(
    p: &proto::WidgetParameterValueProto,
) -> Option<(String, WidgetParameterValue)> {
    use proto::widget_parameter_value_proto::Value;
    let value = match p.value.as_ref()? {
        Value::DeadlineMs(ms) => {
            WidgetParameterValue::Deadline(tze_hud_scene::WidgetDeadline::relative(*ms))
        }
        Value::F32Value(f) => WidgetParameterValue::F32(*f),
        Value::StringValue(s) => WidgetParameterValue::String(s.clone()),
        Value::ColorValue(c) => WidgetParameterValue::Color(Rgba::new(c.r, c.g, c.b, c.a)),
        Value::EnumValue(e) => WidgetParameterValue::Enum(e.clone()),
        Value::F32SeriesValue(s) => WidgetParameterValue::F32Series(s.values.clone()),
        Value::ItemsValue(list) => WidgetParameterValue::Items(
            list.items
                .iter()
                .map(|i| tze_hud_scene::WidgetItem {
                    label: i.label.clone(),
                    value: i.value,
                    state: i.state.clone(),
                })
                .collect(),
        ),
    };
    Some((p.param_name.clone(), value))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── ResourceId proto round-trips ───────────────────────────────

    #[test]
    fn resource_id_proto_round_trip() {
        let id = ResourceId::of(b"proto round-trip test content");
        let proto = resource_id_to_proto(id);
        assert_eq!(proto.bytes.len(), 32, "ResourceId proto must be 32 bytes");
        let restored = proto_to_resource_id(&proto).expect("must decode 32 bytes");
        assert_eq!(id, restored, "ResourceId proto round-trip must be lossless");
    }

    #[test]
    fn resource_id_proto_bytes_are_raw_not_hex() {
        let id = ResourceId::of(b"no hex on the wire");
        let proto = resource_id_to_proto(id);
        // The bytes field must not be a hex string — verify it has exactly 32 bytes
        // and that it matches the raw hash bytes.
        assert_eq!(&proto.bytes[..], id.as_bytes());
    }

    #[test]
    fn resource_id_proto_rejects_wrong_length() {
        let bad = crate::proto::ResourceIdProto {
            bytes: vec![0u8; 31],
        };
        assert!(proto_to_resource_id(&bad).is_none());
    }

    // ── WidgetParameterValue wire mapping ─────────────────────────────────────

    #[test]
    fn widget_param_value_wire_mapping() {
        use proto::widget_parameter_value_proto::Value;
        let mk = |v| proto::WidgetParameterValueProto {
            param_name: "p".to_string(),
            value: Some(v),
        };
        assert_eq!(
            proto_to_widget_param_value(&mk(Value::F32Value(0.5))),
            Some(("p".to_string(), WidgetParameterValue::F32(0.5)))
        );
        assert_eq!(
            proto_to_widget_param_value(&mk(Value::ColorValue(proto::Rgba {
                r: 1.0,
                g: 0.0,
                b: 0.0,
                a: 1.0
            }))),
            Some((
                "p".to_string(),
                WidgetParameterValue::Color(Rgba::new(1.0, 0.0, 0.0, 1.0))
            ))
        );
        // An absent value variant is dropped, not defaulted.
        let empty = proto::WidgetParameterValueProto {
            param_name: "p".to_string(),
            value: None,
        };
        assert_eq!(proto_to_widget_param_value(&empty), None);
    }

    #[test]
    fn block_card_and_notification_blocks_proto_convert_and_error_hints() {
        let id = ResourceId::of(b"proto-block-img");
        let block_card = proto::ZoneContent {
            payload: Some(proto::zone_content::Payload::BlockCard(
                proto::BlockCardPayloadProto {
                    title: Some("Status".into()),
                    blocks: vec![
                        proto::CardBlockProto {
                            block: Some(proto::card_block_proto::Block::Text(
                                proto::TextBlockProto {
                                    text: "All green".into(),
                                    tone: proto::BlockToneProto::BlockToneOk as i32,
                                    max_lines: Some(2),
                                },
                            )),
                        },
                        proto::CardBlockProto {
                            block: Some(proto::card_block_proto::Block::Image(
                                proto::ImageBlockProto {
                                    resource_id: id.as_bytes().to_vec(),
                                    aspect_ratio: Some(1.5),
                                    max_height_dp: Some(120.0),
                                    caption: Some("Preview".into()),
                                    annotations: vec![proto::ImageAnnotationProto {
                                        shape: Some(proto::image_annotation_proto::Shape::Arrow(
                                            proto::ArrowAnnotationProto {
                                                x1: 0.1,
                                                y1: 0.2,
                                                x2: 0.8,
                                                y2: 0.7,
                                            },
                                        )),
                                        label: Some("peak".into()),
                                        tone: proto::BlockToneProto::BlockToneWarn as i32,
                                    }],
                                },
                            )),
                        },
                    ],
                },
            )),
        };
        let scene_content =
            proto_zone_content_to_scene(&block_card).expect("valid block card proto must decode");
        assert_eq!(scene_content.image_resource_id(), Some(id));
        match scene_content {
            ZoneContent::BlockCard(card) => {
                assert!(card.validate().is_ok());
                assert_eq!(card.blocks.len(), 2);
            }
            other => panic!("expected BlockCard, got {other:?}"),
        }

        // Malformed proto block produces actionable INVALID_ARGUMENT hint.
        let bad_block = proto::ZoneContent {
            payload: Some(proto::zone_content::Payload::BlockCard(
                proto::BlockCardPayloadProto {
                    title: None,
                    blocks: vec![proto::CardBlockProto { block: None }],
                },
            )),
        };
        let hint = proto_zone_content_to_scene(&bad_block).unwrap_err();
        assert!(hint.contains("blocks[0]"), "unexpected hint: {hint}");

        let bad_img = proto::ZoneContent {
            payload: Some(proto::zone_content::Payload::BlockCard(
                proto::BlockCardPayloadProto {
                    title: None,
                    blocks: vec![proto::CardBlockProto {
                        block: Some(proto::card_block_proto::Block::Image(
                            proto::ImageBlockProto {
                                resource_id: vec![1, 2, 3],
                                aspect_ratio: None,
                                max_height_dp: None,
                                caption: None,
                                annotations: vec![],
                            },
                        )),
                    }],
                },
            )),
        };
        let hint = proto_zone_content_to_scene(&bad_img).unwrap_err();
        assert!(hint.contains("32-byte"), "unexpected hint: {hint}");
    }
}
