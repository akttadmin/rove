//! Small, data-only subset of client-originated replication messages.
//!
//! Marker acknowledgements are queued until the caller supplies explicit
//! initial-world readiness. Streaming resume requires concrete character and
//! region evidence from the current session; this module never manufactures it.

use crate::{physics::ContactTransition, wire::WireError};
use std::collections::VecDeque;

const MARKER_REQUEST: u8 = 132;
const MARKER_REPLY: [u8; 2] = [131, 4];
const STREAMING_RESUME: [u8; 2] = [131, 3];
const MAX_PENDING_MARKERS: usize = 64;
const MAX_CONTACT_TRANSITIONS: usize = 64;

/// An instance reference represented by its network scope and little-endian ID.
pub type Guid = (u32, u32);

/// Encode one native marker-queue acknowledgement.
///
/// The server marker is copied verbatim, followed by the native zero trailer.
pub fn marker_reply(payload: &[u8]) -> Result<Vec<u8>, WireError> {
    if payload.len() != 5 || payload[0] != MARKER_REQUEST {
        return Err(WireError::new("Invalid replication marker request"));
    }
    let mut reply = Vec::with_capacity(7);
    reply.extend_from_slice(&MARKER_REPLY);
    reply.extend_from_slice(&payload[1..]);
    reply.push(0);
    Ok(reply)
}

/// Encode the network BitStream unsigned LEB128 scope and little-endian ID.
pub fn guid(key: Option<Guid>) -> Result<Vec<u8>, WireError> {
    let Some((scope, index)) = key else {
        return Ok(vec![0]);
    };
    if scope == 0 {
        return Err(WireError::new("Invalid instance reference scope"));
    }
    let mut encoded = Vec::with_capacity(9);
    let mut remaining = u64::from(scope);
    while remaining > 0x7f {
        encoded.push(((remaining as u8) & 0x7f) | 0x80);
        remaining >>= 7;
    }
    encoded.push(remaining as u8);
    encoded.extend_from_slice(&index.to_le_bytes());
    Ok(encoded)
}

/// Encode a bounded batch of explicit touch transitions on reliable channel 7.
pub fn contact_batch(records: &[(Guid, Guid, bool)]) -> Result<Vec<u8>, WireError> {
    if records.is_empty() || records.len() > MAX_CONTACT_TRANSITIONS {
        return Err(WireError::new("Contact batch must contain 1..64 transitions"));
    }
    encode_contact_states(&records.iter().map(|&(a,b,began)| (a,b,if began {0}else{3})).collect::<Vec<_>>())
}

/// Native 1040D28E0 represents begin/end within one physical update as state 4
/// (and end/begin as state 1). Preserve both events in one pair record. Do not
/// combine across another pair, reorder events, or synthesize transitions.
pub fn contact_step_batch(records: &[(Guid, Guid, bool)]) -> Result<Vec<u8>, WireError> {
    if records.is_empty() || records.len() > MAX_CONTACT_TRANSITIONS {
        return Err(WireError::new("Contact batch must contain 1..64 transitions"));
    }
    let mut states = Vec::with_capacity(records.len());
    let mut at = 0;
    while at < records.len() {
        let (a,b,began) = records[at];
        let state = if records.get(at+1).is_some_and(|&(c,d,next)| a==c && b==d && began!=next) {
            at += 1;
            if began {4} else {1}
        } else if began {0} else {3};
        states.push((a,b,state));
        at += 1;
    }
    encode_contact_states(&states)
}

fn encode_contact_states(records: &[(Guid, Guid, u8)]) -> Result<Vec<u8>, WireError> {
    if records.is_empty() || records.len() > MAX_CONTACT_TRANSITIONS {
        return Err(WireError::new(
            "Contact batch must contain 1..64 transitions",
        ));
    }
    let mut payload = vec![134];
    for &(first, second, state) in records {
        if first == second {
            return Err(WireError::new("Contact participants must be distinct"));
        }
        payload.extend(guid(Some(first))?);
        payload.extend(guid(Some(second))?);
        payload.push(state);
    }
    payload.extend(guid(None)?);
    Ok(payload)
}

/// Encode one explicit script-requested touch transition on reliable channel 7.
pub fn contact_transition(first: Guid, second: Guid, began: bool) -> Result<Vec<u8>, WireError> {
    contact_batch(&[(first, second, began)])
}

/// Convert tracked static contacts into ordered reliable channel 7 batches.
pub fn physics_contact_batches(
    local: Guid,
    transitions: &[ContactTransition],
) -> Result<Vec<Vec<u8>>, WireError> {
    transitions
        .chunks(MAX_CONTACT_TRANSITIONS)
        .map(|chunk| {
            let records = chunk
                .iter()
                .map(|transition| {
                    let mut parts = transition.node_id.split(':');
                    let scope = parts.next().and_then(|part| part.parse::<u32>().ok());
                    let index = parts.next().and_then(|part| part.parse::<u32>().ok());
                    if parts.next().is_some() || scope.is_none() || index.is_none() {
                        return Err(WireError::new(
                            "Contact node ID must be a received instance ID",
                        ));
                    }
                    Ok((local, (scope.unwrap(), index.unwrap()), transition.began))
                })
                .collect::<Result<Vec<_>, WireError>>()?;
            contact_batch(&records)
        })
        .collect()
}

/// Readiness gates supplied by the session owner when draining marker acks.
/// All fields default false so there is no implicit ready state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MarkerReadiness {
    pub client_scope_received: bool,
    pub initial_world_tag_received: bool,
}

/// Queue server markers in receive order and release them after the world gate.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MarkerQueue {
    pending: VecDeque<Vec<u8>>,
}

impl MarkerQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn add(&mut self, payload: &[u8]) -> Result<(), WireError> {
        let reply = marker_reply(payload)?;
        if self.pending.len() >= MAX_PENDING_MARKERS {
            return Err(WireError::new("Too many pending replication markers"));
        }
        self.pending.push_back(reply);
        Ok(())
    }

    /// Drain in original order only after both readiness facts are present.
    pub fn drain(&mut self, readiness: MarkerReadiness) -> Vec<Vec<u8>> {
        if !readiness.client_scope_received || !readiness.initial_world_tag_received {
            return Vec::new();
        }
        self.pending.drain(..).collect()
    }
}

/// The exact evidence required before resuming the server's GameplayPaused flag.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StreamingEvidence {
    pub player_spawned: bool,
    pub spawn_region_received: bool,
}

const REQUEST_CHARACTER: [u8; 2] = [131, 8];
const DELETE_PURE_OBJECT: [u8; 2] = [131, 12];
const CFRAME_ACK: [u8; 2] = [131, 10];
const INSTANCE_REMOVAL_GC: [u8; 2] = [131, 15];
const STREAM_PREFETCH_REQUEST: [u8; 2] = [131, 25];
const REPLICATION_FOCUS: [u8; 2] = [131, 26];
const STREAM_CAPACITY_UPDATE: [u8; 2] = [131, 28];
const REMOVE_REPLICATION_FOCUS: [u8; 2] = [131, 36];
const REMOVE_FOCUS_FRUSTUM: [u8; 2] = [131, 40];
const REGION_TERRAIN_LOD_REMOVAL: [u8; 2] = [131, 43];

fn encode_varuint32(mut value: u32, out: &mut Vec<u8>) {
    while value > 0x7f {
        out.push(((value as u8) & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn encode_zigzag32(value: i32, out: &mut Vec<u8>) {
    let encoded = ((value << 1) ^ (value >> 31)) as u32;
    encode_varuint32(encoded, out);
}

fn encode_stream_region_id(cell: [i32; 3], out: &mut Vec<u8>) {
    if cell
        .iter()
        .all(|&v| (i32::from(i8::MIN)..=i32::from(i8::MAX)).contains(&v))
    {
        out.push(0);
        for v in cell {
            out.push(v as i8 as u8);
        }
    } else {
        out.push(1);
        for v in cell {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
}

/// Ask the server to spawn our character (`RequestCharacterItem`, opcode `8`).
pub fn request_character(player: Guid) -> Result<Vec<u8>, WireError> {
    request_character_with_options(player, 0, "")
}

/// Encode `RequestCharacterItem` (`[131, 8, u32 spawn_flags, u32_str avatar_token, Guid, 0]`).
pub fn request_character_with_options(
    player: Guid,
    spawn_flags: u32,
    avatar_token: &str,
) -> Result<Vec<u8>, WireError> {
    if avatar_token.len() > 65_536 {
        return Err(WireError::new("RequestCharacter avatar token exceeds limit"));
    }
    let player_guid = guid(Some(player))?;
    let mut packet = Vec::with_capacity(11 + avatar_token.len() + player_guid.len());
    packet.extend_from_slice(&REQUEST_CHARACTER);
    packet.extend_from_slice(&spawn_flags.to_le_bytes());
    packet.extend_from_slice(&(avatar_token.len() as u32).to_le_bytes());
    packet.extend_from_slice(avatar_token.as_bytes());
    packet.extend_from_slice(&player_guid);
    packet.push(0);
    Ok(packet)
}

/// Encode `DeletePureObjectItem` (`[131, 12, Guid, varuint32 token, 0]`).
pub fn delete_pure_object(target: Guid, token: u32) -> Result<Vec<u8>, WireError> {
    let target_guid = guid(Some(target))?;
    let mut packet = Vec::with_capacity(8 + target_guid.len());
    packet.extend_from_slice(&DELETE_PURE_OBJECT);
    packet.extend_from_slice(&target_guid);
    encode_varuint32(token, &mut packet);
    packet.push(0);
    Ok(packet)
}

/// Encode `CFrameAckItem` (`[131, 10, Guid, u16 prop_id, bool has_ver (+ zigzag32), i32 ack_step, 0]`).
pub fn cframe_ack(
    instance: Guid,
    property_id: u16,
    version: Option<i32>,
    ack_step: i32,
) -> Result<Vec<u8>, WireError> {
    let inst_guid = guid(Some(instance))?;
    let mut packet = Vec::with_capacity(15 + inst_guid.len());
    packet.extend_from_slice(&CFRAME_ACK);
    packet.extend_from_slice(&inst_guid);
    packet.extend_from_slice(&property_id.to_le_bytes());
    if let Some(ver) = version {
        packet.push(1);
        encode_zigzag32(ver, &mut packet);
    } else {
        packet.push(0);
    }
    packet.extend_from_slice(&ack_step.to_le_bytes());
    packet.push(0);
    Ok(packet)
}

/// Encode `GCJob::InstanceRemovalItem` (`[131, 15, Guid, 0]`).
pub fn instance_removal_gc(instance: Guid) -> Result<Vec<u8>, WireError> {
    let inst_guid = guid(Some(instance))?;
    let mut packet = Vec::with_capacity(3 + inst_guid.len());
    packet.extend_from_slice(&INSTANCE_REMOVAL_GC);
    packet.extend_from_slice(&inst_guid);
    packet.push(0);
    Ok(packet)
}

/// Encode `ClientStreamCapacityUpdateItem` (`[131, 28, u8 flags, i32 memory_level, u16 max_regions, 0]`).
pub fn client_stream_capacity_update(
    quota_flags: u8,
    memory_level: i32,
    max_regions: u16,
) -> Vec<u8> {
    let mut packet = Vec::with_capacity(10);
    packet.extend_from_slice(&STREAM_CAPACITY_UPDATE);
    packet.push(quota_flags);
    packet.extend_from_slice(&memory_level.to_le_bytes());
    packet.extend_from_slice(&max_regions.to_le_bytes());
    packet.push(0);
    packet
}

/// Encode `GCJob::RegionTerrainLodRemovalItem` (`[131, 43, StreamRegion::Id, u8 lod_level, 0]`).
pub fn region_terrain_lod_removal(region_cell: [i32; 3], lod_level: u8) -> Vec<u8> {
    let mut packet = Vec::with_capacity(17);
    packet.extend_from_slice(&REGION_TERRAIN_LOD_REMOVAL);
    encode_stream_region_id(region_cell, &mut packet);
    packet.push(lod_level);
    packet.push(0);
    packet
}

/// Encode a `RequestStreamAroundAsync` stream-prefetch packet (`[131, 25, 3xf32, f64, i32, 0]`).
pub fn stream_prefetch_request(
    center: [f32; 3],
    radius: f64,
    timeout: f32,
) -> Result<Vec<u8>, WireError> {
    if !center.iter().all(|v| v.is_finite()) || !radius.is_finite() || !timeout.is_finite() {
        return Err(WireError::new("Non-finite stream prefetch request"));
    }
    let rounded = f64::from(timeout).round();
    if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&rounded) {
        return Err(WireError::new("Stream prefetch timeout outside int32 range"));
    }
    let mut packet = Vec::with_capacity(27);
    packet.extend_from_slice(&STREAM_PREFETCH_REQUEST);
    for value in center {
        packet.extend_from_slice(&value.to_le_bytes());
    }
    packet.extend_from_slice(&radius.to_le_bytes());
    packet.extend_from_slice(&(rounded as i32).to_le_bytes());
    packet.push(0);
    Ok(packet)
}

/// Encode a replication-focus removal packet (`[131, 36, id_le_bytes, 0]`).
pub fn remove_replication_focus(id: u32) -> Vec<u8> {
    let mut packet = Vec::with_capacity(7);
    packet.extend_from_slice(&REMOVE_REPLICATION_FOCUS);
    packet.extend_from_slice(&id.to_le_bytes());
    packet.push(0);
    packet
}

/// Encode a focus-frustum removal packet (`[131, 40, id_le_bytes, 0]`).
pub fn remove_focus_frustum(id: u32) -> Vec<u8> {
    let mut packet = Vec::with_capacity(7);
    packet.extend_from_slice(&REMOVE_FOCUS_FRUSTUM);
    packet.extend_from_slice(&id.to_le_bytes());
    packet.push(0);
    packet
}

/// Encode one `StreamReplicationFocusItem` (`[131, 26, u32 id, StreamRegion::Id, i32 max_radius, f32 opt_radius, bool, bool, u32 step_id, 0]`).
pub fn replication_focus_region(
    id: u32,
    region_cell: [i32; 3],
    max_radius: i32,
    opportunistic_radius: Option<f32>,
    flags: [bool; 2],
    step_id: u32,
) -> Result<Vec<u8>, WireError> {
    let opt = opportunistic_radius.unwrap_or(-1.0);
    if !opt.is_finite() {
        return Err(WireError::new("Non-finite replication focus"));
    }
    let mut packet = Vec::with_capacity(34);
    packet.extend_from_slice(&REPLICATION_FOCUS);
    packet.extend_from_slice(&id.to_le_bytes());
    encode_stream_region_id(region_cell, &mut packet);
    packet.extend_from_slice(&max_radius.to_le_bytes());
    packet.extend_from_slice(&opt.to_le_bytes());
    packet.push(u8::from(flags[0]));
    packet.push(u8::from(flags[1]));
    packet.extend_from_slice(&step_id.to_le_bytes());
    packet.push(0);
    Ok(packet)
}

/// Encode one replication-focus update telling the streamer where to send
/// terrain and instances, converting world-space `center` studs (`64`-stud grid)
/// and `radius` into `StreamRegion::Id` + `i32` max radius.
pub fn replication_focus(
    id: u32,
    center: [f32; 3],
    radius: f32,
    timeout_ms: u32,
) -> Result<Vec<u8>, WireError> {
    if !center.iter().all(|v| v.is_finite()) || !radius.is_finite() {
        return Err(WireError::new("Non-finite replication focus"));
    }
    let mut cell = [0i32; 3];
    for (slot, coord) in cell.iter_mut().zip(center) {
        let grid = (f64::from(coord) / 64.0).floor();
        if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&grid) {
            return Err(WireError::new("Replication focus coordinate outside int32 range"));
        }
        *slot = grid as i32;
    }
    let rounded_radius = f64::from(radius).round();
    if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&rounded_radius) {
        return Err(WireError::new("Replication focus radius outside int32 range"));
    }
    replication_focus_region(id, cell, rounded_radius as i32, None, [false, false], timeout_ms)
}

/// Encode the narrow GameplayPaused=false update after explicit spawn evidence.
pub fn streaming_ready(
    player: Guid,
    gameplay_paused_property_id: u16,
    gameplay_paused_type_id: u8,
    evidence: StreamingEvidence,
) -> Result<Vec<u8>, WireError> {
    // Streaming places gate character delivery on this handshake, so the
    // surrounding region is enough; the character may still be in flight.
    if !evidence.spawn_region_received {
        return Err(WireError::new(
            "Surrounding region must be received before resuming",
        ));
    }
    if gameplay_paused_type_id != 9 {
        return Err(WireError::new("Unexpected pause property type"));
    }
    let mut packet = Vec::with_capacity(12);
    packet.extend_from_slice(&STREAMING_RESUME);
    packet.extend_from_slice(&guid(Some(player))?);
    packet.extend_from_slice(&gameplay_paused_property_id.to_le_bytes());
    packet.extend_from_slice(&[0, 0, 0]);
    Ok(packet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn fixture() -> Value {
        serde_json::from_str(include_str!(
            "../tests/fixtures/replication_out/python_reference_vectors.json"
        ))
        .unwrap()
    }

    fn unhex(text: &str) -> Vec<u8> {
        text.as_bytes()
            .chunks_exact(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn marker_ack_preserves_marker_and_native_trailer() {
        let vectors = fixture();
        let marker = &vectors["marker"];
        let request = unhex(marker["request_hex"].as_str().unwrap());
        assert_eq!(
            marker_reply(&request).unwrap(),
            unhex(marker["reply_hex"].as_str().unwrap())
        );
        assert!(marker_reply(&[132, 1]).is_err());
        assert!(marker_reply(&[133, 0, 0, 0, 0]).is_err());
    }

    #[test]
    fn marker_queue_is_bounded_ordered_and_requires_both_readiness_facts() {
        let mut queue = MarkerQueue::new();
        for marker in 0..MAX_PENDING_MARKERS {
            queue.add(&[132, marker as u8, 0, 0, 0]).unwrap();
        }
        assert!(queue.add(&[132, 1, 0, 0, 0]).is_err());
        assert!(queue
            .drain(MarkerReadiness {
                client_scope_received: true,
                initial_world_tag_received: false
            })
            .is_empty());
        assert_eq!(queue.len(), MAX_PENDING_MARKERS);
        let drained = queue.drain(MarkerReadiness {
            client_scope_received: true,
            initial_world_tag_received: true,
        });
        assert_eq!(drained.len(), MAX_PENDING_MARKERS);
        assert_eq!(drained[0], [131, 4, 0, 0, 0, 0, 0]);
        assert!(queue.is_empty());
    }

    #[test]
    fn physical_step_contacts_use_native_compound_states_without_reordering() {
        let a=(1,7); let b=(1,8); let c=(1,9);
        // Literal state bytes from the pinned receiver: 4 calls Touched then
        // TouchEnded; 1 calls TouchEnded then Touched on each participant.
        assert_eq!(contact_step_batch(&[(a,b,true),(a,b,false)]).unwrap(),
            vec![134,1,7,0,0,0,1,8,0,0,0,4,0]);
        assert_eq!(contact_step_batch(&[(a,b,false),(a,b,true)]).unwrap(),
            vec![134,1,7,0,0,0,1,8,0,0,0,1,0]);
        for rows in [vec![(a,b,true),(a,c,false),(a,b,false)],vec![(a,b,true),(a,b,true)]] {
            assert_eq!(contact_step_batch(&rows).unwrap(),contact_batch(&rows).unwrap());
        }
        assert!(contact_step_batch(&[]).is_err());
        assert!(contact_step_batch(&vec![(a,b,true);65]).is_err());
        assert!(contact_step_batch(&[(a,a,true),(a,a,false)]).is_err());
    }

    #[test]
    fn contact_transition_uses_scoped_parts_and_native_state_bytes() {
        assert_eq!(
            contact_transition((1, 7), (1, 8), true).unwrap(),
            [134, 1, 7, 0, 0, 0, 1, 8, 0, 0, 0, 0, 0]
        );
        assert_eq!(contact_transition((1, 7), (1, 8), false).unwrap()[11], 3);
        assert!(contact_transition((1, 7), (1, 7), true).is_err());
        assert!(contact_transition((0, 7), (1, 8), true).is_err());
    }

    #[test]
    fn contact_batches_preserve_order_and_enforce_limits() {
        let records = [((1, 7), (1, 8), true), ((1, 8), (1, 7), false)];
        assert_eq!(
            contact_batch(&records).unwrap(),
            [134, 1, 7, 0, 0, 0, 1, 8, 0, 0, 0, 0, 1, 8, 0, 0, 0, 1, 7, 0, 0, 0, 3, 0]
        );
        assert!(contact_batch(&[]).is_err());
        assert!(contact_batch(&vec![((1, 7), (1, 8), true); 65]).is_err());
        assert!(contact_batch(&[((1, 7), (1, 7), true)]).is_err());
    }

    #[test]
    fn physics_contacts_resolve_ids_and_split_ordered_batches() {
        assert!(physics_contact_batches((1, 7), &[]).unwrap().is_empty());
        let transitions = [
            ContactTransition {
                node_id: "1:8".into(),
                began: true,
            },
            ContactTransition {
                node_id: "2:9".into(),
                began: false,
            },
        ];
        assert_eq!(
            physics_contact_batches((1, 7), &transitions).unwrap(),
            [contact_batch(&[((1, 7), (1, 8), true), ((1, 7), (2, 9), false)]).unwrap()]
        );
        for invalid in ["missing", "1:2:3", "0:8", "1:7"] {
            let transitions = [ContactTransition {
                node_id: invalid.into(),
                began: true,
            }];
            assert!(physics_contact_batches((1, 7), &transitions).is_err());
        }

        let transitions = (0..65)
            .map(|index| ContactTransition {
                node_id: format!("1:{}", index + 8),
                began: index % 2 == 0,
            })
            .collect::<Vec<_>>();
        let batches = physics_contact_batches((1, 7), &transitions).unwrap();
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].len(), 706);
        assert_eq!(
            batches[1],
            contact_transition((1, 7), (1, 72), true).unwrap()
        );
    }

    #[test]
    fn guid_matches_python_network_leb128_and_le32_layout() {
        for vector in fixture()["guids"].as_array().unwrap() {
            let key = if vector["key"].is_null() {
                None
            } else {
                Some((
                    vector["key"][0].as_u64().unwrap() as u32,
                    vector["key"][1].as_u64().unwrap() as u32,
                ))
            };
            assert_eq!(
                guid(key).unwrap(),
                unhex(vector["encoded_hex"].as_str().unwrap())
            );
        }
        assert!(guid(Some((0, 0))).is_err());
    }

    #[test]
    fn streaming_resume_uses_received_evidence_and_typed_pause_property() {
        let vector = fixture()["streaming_ready"].clone();
        let player = (
            vector["player"][0].as_u64().unwrap() as u32,
            vector["player"][1].as_u64().unwrap() as u32,
        );
        let evidence = StreamingEvidence {
            player_spawned: vector["player_spawned"].as_bool().unwrap(),
            spawn_region_received: vector["spawn_region_received"].as_bool().unwrap(),
        };
        assert_eq!(
            streaming_ready(
                player,
                vector["pause_property_id"].as_u64().unwrap() as u16,
                vector["pause_property_type"].as_u64().unwrap() as u8,
                evidence
            )
            .unwrap(),
            unhex(vector["encoded_hex"].as_str().unwrap())
        );
        assert!(streaming_ready((1, 7), 0x1234, 9, StreamingEvidence::default()).is_err());
        assert!(streaming_ready((1, 7), 0x1234, 8, evidence).is_err());
    }

    fn empty_schema() -> crate::schema::Schema {
        crate::schema::Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![],
            properties: vec![],
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 0,
            decoded_bytes: 0,
        }
    }

    #[test]
    fn stream_prefetch_request_encodes_and_round_trips_through_replication_decoder() {
        let packet = stream_prefetch_request([12.5, -4.0, 128.25], 256.5, 5.0).unwrap();
        assert_eq!(packet.len(), 27);
        assert_eq!(&packet[..2], &[131, 25]);
        assert_eq!(*packet.last().unwrap(), 0);

        let decoder = crate::replication::ReplicationDecoder::new(empty_schema());
        let tx = decoder.packet(&packet).unwrap();
        assert_eq!(
            tx.metadata,
            vec![serde_json::json!({
                "kind": "prefetch_request",
                "center": [12.5, -4.0, 128.25],
                "radius": 256.5,
                "timeout": 5,
            })]
        );

        assert!(stream_prefetch_request([f32::NAN, 0.0, 0.0], 64.0, 1.0).is_err());
        assert!(stream_prefetch_request([0.0, f32::INFINITY, 0.0], 64.0, 1.0).is_err());
        assert!(stream_prefetch_request([0.0, 0.0, 0.0], f64::NAN, 1.0).is_err());
        assert!(stream_prefetch_request([0.0, 0.0, 0.0], 64.0, f32::NEG_INFINITY).is_err());
    }

    #[test]
    fn ida_client_to_server_items_encode_and_round_trip_through_replication_decoder() {
        let decoder = crate::replication::ReplicationDecoder::new(empty_schema());

        let req = request_character((1, 7)).unwrap();
        assert_eq!(
            req,
            vec![131, 8, 0, 0, 0, 0, 0, 0, 0, 0, 1, 7, 0, 0, 0, 0]
        );
        assert_eq!(
            decoder.packet(&req).unwrap().metadata,
            vec![serde_json::json!({
                "kind": "request_character",
                "key": {"$ref": "1:7"},
                "spawn_flags": 0,
                "avatar_token": "",
            })]
        );

        let del_pure = delete_pure_object((1, 19), 300).unwrap();
        assert_eq!(
            decoder.packet(&del_pure).unwrap().metadata,
            vec![serde_json::json!({
                "kind": "delete_pure_object",
                "key": {"$ref": "1:19"},
                "token": 300,
            })]
        );

        let ack_ver = cframe_ack((1, 42), 12, Some(-5), 1024).unwrap();
        assert_eq!(
            decoder.packet(&ack_ver).unwrap().metadata,
            vec![serde_json::json!({
                "kind": "cframe_ack",
                "key": {"$ref": "1:42"},
                "property_index": 12,
                "version": -5,
                "ack_step": 1024,
            })]
        );

        let rm_inst = instance_removal_gc((1, 88)).unwrap();
        assert_eq!(
            decoder.packet(&rm_inst).unwrap().metadata,
            vec![serde_json::json!({
                "kind": "remove_instance_gc",
                "key": {"$ref": "1:88"},
            })]
        );

        let cap = client_stream_capacity_update(3, 512, 64);
        assert_eq!(
            decoder.packet(&cap).unwrap().metadata,
            vec![serde_json::json!({
                "kind": "stream_capacity_update",
                "flags": 3,
                "memory_level": 512,
                "max_regions": 64,
            })]
        );

        let lod_rm = region_terrain_lod_removal([-200, 5, 300], 2);
        assert_eq!(
            decoder.packet(&lod_rm).unwrap().metadata,
            vec![serde_json::json!({
                "kind": "remove_region_terrain_lod",
                "coordinate": [-200, 5, 300],
                "lod": 2,
            })]
        );

        // World-space center (cell * 64 + 32) converts cleanly to StreamRegion::Id + i32 radius + End Item (0).
        let focus_narrow = replication_focus(7, [32.0, -32.0, 96.0], 256.0, 500).unwrap();
        assert_eq!(
            decoder.packet(&focus_narrow).unwrap().metadata,
            vec![serde_json::json!({
                "kind": "replication_focus",
                "id": 7,
                "center": [0, -1, 1],
                "radius": 256,
                "optional_float": null,
                "flags": [false, false],
                "timeout": 500,
            })]
        );

        let focus_wide =
            replication_focus_region(8, [-500, 0, 500], 512, Some(128.0), [true, false], 99)
                .unwrap();
        assert_eq!(
            decoder.packet(&focus_wide).unwrap().metadata,
            vec![serde_json::json!({
                "kind": "replication_focus",
                "id": 8,
                "center": [-500, 0, 500],
                "radius": 512,
                "optional_float": 128.0,
                "flags": [true, false],
                "timeout": 99,
            })]
        );
    }

    #[test]
    fn remove_focus_and_frustum_packets_encode_and_round_trip_through_replication_decoder() {
        let rm_focus = remove_replication_focus(0x1234_5678);
        assert_eq!(rm_focus, vec![131, 36, 0x78, 0x56, 0x34, 0x12, 0]);

        let rm_frustum = remove_focus_frustum(0xdead_beef);
        assert_eq!(rm_frustum, vec![131, 40, 0xef, 0xbe, 0xad, 0xde, 0]);

        let decoder = crate::replication::ReplicationDecoder::new(empty_schema());
        let focus_tx = decoder.packet(&rm_focus).unwrap();
        assert_eq!(
            focus_tx.metadata,
            vec![serde_json::json!({"kind": "remove_focus", "id": 0x1234_5678u32})]
        );

        let frustum_tx = decoder.packet(&rm_frustum).unwrap();
        assert_eq!(
            frustum_tx.metadata,
            vec![serde_json::json!({"kind": "remove_frustum", "id": 0xdead_beefu32})]
        );
    }
}
