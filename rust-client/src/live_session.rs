//! Rust-owned live transport, authenticated-program dispatch and received world.
//!
//! Received scripts run through the session catalog. Optional own-character physics
//! runs on the world owner and hands its newest frame to the network owner.
//! Ping delivery and the available per-session observations are connected;
//! incomplete integrity coverage blocks replies. Reports distinguish this receiver
//! from a complete playable client.
use crate::{
    allocation::IssuedJoinAllocation,
    live_physics::{LocalPrediction, PredictionFrame},
    live_ping::{self, PingClock, PingWriter, SessionPingTelemetry},
    live_runtime::{LiveRuntime, RuntimeConfig},
    physics_sender,
    ping_responder::{decode_ping_packet, PingItem, PingResponder},
    program_check::{ProgramAuth, PublicTrust},
    session_integrity::SessionIntegrity,
};
use rove_client_core::{
    channels::{control_open, parse_control_open, CONTROL_CHANNEL, MAX_FRAME},
    journal::ReaderId,
    memory::{current_process_rss_bytes, peak_process_rss_bytes},
    property_acknowledgments::{PreparedPropertyAcks, PropertyAcknowledgments},
    replication_out::{
        contact_batch, replication_focus, request_character, streaming_ready, MarkerQueue,
        MarkerReadiness, StreamingEvidence,
    },
    rpc::{
        encode_reflected_signal, ClientReply, ReflectedSignal, RemoteResult, RpcOutboundKind,
        RpcSession, RpcTransport, ServerCall, ServerEvent,
    },
    session::{IngestOutcome, SessionCore, SessionRecord},
    timing::{SessionWireClock, TimeSyncProbe},
    transport::session::{receive_unreliable, send_unreliable, ReliableReceiver, ReliableSender},
    transport::{
        close_metadata, current_close_metadata, Connection, TransportError,
    },
    wire::Reader,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};

const QUEUE_BYTES: usize = 8 * 1024 * 1024;
const MAX_STREAMS: usize = 256;
const MAX_CHANNELS: usize = 64;
const BYTECODE_RANGE_CAPABILITY: u64 = 0x10_0000;

#[derive(Default)]
struct PhysicsOutput {
    latest: Option<(PredictionFrame, Instant)>,
    produced: u64,
    coalesced: u64,
}

fn live_transport_allocation(
    issued: &IssuedJoinAllocation,
) -> Result<rove_client_core::transport::IssuedAllocation, String> {
    let mut allocation = crate::connection_probe::transport_allocation(issued)?;
    // Capabilities are a local offer, not an issued credential. The allocation
    // probe defaults to zero; this owner actually sends/handles the 13..14
    // bytecode range and must offer that implemented capability explicitly.
    allocation.capabilities = BYTECODE_RANGE_CAPABILITY;
    allocation.validate().map_err(|error| error.to_string())?;
    Ok(allocation)
}

struct Incoming {
    application: u8,
    channel: u32,
    payload: Vec<u8>,
    received_clock_word: u32,
    _budget: OwnedSemaphorePermit,
}
#[derive(Debug, Eq, PartialEq)]
struct EncodedRpcPacket {
    channel: u8,
    kind: RpcOutboundKind,
    payload: Vec<u8>,
}

enum Effect {
    Pings {
        items: Vec<PingItem>,
        received_clock_word: u32,
        _budget: OwnedSemaphorePermit,
    },
    Reply {
        payload: Vec<u8>,
        program: bool,
        _budget: OwnedSemaphorePermit,
    },
    PropertyAck {
        prepared: PreparedPropertyAcks,
        _budget: OwnedSemaphorePermit,
    },
    StreamingReady {
        payload: Vec<u8>,
        _budget: OwnedSemaphorePermit,
    },
    Focus {
        payload: Vec<u8>,
    },
    RpcOutbound {
        callback_outcomes: (u64, u64, Option<String>),
        pending_report: Value,
        payloads: Vec<EncodedRpcPacket>,
        _budget: OwnedSemaphorePermit,
    },
    OwnedParts {
        records: Vec<Vec<u8>>,
        remote_step: Option<u32>,
        step: u32,
        contacts: Vec<Vec<u8>>,
        prepared_at: Instant,
        _budget: OwnedSemaphorePermit,
    },
    Failed(&'static str),
}

#[derive(Debug)]
struct SimulationStepClock {
    last_ms: Option<u32>,
    fractional_units: f64,
    step: u32,
    completed_intervals: u64,
}
impl SimulationStepClock {
    fn new() -> Self {
        Self {
            last_ms: None,
            fractional_units: 0.0,
            step: 0,
            completed_intervals: 0,
        }
    }
    fn advance(&mut self, now_ms: u32) -> Result<(), &'static str> {
        let Some(last) = self.last_ms else {
            self.last_ms = Some(now_ms);
            return Ok(());
        };
        let delta = now_ms
            .checked_sub(last)
            .ok_or("simulation-clock-regressed")?;
        let total = self.fractional_units + f64::from(delta) * 0.240;
        let whole = total.floor();
        self.fractional_units = total - whole;
        self.step = self.step.wrapping_add(whole as u32);
        self.completed_intervals = self.completed_intervals.saturating_add(1);
        self.last_ms = Some(now_ms);
        Ok(())
    }
    fn report(&self) -> Value {
        json!({"source":"completed_local_simulation_intervals","step":self.step,
            "units_per_second":240,"completed_intervals":self.completed_intervals,
            "native_scheduler_parity_verified":false})
    }
}

#[derive(Default)]
struct PingCounts {
    requests: u64,
    responses: u64,
    unsupported: u64,
}
impl PingCounts {
    fn observe(&mut self, kind: u8, flags: u8) {
        if kind == 6 || flags & 1 != 0 {
            self.responses += 1;
        } else {
            self.requests += 1;
            if flags != 0 {
                self.unsupported += 1;
            }
        }
    }
    fn from_packet(payload: &[u8]) -> Result<Self, &'static str> {
        let parse = || -> Result<Self, rove_client_core::wire::WireError> {
            let mut reader = Reader::new(payload);
            if reader.u8()? != 131 {
                return Err(rove_client_core::wire::WireError::new("not ping data"));
            }
            let mut counts = Self::default();
            for _ in 0..=64 {
                let kind = reader.u8()?;
                if kind == 0 {
                    reader.finish()?;
                    return Ok(counts);
                }
                if !matches!(kind, 5 | 6) || counts.requests + counts.responses >= 64 {
                    return Err(rove_client_core::wire::WireError::new(
                        "invalid ping kind or count",
                    ));
                }
                let flags = reader.u8()?;
                if flags & !0x1f != 0 {
                    return Err(rove_client_core::wire::WireError::new("invalid ping flags"));
                }
                reader.u64()?;
                reader.u32()?;
                if flags & 1 != 0 {
                    for _ in 0..6 {
                        reader.u32()?;
                    }
                } else if flags & 2 != 0 {
                    for _ in 0..3 {
                        let stat = reader.f32()?;
                        if !stat.is_finite() {
                            return Err(rove_client_core::wire::WireError::new(
                                "non-finite ping client stat",
                            ));
                        }
                    }
                }
                reader.u32()?;
                reader.u32()?;
                if reader.u8()? > 1 {
                    return Err(rove_client_core::wire::WireError::new(
                        "invalid ping channel",
                    ));
                }
                if flags & 4 != 0 {
                    reader.u32()?;
                }
                if flags & 0x10 != 0 {
                    let extra_f32 = reader.f32()?;
                    if !extra_f32.is_finite() {
                        return Err(rove_client_core::wire::WireError::new(
                            "non-finite ping extra float",
                        ));
                    }
                }
                if flags & 0x08 != 0 {
                    let tracer_marker = reader.u8()?;
                    if tracer_marker > 1 {
                        return Err(rove_client_core::wire::WireError::new(
                            "invalid ping tracer marker",
                        ));
                    }
                    if tracer_marker == 1 && reader.remaining() >= 4 {
                        let pos = reader.position();
                        let raw_len = u32::from_le_bytes(
                            reader.slice()[pos..pos + 4]
                                .try_into()
                                .expect("4-byte tracer length"),
                        ) as usize;
                        let _ = reader.take(raw_len.min(reader.remaining()))?;
                    }
                }
                counts.observe(kind, flags);
            }
            Err(rove_client_core::wire::WireError::new("unterminated pings"))
        };
        parse().map_err(|_| "ping-packet-rejected")
    }
}

/// The sole owner of this session's received world. An optional VM consumer
/// receives one initial globals snapshot followed by bounded ordered deltas.
use crate::stage_timing::StageTiming;

const MAX_PHYSICS_PACKET_ROOTS: usize = 256;
const MAX_RECEIVED_TOUCH_TRANSITIONS: usize = 256;
const MAX_TRACKED_REMOTE_PHYSICS_ROOTS: usize = 64;
const MAX_DIRTY_REMOTE_PHYSICS_POSES: usize = 256;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DecodedPhysicsRoot {
    pub guid: (u32, u32),
    pub humanoid_state: u8,
    pub isolated: bool,
    pub position: [f64; 3],
    pub rotation: [f64; 9],
    pub linear_velocity: [f64; 3],
    pub angular_velocity: [f64; 3],
    pub world_space: bool,
    pub reference_guid: Option<(u32, u32)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DecodedPhysicsPacket {
    pub roots: Vec<DecodedPhysicsRoot>,
    pub stopped_at_complex_subtree: bool,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
struct RemotePhysicsPose {
    position: [f64; 3],
    linear_velocity: [f64; 3],
    angular_velocity: [f64; 3],
    humanoid_state: u8,
    isolated: bool,
    world_space: bool,
    remote_timestamp_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DecodedTouchTransition {
    pub first: (u32, u32),
    pub second: (u32, u32),
    pub state: u8,
}

fn read_wire_guid(reader: &mut Reader<'_>) -> Result<Option<(u32, u32)>, &'static str> {
    let scope = reader.varuint(32).map_err(|_| "invalid-guid-scope")? as u32;
    if scope == 0 {
        return Ok(None);
    }
    if scope == u32::MAX {
        return Err("invalid-guid-scope");
    }
    let index = reader.u32().map_err(|_| "truncated-guid-index")?;
    Ok(Some((scope, index)))
}

fn decode_compact_position(reader: &mut Reader<'_>) -> Result<[f64; 3], &'static str> {
    let header = reader.u8().map_err(|_| "truncated-physics-position")?;
    let exponent = i32::from(header >> 3);
    let width: u32 = if exponent <= 4 {
        10
    } else if exponent <= 10 {
        16
    } else {
        21
    };
    let (ux, uy, uz) = match width {
        10 => {
            let word = reader.u32().map_err(|_| "truncated-physics-position")?;
            ((word >> 20) & 0x3ff, (word >> 10) & 0x3ff, word & 0x3ff)
        }
        16 => {
            let x = u32::from(reader.u16().map_err(|_| "truncated-physics-position")?);
            let y = u32::from(reader.u16().map_err(|_| "truncated-physics-position")?);
            let z = u32::from(reader.u16().map_err(|_| "truncated-physics-position")?);
            (x, y, z)
        }
        21 => {
            let w0 = reader.u32().map_err(|_| "truncated-physics-position")?;
            let w1 = reader.u32().map_err(|_| "truncated-physics-position")?;
            let x = (w0 >> 11) & 0x1f_ffff;
            let y = ((w0 & 0x7ff) << 10) | ((w1 >> 21) & 0x3ff);
            let z = w1 & 0x1f_ffff;
            (x, y, z)
        }
        _ => unreachable!(),
    };
    let scale = f64::from((1_u32 << width) - 1);
    let divisor = (2.0_f64).powi(exponent);
    let unpack = |raw: u32, negative: bool| -> f64 {
        let signed = if negative {
            (raw as i32) - (1_i32 << width)
        } else {
            raw as i32
        };
        (f64::from(signed) / scale) * divisor
    };
    let out = [
        unpack(ux, (header & 4) != 0),
        unpack(uy, (header & 2) != 0),
        unpack(uz, (header & 1) != 0),
    ];
    if !out.iter().all(|v| v.is_finite()) {
        return Err("invalid-physics-position");
    }
    Ok(out)
}

fn decode_compact_velocity(reader: &mut Reader<'_>) -> Result<[f64; 3], &'static str> {
    let header = reader.u8().map_err(|_| "truncated-physics-velocity")?;
    if header == 0 {
        return Ok([0.0, 0.0, 0.0]);
    }
    let body = reader.u32().map_err(|_| "truncated-physics-velocity")?;
    let exponent = i32::from(header >> 4) - 1;
    let divisor = (2.0_f64).powi(exponent);
    let sign_extend_12 = |raw: u32| -> i32 { ((raw << 20) as i32) >> 20 };
    let ux = (body >> 20) & 0xfff;
    let uy = (body >> 8) & 0xfff;
    let uz = (((body & 0xff) << 4) | u32::from(header & 0x0f)) & 0xfff;
    let out = [
        (f64::from(sign_extend_12(ux)) / 2047.0) * divisor,
        (f64::from(sign_extend_12(uy)) / 2047.0) * divisor,
        (f64::from(sign_extend_12(uz)) / 2047.0) * divisor,
    ];
    if !out.iter().all(|v| v.is_finite()) {
        return Err("invalid-physics-velocity");
    }
    Ok(out)
}

fn decode_compact_rotation(reader: &mut Reader<'_>) -> Result<[f64; 9], &'static str> {
    let low = reader.u16().map_err(|_| "truncated-physics-rotation")?;
    let high = reader.u32().map_err(|_| "truncated-physics-rotation")?;
    let omitted = ((high >> 30) & 0x3) as usize;
    let packed = [
        u32::from(low) & 0x7fff,
        (high >> 15) & 0x7fff,
        high & 0x7fff,
    ];
    let sign_extend_15 = |raw: u32| -> i32 { ((raw << 17) as i32) >> 17 };
    let mut q = [0.0_f64; 4];
    let mut next = 0usize;
    let mut sum_sq = 0.0_f64;
    for (index, slot) in q.iter_mut().enumerate() {
        if index == omitted {
            continue;
        }
        let component = (f64::from(sign_extend_15(packed[next])) / 16383.0) * 0.70710677_f64;
        *slot = component;
        sum_sq += component * component;
        next += 1;
    }
    q[omitted] = (1.0 - sum_sq).max(0.0).sqrt();
    let norm = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if !norm.is_finite() || norm <= 0.0 {
        return Err("invalid-physics-rotation");
    }
    let [x, y, z, w] = q.map(|v| v / norm);
    Ok([
        1.0 - 2.0 * (y * y + z * z),
        2.0 * (x * y - z * w),
        2.0 * (x * z + y * w),
        2.0 * (x * y + z * w),
        1.0 - 2.0 * (x * x + z * z),
        2.0 * (y * z - x * w),
        2.0 * (x * z - y * w),
        2.0 * (y * z + x * w),
        1.0 - 2.0 * (x * x + y * y),
    ])
}

pub(crate) fn decode_received_physics_packet(
    payload: &[u8],
) -> Result<DecodedPhysicsPacket, &'static str> {
    if payload.len() > MAX_FRAME {
        return Err("physics-packet-too-large");
    }
    let mut reader = Reader::new(payload);
    if !matches!(
        reader.u8().map_err(|_| "empty-physics-packet")?,
        0x85 | 0xe7
    ) {
        return Err("invalid-physics-packet-id");
    }
    let mut roots = Vec::new();
    for _ in 0..MAX_PHYSICS_PACKET_ROOTS {
        let guid = match read_wire_guid(&mut reader) {
            Ok(Some(guid)) => guid,
            Ok(None) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: false,
                });
            }
            Err(err) if roots.is_empty() => return Err(err),
            Err(_) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: true,
                });
            }
        };
        let header = match reader.take(5) {
            Ok(bytes) => bytes,
            Err(_) if roots.is_empty() => return Err("truncated-physics-root-header"),
            Err(_) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: true,
                });
            }
        };
        let [cached_flag, has_current, humanoid_state, motor_count, rot_mode] =
            [header[0], header[1], header[2], header[3], header[4]];
        if cached_flag != 0 || has_current != 1 || motor_count != 0 || rot_mode > 1 {
            return Ok(DecodedPhysicsPacket {
                roots,
                stopped_at_complex_subtree: true,
            });
        }
        let position = match decode_compact_position(&mut reader) {
            Ok(pos) => pos,
            Err(err) if roots.is_empty() => return Err(err),
            Err(_) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: true,
                });
            }
        };
        let rotation = if rot_mode == 0 {
            match decode_compact_rotation(&mut reader) {
                Ok(rot) => rot,
                Err(err) if roots.is_empty() => return Err(err),
                Err(_) => {
                    return Ok(DecodedPhysicsPacket {
                        roots,
                        stopped_at_complex_subtree: true,
                    });
                }
            }
        } else {
            physics_sender::IDENTITY
        };
        let linear_velocity = match decode_compact_velocity(&mut reader) {
            Ok(vel) => vel,
            Err(err) if roots.is_empty() => return Err(err),
            Err(_) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: true,
                });
            }
        };
        let angular_velocity = match decode_compact_velocity(&mut reader) {
            Ok(vel) => vel,
            Err(err) if roots.is_empty() => return Err(err),
            Err(_) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: true,
                });
            }
        };
        let world_ref = match read_wire_guid(&mut reader) {
            Ok(reference) => reference,
            Err(err) if roots.is_empty() => return Err(err),
            Err(_) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: true,
                });
            }
        };
        let isolated = (humanoid_state & 0x20) != 0;
        roots.push(DecodedPhysicsRoot {
            guid,
            humanoid_state,
            isolated,
            position,
            rotation,
            linear_velocity,
            angular_velocity,
            world_space: world_ref.is_none(),
            reference_guid: world_ref,
        });
        if !isolated {
            match read_wire_guid(&mut reader) {
                Ok(None) => {}
                Ok(Some(_)) | Err(_) => {
                    return Ok(DecodedPhysicsPacket {
                        roots,
                        stopped_at_complex_subtree: true,
                    });
                }
            }
        }
    }
    let stopped_at_complex_subtree = !matches!(read_wire_guid(&mut reader), Ok(None));
    Ok(DecodedPhysicsPacket {
        roots,
        stopped_at_complex_subtree,
    })
}

pub(crate) fn decode_received_touches_packet(
    payload: &[u8],
) -> Result<Vec<DecodedTouchTransition>, &'static str> {
    if payload.len() > MAX_FRAME {
        return Err("touch-packet-too-large");
    }
    let mut reader = Reader::new(payload);
    if !matches!(reader.u8().map_err(|_| "empty-touch-packet")?, 134 | 189) {
        return Err("invalid-touch-packet-id");
    }
    let mut transitions = Vec::new();
    for _ in 0..=MAX_RECEIVED_TOUCH_TRANSITIONS {
        let Some(first) = read_wire_guid(&mut reader)? else {
            reader.finish().map_err(|_| "trailing-touch-packet-bytes")?;
            return Ok(transitions);
        };
        let second = read_wire_guid(&mut reader)?.ok_or("null-second-touch-participant")?;
        if first == second {
            return Err("identical-touch-participants");
        }
        let state = reader.u8().map_err(|_| "truncated-touch-state")?;
        if state > 4 {
            return Err("invalid-touch-state");
        }
        if transitions.len() >= MAX_RECEIVED_TOUCH_TRANSITIONS {
            return Err("touch-transition-batch-limit");
        }
        transitions.push(DecodedTouchTransition {
            first,
            second,
            state,
        });
    }
    Err("unterminated-touch-packet")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DecodedClusterPacket {
    pub terrain_guid: (u32, u32),
    pub streaming_sub_id: Option<u8>,
    pub streaming_extra: Option<i32>,
    pub compressed_len: u32,
    pub uncompressed_len: u32,
}

pub(crate) fn decode_received_cluster_packet(
    payload: &[u8],
) -> Result<DecodedClusterPacket, &'static str> {
    if payload.len() > MAX_FRAME {
        return Err("cluster-packet-too-large");
    }
    let mut reader = Reader::new(payload);
    if reader.u8().map_err(|_| "empty-cluster-packet")? != 141 {
        return Err("invalid-cluster-packet-id");
    }
    let terrain_guid = read_wire_guid(&mut reader)?.ok_or("null-cluster-terrain-guid")?;
    let rem = &payload[reader.position()..];
    let check_compressed_stream = |buf: &[u8]| -> Option<(u32, u32)> {
        if buf.len() < 8 {
            return None;
        }
        let comp_len = u32::from_le_bytes(buf[..4].try_into().ok()?);
        let raw_len = u32::from_le_bytes(buf[4..8].try_into().ok()?);
        if (comp_len as usize) > MAX_FRAME
            || (raw_len as usize) > 16 * 1024 * 1024
            || 8 + (comp_len as usize) != buf.len()
        {
            return None;
        }
        Some((comp_len, raw_len))
    };
    let has_zstd_magic = |buf: &[u8]| -> bool {
        buf.len() >= 12 && buf[8..12] == [0x28, 0xb5, 0x2f, 0xfd]
    };
    let non_streaming = check_compressed_stream(rem);
    let streaming_short = rem
        .first()
        .copied()
        .filter(|&sub| sub < 5)
        .and_then(|sub| check_compressed_stream(&rem[1..]).map(|lens| (sub, None, lens)));
    let streaming_ext = (rem.first() == Some(&5) && rem.len() >= 13).then(|| {
        let extra = i32::from_le_bytes(rem[1..5].try_into().expect("4-byte cluster extra"));
        check_compressed_stream(&rem[5..]).map(|lens| (5u8, Some(extra), lens))
    }).flatten();

    if let Some((comp_len, raw_len)) = non_streaming {
        let prefer_streaming = (streaming_short.is_some() && !has_zstd_magic(rem) && has_zstd_magic(&rem[1..]))
            || (streaming_ext.is_some() && !has_zstd_magic(rem) && has_zstd_magic(&rem[5..]));
        if !prefer_streaming {
            return Ok(DecodedClusterPacket {
                terrain_guid,
                streaming_sub_id: None,
                streaming_extra: None,
                compressed_len: comp_len,
                uncompressed_len: raw_len,
            });
        }
    }
    if let Some((sub, extra, (comp_len, raw_len))) = streaming_short.or(streaming_ext) {
        return Ok(DecodedClusterPacket {
            terrain_guid,
            streaming_sub_id: Some(sub),
            streaming_extra: extra,
            compressed_len: comp_len,
            uncompressed_len: raw_len,
        });
    }
    Err("invalid-cluster-bitstream-framing")
}

fn parse_u32_bounded_utf8(reader: &mut Reader<'_>) -> Result<Option<String>, &'static str> {
    let len = reader.u32().map_err(|_| "truncated-kick-string-len")? as usize;
    if len > 65_536 {
        return Err("kick-string-too-large");
    }
    let bytes = reader.take(len).map_err(|_| "truncated-kick-string")?;
    let text = std::str::from_utf8(bytes).map_err(|_| "invalid-kick-string-utf8")?;
    if text.is_empty() {
        Ok(None)
    } else {
        Ok(Some(text.chars().take(512).collect()))
    }
}

fn parse_bounded_disconnect_reason(rest: &[u8]) -> Result<Option<String>, &'static str> {
    if rest.is_empty() {
        return Ok(None);
    }
    if rest.len() > 65_536 {
        return Err("disconnect-reason-too-large");
    }
    let cap_text = |bytes: &[u8]| -> Result<Option<String>, &'static str> {
        let text = std::str::from_utf8(bytes).map_err(|_| "invalid-disconnect-reason-utf8")?;
        if text.is_empty() {
            Ok(None)
        } else {
            Ok(Some(text.chars().take(512).collect()))
        }
    };
    {
        let mut r = Reader::new(rest);
        if let Ok(len) = r.count(4096) {
            if r.remaining() == len {
                return cap_text(r.take(len).map_err(|_| "truncated-disconnect-reason")?);
            }
        }
    }
    if rest.len() >= 4 {
        let len = u32::from_le_bytes(rest[..4].try_into().expect("4-byte len")) as usize;
        if len <= 4096 && 4 + len == rest.len() {
            return cap_text(&rest[4..4 + len]);
        }
    }
    if rest.len() >= 2 {
        let len = u16::from_le_bytes(rest[..2].try_into().expect("2-byte len")) as usize;
        if len <= 4096 && 2 + len == rest.len() {
            return cap_text(&rest[2..2 + len]);
        }
    }
    {
        let mut r = Reader::new(rest);
        if let Ok(len) = r.count(4096) {
            if len > 0 && len <= r.remaining() {
                if let Ok(bytes) = r.take(len) {
                    if let Ok(parsed) = cap_text(bytes) {
                        return Ok(parsed);
                    }
                }
            }
        }
    }
    if rest.len() >= 4 {
        let len = u32::from_le_bytes(rest[..4].try_into().expect("4-byte len")) as usize;
        if (1..=4096).contains(&len) && 4 + len <= rest.len() {
            if let Ok(parsed) = cap_text(&rest[4..4 + len]) {
                return Ok(parsed);
            }
        }
    }
    if rest.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    Err("invalid-disconnect-reason-string")
}

pub(crate) fn decode_disconnect_packet(payload: &[u8]) -> Result<Value, &'static str> {
    if payload.len() > MAX_FRAME {
        return Err("disconnect-packet-too-large");
    }
    let kind = *payload.first().ok_or("empty-disconnect-packet")?;
    match kind {
        21 | 22 | 142 => {
            let (kind_name, default_code) = match kind {
                21 => ("disconnection_notification", None),
                22 => ("connection_lost", None),
                142 => ("protocol_mismatch", Some(259i32)),
                _ => unreachable!(),
            };
            if payload.len() == 1 {
                return Ok(json!({
                    "packet_id": kind,
                    "kind": kind_name,
                    "reason_code": default_code,
                    "reason": Value::Null,
                }));
            }
            if payload.len() < 5 {
                return Err("truncated-disconnect-reason-code");
            }
            let reason_code =
                i32::from_le_bytes(payload[1..5].try_into().expect("4-byte reason code"));
            let reason = parse_bounded_disconnect_reason(&payload[5..])?;
            Ok(json!({
                "packet_id": kind,
                "kind": kind_name,
                "reason_code": reason_code,
                "reason": reason,
            }))
        }
        152 | 250 => {
            if payload.len() == 1 {
                return Ok(json!({
                    "packet_id": kind,
                    "kind": "server_kick",
                    "reason_code": 267,
                    "reason": Value::Null,
                    "extra": Value::Null,
                }));
            }
            let mut r = Reader::new(&payload[1..]);
            if let Ok(message) = parse_u32_bounded_utf8(&mut r) {
                if r.remaining() == 0 {
                    return Ok(json!({
                        "packet_id": kind,
                        "kind": "server_kick",
                        "reason_code": 267,
                        "reason": message,
                        "extra": Value::Null,
                    }));
                }
                if let Ok(extra) = parse_u32_bounded_utf8(&mut r) {
                    if r.remaining() == 0 {
                        return Ok(json!({
                            "packet_id": kind,
                            "kind": "server_kick",
                            "reason_code": 267,
                            "reason": message,
                            "extra": extra,
                        }));
                    }
                }
            }
            Err("invalid-server-kick-packet")
        }
        _ => Err("invalid-disconnect-packet-id"),
    }
}

fn decode_protocol_sync_packet(payload: &[u8]) -> Result<Vec<(String, String)>, &'static str> {
    if let Ok(entries) = crate::login::feature_configuration(payload) {
        return Ok(entries);
    }
    if payload.len() < 4 || payload.len() > MAX_FRAME || payload[0] != 0x93 || payload[1] > 1 {
        return Err("feature-configuration-rejected");
    }
    let count = u16::from_le_bytes([payload[2], payload[3]]) as usize;
    let mut r = Reader::new(&payload[4..]);
    let mut entries = Vec::with_capacity(count.min(payload.len() / 4));
    for _ in 0..count {
        let key_len = r.u16().map_err(|_| "feature-configuration-rejected")? as usize;
        let key_bytes = r
            .take(key_len)
            .map_err(|_| "feature-configuration-rejected")?;
        let key = std::str::from_utf8(key_bytes).map_err(|_| "feature-configuration-rejected")?;
        let val_len = r.u16().map_err(|_| "feature-configuration-rejected")? as usize;
        let val_bytes = r
            .take(val_len)
            .map_err(|_| "feature-configuration-rejected")?;
        let val = std::str::from_utf8(val_bytes).map_err(|_| "feature-configuration-rejected")?;
        entries.push((key.to_owned(), val.to_owned()));
    }
    r.finish().map_err(|_| "feature-configuration-rejected")?;
    Ok(entries)
}

fn auxiliary_packet_name(kind: u8) -> Option<&'static str> {
    match kind {
        14 => Some("raknet_ping_probe_a"),
        15 => Some("raknet_ping_probe_b"),
        16 => Some("connection_request_accepted"),
        130 => Some("legacy_0x82"),
        135 => Some("chat_all"),
        136 => Some("chat_team"),
        137 => Some("legacy_0x89"),
        139 => Some("chat_game"),
        140 => Some("chat_whisper"),
        144 => Some("submit_ticket"),
        145 => Some("legacy_0x91"),
        154 => Some("microprofiler_dump"),
        155 => Some("challenge"),
        162..=164 | 203..=205 => Some("channel_control"),
        165 => Some("large_replicator"),
        166 | 191 => Some("aurora_input"),
        181 => Some("shuffled_data"),
        207 => Some("challenge_shuffled"),
        _ => None,
    }
}

struct ReceivedWorld {
    stage_timings: BTreeMap<&'static str, StageTiming>,
    attribute_receipts: crate::attribute_receipts::AttributeReceipts,
    archivable_receipts: crate::attribute_receipts::ArchivableReceipts,
    core: SessionCore,
    reader: ReaderId,
    acknowledged: u64,
    initial_tag: bool,
    markers: MarkerQueue,
    pings: PingCounts,
    validated_pings: Vec<PingItem>,
    player_ids: BTreeSet<String>,
    user_id: u64,
    events: u64,
    regions: u64,
    region_records: Vec<Value>,
    property_changes: u64,
    skip_decode_errors: bool,
    metadata: u64,
    property_acks: PropertyAcknowledgments,
    simulation_clock: SimulationStepClock,
    ready_property_ack: Option<PreparedPropertyAcks>,
    streaming_ready_sent: bool,
    ready_streaming_resume: Option<Vec<u8>>,
    pending_focus: Option<Vec<u8>>,
    pending_character_request: Option<Vec<u8>>,
    focus_id: u32,
    rpc: Option<RpcSession>,
    announced_players: Option<rove_client_core::rpc::AnnouncedPlayers>,
    rpc_class_parents: HashMap<String, String>,
    ready_rpc_outbound: Vec<EncodedRpcPacket>,
    remote_server_results_received: u64,
    remote_client_callback_successes: u64,
    remote_client_callback_errors: u64,
    last_client_callback_error: Option<String>,
    remote_server_errors_received: u64,
    remote_receive_error: Option<String>,
    prediction: LocalPrediction,
    own_character_children: crate::character_children::CharacterChildren,
    owned_parts: crate::owned_part_poses::OwnedPartPoses,
    ready_owned_parts: Vec<(u64, Vec<u8>, u32)>,
    ready_physics_contacts: Vec<Vec<u8>>,
    owned_part_clock: SimulationStepClock,
    prediction_started: Instant,
    physics_enabled: bool,
    physics_error: Option<&'static str>,
    last_physics_warning: Option<&'static str>,
    physics_warnings: u64,
    engine: Option<LiveRuntime>,
    engine_error: Option<String>,
    server_feature_count: Option<usize>,
    received_timestamped_packets: u64,
    last_remote_physics_timestamp_ms: Option<u64>,
    last_remote_timestamp_secondary: Option<u64>,
    malformed_aux_packets: u64,
    received_physics_packets: u64,
    received_physics_roots: u64,
    received_physics_complex_subtrees: u64,
    received_physics_remote_world_roots: u64,
    received_physics_own_root_ignored: u64,
    remote_physics_poses: BTreeMap<String, RemotePhysicsPose>,
    dirty_remote_physics_poses: BTreeMap<String, crate::live_runtime::RemotePhysicsPoseUpdate>,
    remote_physics_poses_forwarded: u64,
    received_touch_packets: u64,
    received_touch_transitions: u64,
    received_cluster_packets: u64,
    received_cluster_bytes: u64,
    received_cluster_uncompressed_bytes: u64,
    placeid_verified: Option<bool>,
    last_isr_timestamp_step: Option<u32>,
    isr_timestamp_items_received: u64,
    destroy_instance_batches_received: u64,
    destroyed_instances_received: u64,
    stream_pin_items_received: u64,
    disconnect_notification: Option<Value>,
    time_sync_frames_received: u64,
    control_frames_received: u64,
    handled_auxiliary_packets: BTreeMap<&'static str, u64>,
    unhandled_game_packets: BTreeMap<u8, u64>,
}
impl ReceivedWorld {
    fn new(user_id: u64) -> Result<Self, &'static str> {
        let core =
            SessionCore::with_limits(8, 32 * 1024 * 1024).map_err(|_| "world-init-failed")?;
        Self::with_core(core, user_id)
    }
    fn with_property_acks(
        user_id: u64,
        property_acks: PropertyAcknowledgments,
    ) -> Result<Self, &'static str> {
        let mut world = Self::new(user_id)?;
        world.property_acks = property_acks;
        world.owned_parts.python_submitted_model = std::env::var("ROVE_OWNED_PART_MODEL")
            .ok().as_deref() == Some("python-submitted");
        Ok(world)
    }
    fn with_core(mut core: SessionCore, user_id: u64) -> Result<Self, &'static str> {
        let reader = core.retain(0).map_err(|_| "world-reader-init-failed")?;
        Ok(Self {
            stage_timings: BTreeMap::new(),
            attribute_receipts: Default::default(),
            archivable_receipts: Default::default(),
            core,
            reader,
            acknowledged: 0,
            initial_tag: false,
            markers: MarkerQueue::new(),
            pings: PingCounts::default(),
            validated_pings: Vec::new(),
            player_ids: BTreeSet::new(),
            user_id,
            events: 0,
            regions: 0,
            region_records: Vec::new(),
            property_changes: 0,
            skip_decode_errors: false,
            metadata: 0,
            property_acks: PropertyAcknowledgments::new(),
            simulation_clock: SimulationStepClock::new(),
            ready_property_ack: None,
            streaming_ready_sent: false,
            ready_streaming_resume: None,
            pending_focus: None,
            pending_character_request: None,
            focus_id: 0,
            rpc: None,
            announced_players: None,
            rpc_class_parents: HashMap::new(),
            ready_rpc_outbound: Vec::new(),
            remote_server_results_received: 0,
            remote_client_callback_successes: 0,
            remote_client_callback_errors: 0,
            last_client_callback_error: None,
            remote_server_errors_received: 0,
            remote_receive_error: None,
            prediction: LocalPrediction::default(),
            own_character_children: crate::character_children::CharacterChildren::default(),
            owned_parts: crate::owned_part_poses::OwnedPartPoses::default(),
            ready_owned_parts: Vec::new(),
            ready_physics_contacts: Vec::new(),
            owned_part_clock: SimulationStepClock::new(),
            prediction_started: Instant::now(),
            physics_enabled: false,
            physics_error: None,
            last_physics_warning: None,
            physics_warnings: 0,
            engine: None,
            engine_error: None,
            server_feature_count: None,
            received_timestamped_packets: 0,
            last_remote_physics_timestamp_ms: None,
            last_remote_timestamp_secondary: None,
            malformed_aux_packets: 0,
            received_physics_packets: 0,
            received_physics_roots: 0,
            received_physics_complex_subtrees: 0,
            received_physics_remote_world_roots: 0,
            received_physics_own_root_ignored: 0,
            remote_physics_poses: BTreeMap::new(),
            dirty_remote_physics_poses: BTreeMap::new(),
            remote_physics_poses_forwarded: 0,
            received_touch_packets: 0,
            received_touch_transitions: 0,
            received_cluster_packets: 0,
            received_cluster_bytes: 0,
            received_cluster_uncompressed_bytes: 0,
            placeid_verified: None,
            last_isr_timestamp_step: None,
            isr_timestamp_items_received: 0,
            destroy_instance_batches_received: 0,
            destroyed_instances_received: 0,
            stream_pin_items_received: 0,
            disconnect_notification: None,
            time_sync_frames_received: 0,
            control_frames_received: 0,
            handled_auxiliary_packets: BTreeMap::new(),
            unhandled_game_packets: BTreeMap::new(),
        })
    }
    #[allow(dead_code)]
    fn ingest(&mut self, payload: &[u8]) -> Result<Vec<Vec<u8>>, &'static str> {
        let now = self.simulation_clock.last_ms.unwrap_or(0);
        self.ingest_at(payload, now)
    }
    #[allow(dead_code)]
    fn ingest_received(&mut self, message: &Incoming) -> Result<Vec<Vec<u8>>, &'static str> {
        self.ingest_received_payload(&message.payload)
    }
    fn ingest_received_payload(&mut self, payload: &[u8]) -> Result<Vec<Vec<u8>>, &'static str> {
        // Receive timestamps describe separate network queues, not the order
        // in which this world owner processes them. Python samples its local
        // simulation clock for property ACKs; preserve receive time for pings.
        let local_clock_word = self.prediction_started.elapsed().as_millis() as u32;
        self.ingest_at(payload, local_clock_word)
    }
    fn route_packet(
        &mut self,
        application: u8,
        channel: u32,
        payload: &[u8],
    ) -> Result<Vec<Vec<u8>>, &'static str> {
        let kind = *payload.first().ok_or("empty-game-packet")?;
        match application {
            0 => {
                self.control_frames_received = self.control_frames_received.saturating_add(1);
                *self.handled_auxiliary_packets.entry("app0_control").or_default() += 1;
                Ok(vec![])
            }
            6 => {
                self.time_sync_frames_received = self.time_sync_frames_received.saturating_add(1);
                *self
                    .handled_auxiliary_packets
                    .entry("app6_time_sync")
                    .or_default() += 1;
                Ok(vec![])
            }
            4 => {
                if kind == 0x1b {
                    if payload.len() < 18 {
                        self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
                        return Ok(vec![]);
                    }
                    let remote_ts_ms =
                        u64::from_le_bytes(payload[1..9].try_into().expect("8-byte timestamp"));
                    let standard_inner = payload[17];
                    let is_known_inner = |id: u8| {
                        matches!(
                            id,
                            129 | 131 | 132 | 133 | 134 | 141 | 151 | 161 | 176 | 181 | 189 | 231
                        )
                    };
                    if standard_inner == 0x1b {
                        self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
                        return Ok(vec![]);
                    }
                    if !is_known_inner(standard_inner)
                        && matches!(payload[9], 133 | 231 | 134 | 189)
                    {
                        let secondary = u64::from_le_bytes(
                            payload[10..18].try_into().expect("8-byte swapped secondary"),
                        );
                        let mut swapped_inner = Vec::with_capacity(1 + payload.len() - 18);
                        swapped_inner.push(payload[9]);
                        swapped_inner.extend_from_slice(&payload[18..]);
                        self.received_timestamped_packets =
                            self.received_timestamped_packets.saturating_add(1);
                        self.last_remote_physics_timestamp_ms = Some(remote_ts_ms);
                        self.last_remote_timestamp_secondary = Some(secondary);
                        return self.route_app4_inner(channel, &swapped_inner, Some(remote_ts_ms));
                    }
                    let secondary =
                        u64::from_le_bytes(payload[9..17].try_into().expect("8-byte secondary"));
                    self.received_timestamped_packets =
                        self.received_timestamped_packets.saturating_add(1);
                    self.last_remote_physics_timestamp_ms = Some(remote_ts_ms);
                    self.last_remote_timestamp_secondary = Some(secondary);
                    return self.route_app4_inner(channel, &payload[17..], Some(remote_ts_ms));
                }
                self.route_app4_inner(channel, payload, None)
            }
            _ => {
                *self.unhandled_game_packets.entry(kind).or_default() += 1;
                Ok(vec![])
            }
        }
    }
    fn route_app4_inner(
        &mut self,
        channel: u32,
        payload: &[u8],
        remote_ts_ms: Option<u64>,
    ) -> Result<Vec<Vec<u8>>, &'static str> {
        let kind = *payload.first().ok_or("empty-game-packet")?;
        match (channel, kind) {
            (_, 147) => {
                let config = decode_protocol_sync_packet(payload)?;
                let legacy_pv = config
                    .iter()
                    .rev()
                    .find(|(name, _)| name == "DebugAdaptivePVCompressor")
                    .is_some_and(|(_, value)| {
                        value.eq_ignore_ascii_case("false") || value == "0"
                    });
                self.core.set_instance_state_legacy_pv(legacy_pv);
                self.server_feature_count = Some(config.len());
                Ok(vec![])
            }
            (_, 132 | 176) => {
                let normalized: Option<[u8; 5]> = (payload.len() == 5).then(|| {
                    [132, payload[1], payload[2], payload[3], payload[4]]
                });
                if self.core.scope().is_some() {
                    let Some(marker_payload) = normalized.as_ref() else {
                        return Err("marker-rejected");
                    };
                    self.marker(marker_payload)
                } else {
                    if normalized
                        .as_ref()
                        .is_none_or(|buf| rove_client_core::replication_out::marker_reply(buf).is_err())
                    {
                        self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
                    } else {
                        *self
                            .handled_auxiliary_packets
                            .entry("marker_before_globals")
                            .or_default() += 1;
                    }
                    Ok(vec![])
                }
            }
            (3, 131) if self.core.scope().is_none() => {
                let counts = PingCounts::from_packet(payload)?;
                match decode_ping_packet(payload) {
                    Ok(items) => self.validated_pings.extend(items),
                    Err(crate::ping_responder::PingCodecError::InvalidFlags(_)) => {}
                    Err(_) => return Err("ping-packet-rejected"),
                }
                self.pings.requests += counts.requests;
                self.pings.responses += counts.responses;
                self.pings.unsupported += counts.unsupported;
                Ok(vec![])
            }
            (_, 129 | 151 | 131 | 161) => self.ingest_received_payload(payload),
            (_, 133 | 231) => {
                self.observe_physics_packet(payload, remote_ts_ms);
                Ok(vec![])
            }
            (_, 134 | 189) => {
                self.observe_touches_packet(payload);
                Ok(vec![])
            }
            (_, 21 | 22 | 142 | 152 | 250) => {
                self.observe_disconnect_packet(payload);
                Ok(vec![])
            }
            (_, 146) => {
                self.observe_placeid_verification_packet(payload);
                Ok(vec![])
            }
            (_, 141) => {
                self.observe_cluster_packet(payload);
                Ok(vec![])
            }
            (_, kind) if auxiliary_packet_name(kind).is_some() => {
                let name = auxiliary_packet_name(kind).expect("checked above");
                let invalid_len = payload.len() > MAX_FRAME
                    || (matches!(kind, 14 | 15) && payload.len() != 5)
                    || (kind == 165 && payload.len() < 2);
                if invalid_len {
                    self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
                } else {
                    *self.handled_auxiliary_packets.entry(name).or_default() += 1;
                }
                Ok(vec![])
            }
            (_, kind) => {
                *self.unhandled_game_packets.entry(kind).or_default() += 1;
                Ok(vec![])
            }
        }
    }
    fn flush_remote_physics_poses(&mut self) {
        if self.dirty_remote_physics_poses.is_empty() {
            return;
        }
        let Some(engine) = self.engine.as_mut() else {
            self.dirty_remote_physics_poses.clear();
            return;
        };
        let batch: Vec<_> = std::mem::take(&mut self.dirty_remote_physics_poses)
            .into_values()
            .collect();
        let count = batch.len() as u64;
        if engine.queue_remote_physics_poses(batch).is_ok() {
            self.remote_physics_poses_forwarded =
                self.remote_physics_poses_forwarded.saturating_add(count);
        }
    }
    fn observe_physics_packet(&mut self, payload: &[u8], remote_ts_ms: Option<u64>) {
        let Ok(decoded) = decode_received_physics_packet(payload) else {
            self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
            return;
        };
        self.received_physics_packets = self.received_physics_packets.saturating_add(1);
        self.received_physics_roots = self
            .received_physics_roots
            .saturating_add(decoded.roots.len() as u64);
        if decoded.stopped_at_complex_subtree {
            self.received_physics_complex_subtrees =
                self.received_physics_complex_subtrees.saturating_add(1);
        }
        let Some(view) = self.core.world_view() else {
            return;
        };
        let local_scope = self.core.scope();
        let parents_ref = (!self.rpc_class_parents.is_empty()).then_some(&self.rpc_class_parents);
        let (own_char, own_root) = self
            .local_player()
            .ok()
            .flatten()
            .and_then(|player_id| locate_character(&view, &player_id))
            .map(|char_id| {
                let kids = self.own_character_children.get(&view, &char_id);
                let root_id = locate_character_root(&view, &char_id, kids, parents_ref);
                (Some(char_id), root_id)
            })
            .unwrap_or((None, None));
        for root in decoded.roots {
            let node_id = format!("{}:{}", root.guid.0, root.guid.1);
            if view.class_name(&node_id).is_none() {
                continue;
            }
            let is_own_character_part = own_root.as_deref() == Some(node_id.as_str())
                || own_char
                    .as_deref()
                    .is_some_and(|c| is_descendant_of_view(&view, &node_id, c));
            let is_locally_owned = local_scope.is_some_and(|scope| {
                view.get_property(&node_id, "NetworkOwnerV3")
                    .and_then(|v| v.as_f64())
                    == Some(scope as f64)
            });
            if is_own_character_part || is_locally_owned {
                self.received_physics_own_root_ignored =
                    self.received_physics_own_root_ignored.saturating_add(1);
                continue;
            }
            self.received_physics_remote_world_roots =
                self.received_physics_remote_world_roots.saturating_add(1);
            let pose = RemotePhysicsPose {
                position: root.position,
                linear_velocity: root.linear_velocity,
                angular_velocity: root.angular_velocity,
                humanoid_state: root.humanoid_state,
                isolated: root.isolated,
                world_space: root.world_space,
                remote_timestamp_ms: remote_ts_ms,
            };
            if let Some(existing) = self.remote_physics_poses.get_mut(&node_id) {
                *existing = pose;
            } else if self.remote_physics_poses.len() < MAX_TRACKED_REMOTE_PHYSICS_ROOTS {
                self.remote_physics_poses.insert(node_id.clone(), pose);
            }
            if self.engine.is_some() {
                let update = crate::live_runtime::RemotePhysicsPoseUpdate {
                    id: node_id.clone(),
                    position: root.position,
                    rotation: root.rotation,
                    linear_velocity: root.linear_velocity,
                    angular_velocity: root.angular_velocity,
                    reference_id: root
                        .reference_guid
                        .map(|(scope, index)| format!("{scope}:{index}")),
                };
                if let Some(existing) = self.dirty_remote_physics_poses.get_mut(&node_id) {
                    *existing = update;
                } else if self.dirty_remote_physics_poses.len() < MAX_DIRTY_REMOTE_PHYSICS_POSES {
                    self.dirty_remote_physics_poses.insert(node_id, update);
                }
            }
        }
        drop(view);
        self.flush_remote_physics_poses();
    }
    fn observe_touches_packet(&mut self, payload: &[u8]) {
        match decode_received_touches_packet(payload) {
            Ok(transitions) => {
                self.received_touch_packets = self.received_touch_packets.saturating_add(1);
                self.received_touch_transitions = self
                    .received_touch_transitions
                    .saturating_add(transitions.len() as u64);
            }
            Err(_) => {
                self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
            }
        }
    }
    fn observe_cluster_packet(&mut self, payload: &[u8]) {
        match decode_received_cluster_packet(payload) {
            Ok(cluster) => {
                self.received_cluster_packets = self.received_cluster_packets.saturating_add(1);
                self.received_cluster_bytes =
                    self.received_cluster_bytes.saturating_add(payload.len() as u64);
                self.received_cluster_uncompressed_bytes = self
                    .received_cluster_uncompressed_bytes
                    .saturating_add(u64::from(cluster.uncompressed_len));
                *self.handled_auxiliary_packets.entry("cluster").or_default() += 1;
            }
            Err(_) => {
                self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
            }
        }
    }
    fn observe_placeid_verification_packet(&mut self, payload: &[u8]) {
        if payload.len() != 2 || payload[0] != 146 || payload[1] > 1 {
            self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
            return;
        }
        let verified = payload[1] != 0;
        self.placeid_verified = Some(verified);
        *self
            .handled_auxiliary_packets
            .entry("placeid_verification")
            .or_default() += 1;
        if !verified {
            self.disconnect_notification = Some(json!({
                "packet_id": 146,
                "kind": "placeid_verification_failed",
                "reason_code": 263,
                "reason": Value::Null,
            }));
        }
    }
    fn observe_disconnect_packet(&mut self, payload: &[u8]) {
        let kind = payload.first().copied().unwrap_or(0);
        let (name, default_code) = match kind {
            21 => ("disconnection_notification", None),
            22 => ("connection_lost", None),
            142 => ("protocol_mismatch", Some(259i32)),
            152 | 250 => ("server_kick", Some(267i32)),
            _ => ("disconnect_reason", None),
        };
        *self.handled_auxiliary_packets.entry(name).or_default() += 1;
        match decode_disconnect_packet(payload) {
            Ok(notification) => {
                self.disconnect_notification = Some(notification);
            }
            Err(_) => {
                self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
                let reason_code = default_code.or_else(|| {
                    (payload.len() >= 5)
                        .then(|| i32::from_le_bytes(payload[1..5].try_into().expect("4-byte code")))
                });
                self.disconnect_notification = Some(json!({
                    "packet_id": kind,
                    "kind": name,
                    "reason_code": reason_code,
                    "reason": Value::Null,
                }));
            }
        }
    }
    fn ingest_at(
        &mut self,
        payload: &[u8],
        local_clock_word: u32,
    ) -> Result<Vec<Vec<u8>>, &'static str> {
        self.ready_property_ack = None;
        self.ready_streaming_resume = None;
        self.ready_rpc_outbound.clear();
        let stage = Instant::now();
        if let Some(engine) = self.engine.as_ref() {
            engine.wait_for_update_capacity().map_err(|_| "engine-update-owner-stopped")?;
        }
        self.stage_timings.entry("vm_capacity").or_default().observe(stage);
        let stage = Instant::now();
        let previous = self.engine.as_ref().and_then(|_| self.core.world_view());
        let accepted = if payload.first() == Some(&161) {
            let Some(accepted) = self.core.ingest_instance_state(payload)
                .map_err(|_e| {
                    if let Ok(dir) = std::env::var("ROVE_DUMP_BAD_PACKETS") {
                        static ISR_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                        let n = ISR_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let _ = std::fs::write(std::path::Path::new(&dir).join(format!("isr-{}.bin", n)), payload);
                    }
                    "instance-state-commit-failed"
                })? else {
                    if let Ok(dir) = std::env::var("ROVE_DUMP_BAD_PACKETS") {
                        static ISR_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                        let n = ISR_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if n < 40 {
                            let _ = std::fs::write(std::path::Path::new(&dir).join(format!("isr-{}.bin", n)), payload);
                        }
                    }
                    return Ok(vec![]);
                };
            accepted
        } else {
            if let Ok(dir) = std::env::var("ROVE_DUMP_OK_PACKETS") {
                static DUMP_OK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let n = DUMP_OK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let path = std::path::Path::new(&dir).join(format!("ok-{}.bin", n));
                let _ = std::fs::write(&path, payload);
            }
            match self.core.ingest(payload) {
                Ok(accepted) => accepted,
                Err(e) if self.skip_decode_errors => {
                    if let Ok(dir) = std::env::var("ROVE_DUMP_BAD_PACKETS") {
                        static DUMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                        let n = DUMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let path = std::path::Path::new(&dir).join(format!("bad-{}.bin", n));
                        let _ = std::fs::write(&path, payload);
                        eprintln!("packet dumped: {} ({} bytes): {e}", path.display(), payload.len());
                    }
                    return Ok(vec![]);
                }
                Err(_) if self.skip_decode_errors => {
                    return Ok(vec![]);
                }
                Err(_) => return Err("world-packet-rejected"),
            }
        };
        self.stage_timings.entry("decode_commit").or_default().observe(stage);
        let stage = Instant::now();
        let sequence = match accepted {
            IngestOutcome::SchemaInstalled { .. } => return Ok(vec![]),
            IngestOutcome::GlobalsCommitted {
                packet_sequence, ..
            } => {
                let view = self.core.world_view().ok_or("world-view-unavailable")?;
                let scope = self.core.scope().ok_or("remote-session-scope-missing")?;
                self.announced_players =
                    rove_client_core::rpc::AnnouncedPlayers::from_globals(scope, &view)
                        .map_err(|_| "global-players-service-invalid")?;
                packet_sequence
            }
            IngestOutcome::ReplicationCommitted {
                packet_sequence, ..
            } => packet_sequence,
        };
        let entries = self
            .core
            .read_after(self.reader, self.acknowledged, 1)
            .map_err(|_| "world-receipt-unavailable")?;
        let entry = entries
            .first()
            .filter(|entry| entry.sequence == sequence)
            .ok_or("world-receipt-order-invalid")?;
        self.observe(&entry.value)?;
        self.simulation_clock.advance(local_clock_word)?;
        let schema = self.core.schema().ok_or("world-schema-unavailable")?;
        let view = self.core.world_view().ok_or("world-view-unavailable")?;
        self.property_acks
            .observe(
                schema,
                &view,
                &entry.value.property_changes,
                self.simulation_clock.step,
            )
            .map_err(|_| "property-acknowledgement-rejected")?;
        self.ready_property_ack = self
            .property_acks
            .prepare(&view)
            .map_err(|_| "property-acknowledgement-prepare-failed")?;
        self.ready_streaming_resume = self.prepare_streaming_resume()?;
        self.stage_timings.entry("receipt_observers").or_default().observe(stage);
        let stage = Instant::now();
        if self.engine.is_some() {
            let local_player = self.local_player()?;
            if let Err(error) = self.engine.as_mut().unwrap().observe(
                &self.core,
                previous,
                &entry.value,
                self.initial_tag,
                local_player,
            ) {
                // A skipped upstream packet can leave the engine referencing
                // a node it never saw. Keep the session alive; the world is
                // already committed and acknowledgements stay valid.
                self.engine_error = Some(error);
            }
            self.flush_remote_physics_poses();
        }
        self.stage_timings.entry("vm_enqueue").or_default().observe(stage);
        let stage = Instant::now();
        self.process_remote(&entry.value)?;
        self.stage_timings.entry("remote_dispatch").or_default().observe(stage);
        // Acknowledgement releases the canonical receipt only after the
        // optional VM mailbox owns its normalized ordered update.
        self.core
            .acknowledge(self.reader, sequence)
            .map_err(|_| "world-receipt-ack-failed")?;
        self.acknowledged = sequence;
        // Session consumers and VM delivery have completed successfully.
        drop(entries);
        crate::memory_maintenance::between_batches();
        Ok(self.flush_markers())
    }
    fn process_remote(&mut self, record: &SessionRecord) -> Result<(), &'static str> {
        if self.rpc.is_none() {
            let Some(player) = self.local_player()? else {
                return Ok(());
            };
            let scope = self.core.scope().ok_or("remote-session-scope-missing")?;
            self.core.set_remote_success_variants_preserved(true);
            let mut rpc =
                RpcSession::new(scope, self.user_id, parse_instance_guid(&player)?, 0x100000)
                    .map_err(|_| "remote-session-init-failed")?;
            if let Some(proof) = self.announced_players.clone() {
                rpc.retain_announced_players(proof)
                    .map_err(|_| "global-players-service-invalid")?;
            }
            self.rpc = Some(rpc);
        }
        let active = match self.engine.as_mut() {
            Some(engine) => engine
                .active_remote_server_requests()
                .map_err(|_| "remote-state-unavailable")?,
            None => std::collections::HashSet::new(),
        };
        let scope = self.core.scope().ok_or("remote-session-scope-missing")?;
        let schema = self.core.schema().ok_or("world-schema-unavailable")?;
        let view = self.core.world_view().ok_or("world-view-unavailable")?;
        let rpc = self.rpc.as_mut().ok_or("remote-session-missing")?;
        let results = rpc
            .observe_record(scope, schema, &view, record, &active)
            .map_err(|error| {
                self.remote_receive_error = Some(error.to_string());
                "remote-request-rejected"
            })?;
        self.remote_server_results_received += results.len() as u64;
        self.remote_server_errors_received +=
            results.iter().filter(|result| !result.ok).count() as u64;
        if let Some(engine) = self.engine.as_mut() {
            engine
                .queue_remote_server_results(
                    results.into_iter().map(remote_result_to_value).collect(),
                )
                .map_err(|_| "remote-result-queue-rejected")?;
        }
        self.flush_rpc_outbound()
    }

    fn advance_prediction(&mut self) -> Result<Option<PredictionFrame>, &'static str> {
        // Session still handshaking (before schema, globals scope, or initial world):
        // return cleanly without draining movement intents or bricking physics_error.
        if self.core.scope().is_none()
            || self.core.schema().is_none()
            || self.core.world_view().is_none()
        {
            return Ok(None);
        }
        let player = match self.local_player() {
            Ok(Some(player)) => player,
            Ok(None) => return Ok(None),
            Err(reason) => {
                self.last_physics_warning = Some(reason);
                self.physics_warnings = self.physics_warnings.saturating_add(1);
                return Ok(None);
            }
        };
        let intents = match self.engine.as_mut() {
            Some(engine) => engine
                .take_movement_intents()
                .map_err(|_| "movement-state-unavailable")?,
            None => Vec::new(),
        };
        let Some(scope) = self.core.scope() else {
            return Ok(None);
        };
        if self.rpc_class_parents.is_empty() {
            let parents = crate::runtime_sources::load_class_parents(
                Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap(),
            )
            .map_err(|_| "physics-class-metadata-unavailable")?;
            self.rpc_class_parents =
                serde_json::from_value(parents).map_err(|_| "remote-class-metadata-invalid")?;
        }
        let Some(view) = self.core.world_view() else {
            return Ok(None);
        };
        // Character/ownership checks below use cached own bindings. Avoid a
        // whole-world Humanoid search on every physics tick.
        self.owned_parts.observe(&intents);
        let now_ms = self.prediction_started.elapsed().as_millis() as u32;
        if self.owned_part_clock.advance(now_ms).is_err() {
            self.owned_part_clock.last_ms = Some(now_ms);
        }
        self.ready_owned_parts.clear();
        let Some(schema) = self.core.schema() else {
            return Ok(None);
        };
        let stage = Instant::now();
        let simulated = self.owned_parts.advance(
            &view,
            &self.rpc_class_parents,
            scope,
            self.core.instance_state_report()["legacy_pv_enabled"].as_bool() == Some(true),
            self.prediction_started.elapsed().as_secs_f64(),
        );
        self.stage_timings
            .entry("owned_prediction")
            .or_default()
            .observe(stage);
        self.ready_physics_contacts = simulated.contacts;
        for part in simulated.parts {
            match crate::isr_sender::record(schema, &view, &part) {
                Ok(record) => {
                    self.ready_owned_parts
                        .push((part.id, record, self.owned_part_clock.step));
                }
                Err(reason) => {
                    self.owned_parts.reject(reason);
                    continue;
                }
            }
        }
        let region_received = locate_character(&view, &player)
            .and_then(|char_id| {
                let kids = self.own_character_children.get(&view, &char_id);
                locate_character_root(&view, &char_id, kids, Some(&self.rpc_class_parents))
            })
            .and_then(|root| {
                root_position(&view, &root).map(|position| {
                    // A received root pose is sufficient evidence to simulate
                    // locally; region coverage is advisory (servers often stream
                    // regions that do not contain the spawn cell yet).
                    let _ = position;
                    crate::received_world_ready::can_simulate(&view, &root, true, self.initial_tag)
                })
            })
            .unwrap_or(false);
        let stage = Instant::now();
        let frame = match self.prediction.advance(
            &view,
            &self.rpc_class_parents,
            &player,
            self.user_id,
            scope,
            region_received,
            &intents,
            self.prediction_started.elapsed().as_secs_f64(),
        ) {
            Ok(frame) => frame,
            Err(_) => {
                // Reset transient invalid/stale simulator state instead of
                // permanently disabling character physics for the session.
                self.prediction = LocalPrediction::default();
                self.last_physics_warning = Some("local-prediction-failed");
                self.physics_warnings = self.physics_warnings.saturating_add(1);
                return Err("local-prediction-failed");
            }
        };
        self.stage_timings
            .entry("character_prediction")
            .or_default()
            .observe(stage);
        if let (Some(engine), Some(feedback)) = (self.engine.as_mut(), self.prediction.feedback()) {
            engine
                .queue_physics_feedback(view.sequence(), feedback)
                .map_err(|_| "physics-feedback-queue-failed")?;
        }
        Ok(frame)
    }

    fn flush_rpc_outbound(&mut self) -> Result<(), &'static str> {
        if self.rpc.is_none() {
            return Ok(());
        }
        let scope = self.core.scope().ok_or("remote-session-scope-missing")?;
        let schema = self.core.schema().ok_or("world-schema-unavailable")?;
        let view = self.core.world_view().ok_or("world-view-unavailable")?;
        let rpc = self.rpc.as_mut().ok_or("remote-session-missing")?;
        if let Some(engine) = self.engine.as_mut() {
            for reply in engine.take_remote_client_replies() {
                rpc.queue_client_reply(scope, client_reply_from_value(&reply)?)
                    .map_err(|_| "remote-reply-rejected")?;
                if reply["ok"] == true {
                    self.remote_client_callback_successes += 1;
                } else {
                    self.remote_client_callback_errors += 1;
                    self.last_client_callback_error = reply["error"].as_str().map(|s|s.chars().take(256).collect());
                }
            }
            let mut contacts = Vec::new();
            for event in engine.take_remote_server_events() {
                if (event.get("event").is_some() || event.get("touch").is_some())
                    && self.rpc_class_parents.is_empty()
                {
                    self.rpc_class_parents = serde_json::from_value(engine.class_parents().clone())
                        .map_err(|_| "remote-class-metadata-invalid")?;
                }
                if let Some(touch) = event.get("touch") {
                    contacts.push(touch_request(touch, &view, scope, &self.rpc_class_parents)?);
                } else if event.get("event").is_some() {
                    let signal = reflected_signal_from_value(&event)?;
                    let payload =
                        encode_reflected_signal(schema, &view, &signal, &self.rpc_class_parents)
                            .map_err(|_| "remote-signal-encode-failed")?;
                    self.ready_rpc_outbound.push(EncodedRpcPacket {
                        channel: 1,
                        kind: RpcOutboundKind::ServerEvent,
                        payload,
                    });
                } else {
                    rpc.queue_server_event(scope, server_event_from_value(&event, &view)?)
                        .map_err(|_| "remote-event-rejected")?;
                }
            }
            if !contacts.is_empty() {
                let payload =
                    contact_batch(&contacts).map_err(|_| "touch-request-encode-failed")?;
                self.ready_rpc_outbound.push(EncodedRpcPacket {
                    channel: 7,
                    kind: RpcOutboundKind::TouchContact,
                    payload,
                });
            }
            let active = engine
                .active_remote_server_requests()
                .map_err(|_| "remote-state-unavailable")?;
            for call in engine
                .take_remote_server_calls()
                .map_err(|_| "remote-state-unavailable")?
            {
                let request_id = call["request_id"].as_u64();
                if request_id.is_some_and(|id| active.contains(&id)) {
                    rpc.queue_server_call(scope, server_call_from_value(&call)?)
                        .map_err(|_| "remote-call-rejected")?;
                }
            }
        }
        let mut transport = EncodedRpcOutbound::default();
        rpc.drain_outbound(
            scope,
            schema,
            &view,
            self.core.world_sequence().unwrap_or(0),
            &mut transport,
            16,
        )
        .map_err(|_| "remote-reply-encode-failed")?;
        self.ready_rpc_outbound.append(&mut transport.payloads);
        Ok(())
    }

    fn observe(&mut self, record: &SessionRecord) -> Result<(), &'static str> {
        if record.pings.len() > crate::ping_responder::MAX_PING_ITEMS {
            return Err("committed-ping-batch-limit");
        }
        let mut pings = Vec::with_capacity(record.pings.len());
        for ping in &record.pings {
            let kind = ping["kind"]
                .as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .filter(|k| matches!(*k, 5 | 6))
                .ok_or("invalid-committed-ping")?;
            let flags = ping["flags"]
                .as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .filter(|f| *f <= 0x1f)
                .ok_or("invalid-committed-ping")?;
            if flags & !5 == 0 {
                pings.push(PingItem::from_record(ping).map_err(|_| "invalid-committed-ping")?);
            } else {
                let timestamp = ping["timestamp"].as_u64().ok_or("invalid-committed-ping")?;
                let first_word = ping["first_word"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or("invalid-committed-ping")?;
                let trailer = ping["trailer_words"]
                    .as_array()
                    .filter(|a| a.len() == 2)
                    .ok_or("invalid-committed-ping")?;
                let t0 = trailer[0]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or("invalid-committed-ping")?;
                let t1 = trailer[1]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or("invalid-committed-ping")?;
                let unreliable = ping["unreliable"]
                    .as_bool()
                    .ok_or("invalid-committed-ping")?;
                let synthetic = if kind == 6 || flags & 1 != 0 {
                    json!({
                        "kind": 6,
                        "flags": 0,
                        "timestamp": timestamp,
                        "first_word": first_word,
                        "reply_words": [],
                        "trailer_words": [t0, t1],
                        "unreliable": unreliable,
                        "extra_word": Value::Null,
                    })
                } else {
                    json!({
                        "kind": 5,
                        "flags": 4,
                        "timestamp": timestamp,
                        "first_word": first_word,
                        "reply_words": [],
                        "trailer_words": [t0, t1],
                        "unreliable": unreliable,
                        "extra_word": 0u32,
                    })
                };
                pings.push(
                    PingItem::from_record(&synthetic).map_err(|_| "invalid-committed-ping")?,
                );
            }
        }
        self.initial_tag |= record.tags.contains(&13);
        for ping in &record.pings {
            self.pings.observe(
                ping["kind"].as_u64().ok_or("invalid-committed-ping")? as u8,
                ping["flags"].as_u64().ok_or("invalid-committed-ping")? as u8,
            );
        }
        if let Some(actions) = record.world_delta.lifecycle_actions() {
            for action in actions {
                self.attribute_receipts.observe(action);
                if let Some(id) = action["id"].as_str() {
                    match action["kind"].as_str() {
                        Some("create") if action["node"]["class_name"] == "Player" => {
                            if self.player_ids.len() >= 1024 && !self.player_ids.contains(id) {
                                return Err("player-index-limit");
                            }
                            self.player_ids.insert(id.to_owned());
                        }
                        Some("remove") => {
                            self.player_ids.remove(id);
                            self.remote_physics_poses.remove(id);
                            self.dirty_remote_physics_poses.remove(id);
                        }
                        _ => {}
                    }
                }
            }
        }
        let mut pinned_regions: Vec<Value> = Vec::new();
        for meta in &record.metadata {
            match meta.get("kind").and_then(Value::as_str) {
                Some("guid_batch") => {
                    self.destroy_instance_batches_received =
                        self.destroy_instance_batches_received.saturating_add(1);
                    let destroyed = meta
                        .get("keys")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len) as u64;
                    self.destroyed_instances_received =
                        self.destroyed_instances_received.saturating_add(destroyed);
                }
                Some("server_step") => {
                    if let Some(step_i64) = meta.get("value").and_then(Value::as_i64) {
                        let step = (step_i64 as i32) as u32;
                        self.isr_timestamp_items_received =
                            self.isr_timestamp_items_received.saturating_add(1);
                        if self
                            .last_isr_timestamp_step
                            .is_none_or(|prev| (step.wrapping_sub(prev) as i32) > 0)
                        {
                            self.last_isr_timestamp_step = Some(step);
                        }
                    }
                }
                Some("stream_pin") => {
                    self.stream_pin_items_received =
                        self.stream_pin_items_received.saturating_add(1);
                    if let Some(regions) = meta.get("regions").and_then(Value::as_array) {
                        pinned_regions.extend(regions.iter().cloned());
                    }
                }
                _ => {}
            }
        }
        let new_region_count = record.regions.len().saturating_add(pinned_regions.len());
        if self.region_records.len().saturating_add(new_region_count) > 100_000 {
            return Err("streaming-region-history-limit");
        }
        let had_regions = self.regions;
        self.region_records.extend(record.regions.clone());
        self.region_records.extend(pinned_regions);
        self.events += record.events.len() as u64;
        self.regions += new_region_count as u64;
        self.property_changes += record.property_changes.len() as u64;
        self.metadata += record.metadata.len() as u64;
        // Without a focus the streamer has no idea what to send, so the
        // spawn region never materializes. Echo the latest region center
        // back with a generous radius until the character arrives.
        if new_region_count != 0 || (had_regions == 0 && self.regions != 0) {
            if let Some(center) = self
                .region_records
                .iter()
                .rev()
                .find_map(|region| region["coordinate"].as_array())
                .filter(|values| values.len() == 3)
            {
                // Region coordinates are 64-stud cell indices; focus centers
                // are world studs, so use the cell center in studs.
                let to_f32 = |index: usize| {
                    (center[index].as_f64().unwrap_or(0.0) * 64.0 + 32.0) as f32
                };
                self.focus_id = self.focus_id.wrapping_add(1);
                if let Ok(packet) = replication_focus(
                    self.focus_id,
                    [to_f32(0), to_f32(1), to_f32(2)],
                    512.0,
                    4000,
                ) {
                    self.pending_focus = Some(packet);
                }
            }
        }
        for change in &record.property_changes {
            let Some(id) = change["id"].as_str() else { continue; };
            let Some(index) = change["property_index"].as_u64() else { continue; };
            let Some(property) = self.core.schema().and_then(|schema| schema.properties.get(index as usize)) else { continue; };
            if matches!(property.name.as_str(), "Archivable" | "archivable") {
                let value = self.core.world_view().and_then(|view| view.get_property(id, &property.name));
                self.archivable_receipts.observe(id, record.world_sequence, value.as_ref());
            }
        }
        self.validated_pings.extend(pings);
        self.own_character_children
            .observe(record.world_sequence, record.world_delta.lifecycle_actions());
        self.prediction.observe_replication(record);
        self.owned_parts.observe_replication(record);
        Ok(())
    }
    fn marker(&mut self, payload: &[u8]) -> Result<Vec<Vec<u8>>, &'static str> {
        if self.core.scope().is_none() {
            return Err("marker-before-globals");
        }
        self.markers.add(payload).map_err(|_| "marker-rejected")?;
        Ok(self.flush_markers())
    }
    fn flush_markers(&mut self) -> Vec<Vec<u8>> {
        self.markers.drain(MarkerReadiness {
            client_scope_received: self.core.scope().is_some(),
            initial_world_tag_received: self.initial_tag,
        })
    }
    fn spawn_evidence(&self) -> Result<SpawnEvidence, &'static str> {
        let player_id = match self.local_player() {
            Ok(Some(player_id)) => player_id,
            Ok(None) | Err("ambiguous-session-player") => return Ok(SpawnEvidence::default()),
            Err(error) => return Err(error),
        };
        let schema = self.core.schema().ok_or("world-schema-unavailable")?;
        let view = self.core.world_view().ok_or("world-view-unavailable")?;
        Ok(evaluate_spawn_evidence(
            schema,
            &view,
            player_id,
            &self.region_records,
        ))
    }

    #[allow(dead_code)]
    fn pending_sets_count(&self) -> usize {
        0
    }

    fn prepare_streaming_resume(&mut self) -> Result<Option<Vec<u8>>, &'static str> {
        if self.streaming_ready_sent {
            return Ok(None);
        }
        let evidence = self.spawn_evidence()?;
        // Streaming servers deliver the character only after the client
        // acknowledges the spawn region, so the handshake must not wait for
        // the character itself (chicken-and-egg on streaming places). Any
        // received region proves streaming has begun; a resolved character
        // (including the name fallback) proves it too, because some servers
        // never publish regions before the ack.
        let region_known = evidence.spawn_region_received
            || self.regions > 0
            || evidence.player_spawned
            || evidence.character_resolved;
        if !region_known {
            return Ok(None);
        }
        let Some(player) = evidence.player_id else {
            return Ok(None);
        };
        let property = evidence
            .pause_property_id
            .ok_or("gameplay-pause-property-unavailable")?;
        let payload = streaming_ready(
            parse_instance_guid(&player)?,
            property,
            9,
            StreamingEvidence {
                player_spawned: evidence.player_spawned,
                spawn_region_received: region_known,
            },
        )
        .map_err(|_| "streaming-resume-encode-failed")?;
        self.streaming_ready_sent = true;
        // Opt-in: some servers re-send the character on this request and
        // stall spawning, so it stays off unless explicitly enabled.
        if std::env::var_os("ROVE_SEND_CHAR_REQUEST").is_some() {
            if let Ok(request) = request_character(parse_instance_guid(&player)?) {
                self.pending_character_request = Some(request);
            }
        }
        Ok(Some(payload))
    }

    fn summary(&self) -> Value {
        crate::memory_diagnostics::heap("world_before_summary");
        if std::env::var_os("ROVE_MEMORY_DIAGNOSTICS").is_some() {
            eprintln!("MEMORY_DIAG_CORE {}", self.core.storage_profile());
        }
        let view = self.core.world_view();
        let own = self.local_player().ok().flatten();
        let own_in_players = view
            .as_ref()
            .zip(own.as_deref())
            .is_some_and(|(world, id)| {
                world.parent(id).and_then(|parent| world.class_name(parent)) == Some("Players")
            });
        let character_received = view
            .as_ref()
            .zip(own.as_deref())
            .is_some_and(|(world, id)| {
                world
                    .get_property(id, "Character")
                    .and_then(|v| v["$ref"].as_str().map(str::to_owned))
                    .is_some_and(|character| world.class_name(&character) == Some("Model"))
            });
        let evidence = self.spawn_evidence().unwrap_or_default();
        let gameplay_paused = view
            .as_ref()
            .zip(own.as_deref())
            .and_then(|(world, id)| world.get_property(id, "GameplayPaused"));
        let mut report = json!({"schema_received":self.core.schema_installed(), "globals_received":self.core.scope().is_some(),
            "world_stage_timings":self.stage_timings,
            "initial_world_tag_received":self.initial_tag, "world_packets_committed":self.core.committed_packets(),
            "world_packets_rejected":self.core.rejected_packets(), "world_nodes":view.map_or(0,|v|v.node_count()),
            "property_storage":rove_client_core::property_storage::statistics(),
            "journal_records_retained":self.core.journal_stats().records,
            "own_player_parented_to_players":own_in_players,"own_character_model_received":character_received,
            "spawn_evidence_complete":evidence.player_spawned && evidence.spawn_region_received,
            "player_spawned":evidence.player_spawned,
            "spawn_region_received":evidence.spawn_region_received,
            "streaming_ready_sent":self.streaming_ready_sent,
            "server_gameplay_paused":gameplay_paused,
            "application_ping_requests_received":self.pings.requests,
            "application_ping_responses_received":self.pings.responses,
            "application_ping_requests_unsupported":self.pings.unsupported,
            "application_ping_replies_sent":0,
            "application_ping_missing_providers":["rust_session_integrity"],
            "replication_markers_pending":self.markers.len(),
            "property_acknowledgments":self.property_acks.report(),
            "simulation_clock":self.simulation_clock.report(),
            "received_property_changes":self.property_changes,
            "instance_state_replication":self.core.instance_state_report(),
            "local_prediction":self.prediction.report(),
            "owned_part_physics":self.owned_parts.report(),
            "owned_part_clock":self.owned_part_clock.report(),
            "physics_enabled":self.physics_enabled,
            "physics_error":self.physics_error,
            "remote_server_results_received":self.remote_server_results_received,
            "remote_server_errors_received":self.remote_server_errors_received,
            "remote_receive_error":self.remote_receive_error,
            "announced_players_service":self.announced_players.is_some(),
            "remote_rpc_pending":self.rpc.as_ref().map_or(0,RpcSession::pending_len),
            "unconsumed_receipts":{"remote_events":self.events,"streaming_regions":self.regions,
                "property_acknowledgements":self.property_acks.report()["pending"],"metadata":self.metadata}});
        report["last_physics_warning"] = json!(self.last_physics_warning);
        report["physics_warnings"] = json!(self.physics_warnings);
        report["remote_client_callback_successes"] = json!(self.remote_client_callback_successes);
        report["remote_client_callback_errors"] = json!(self.remote_client_callback_errors);
        report["last_client_callback_error"] = json!(self.last_client_callback_error);
        report["remote_rpc_pending_details"] = self.rpc.as_ref().map(RpcSession::pending_report).unwrap_or(Value::Null);
        report["attribute_receipts"] = self.attribute_receipts.report();
        report["archivable_receipts"] = self.archivable_receipts.report();
        report["server_feature_count"] = json!(self.server_feature_count);
        report["received_timestamped_packets"] = json!(self.received_timestamped_packets);
        report["last_remote_physics_timestamp_ms"] = json!(self.last_remote_physics_timestamp_ms);
        report["malformed_aux_packets"] = json!(self.malformed_aux_packets);
        report["received_physics_packets"] = json!(self.received_physics_packets);
        report["received_physics_roots"] = json!(self.received_physics_roots);
        report["received_physics"] = json!({
            "packets": self.received_physics_packets,
            "roots_decoded": self.received_physics_roots,
            "complex_subtrees_skipped": self.received_physics_complex_subtrees,
            "remote_world_roots_observed": self.received_physics_remote_world_roots,
            "own_root_frames_ignored": self.received_physics_own_root_ignored,
            "last_remote_timestamp_ms": self.last_remote_physics_timestamp_ms,
            "last_remote_timestamp_secondary": self.last_remote_timestamp_secondary,
            "tracked_remote_roots": self.remote_physics_poses.len(),
            "remote_poses_forwarded_to_vm": self.remote_physics_poses_forwarded,
            "latest_remote_roots": self.remote_physics_poses,
        });
        report["received_touch_packets"] = json!(self.received_touch_packets);
        report["received_touch_transitions"] = json!(self.received_touch_transitions);
        report["received_cluster_packets"] = json!(self.received_cluster_packets);
        report["received_cluster_bytes"] = json!(self.received_cluster_bytes);
        report["received_cluster_uncompressed_bytes"] =
            json!(self.received_cluster_uncompressed_bytes);
        report["placeid_verified"] = json!(self.placeid_verified);
        report["isr_timestamp_items_received"] = json!(self.isr_timestamp_items_received);
        report["last_isr_timestamp_step"] = json!(self.last_isr_timestamp_step);
        report["destroy_instance_batches_received"] =
            json!(self.destroy_instance_batches_received);
        report["destroyed_instances_received"] = json!(self.destroyed_instances_received);
        report["stream_pin_items_received"] = json!(self.stream_pin_items_received);
        report["server_disconnect_notification"] = json!(self.disconnect_notification);
        report["handled_auxiliary_packets"] = json!(self.handled_auxiliary_packets);
        report["unhandled_game_packets"] = json!(self.unhandled_game_packets);
        report
    }
    fn local_player(&self) -> Result<Option<String>, &'static str> {
        let Some(world) = self.core.world_view() else {
            return Ok(None);
        };
        let mut matches = self.player_ids.iter().filter(|id| {
            world.class_name(id) == Some("Player")
                && world.get_property(id, "UserId").and_then(|v| v.as_f64())
                    == Some(self.user_id as f64)
        });
        let result = matches.next().cloned();
        if matches.next().is_some() {
            return Err("ambiguous-session-player");
        }
        Ok(result)
    }
    fn finish_engine(&mut self) -> Option<Value> {
        self.engine.take().map(|engine| {
            let mut report = engine.finish();
            if let Some(error) = self.engine_error.take() {
                report["ok"] = json!(false);
                report["ingest_error"] = json!(error);
            }
            report
        })
    }
}

#[derive(Default)]
struct EncodedRpcOutbound {
    payloads: Vec<EncodedRpcPacket>,
}
impl RpcTransport for EncodedRpcOutbound {
    fn send(&mut self, channel: u8, payload: &[u8]) -> Result<(), String> {
        self.send_with_kind(channel, payload, RpcOutboundKind::ClientReply)
    }

    fn send_with_kind(
        &mut self,
        channel: u8,
        payload: &[u8],
        kind: RpcOutboundKind,
    ) -> Result<(), String> {
        self.payloads.push(EncodedRpcPacket {
            channel,
            kind,
            payload: payload.to_vec(),
        });
        Ok(())
    }
}

fn server_call_from_value(value: &Value) -> Result<ServerCall, &'static str> {
    let node = value["node"]
        .as_str()
        .ok_or("remote-call-node-invalid")?
        .to_owned();
    let request_id = value["request_id"]
        .as_u64()
        .filter(|id| *id > 0 && *id < (1u64 << 63))
        .ok_or("remote-call-id-invalid")?;
    let arguments = value["arguments"]
        .as_array()
        .cloned()
        .ok_or("remote-call-arguments-invalid")?;
    Ok(ServerCall {
        node,
        request_id,
        arguments,
    })
}

fn remote_result_to_value(result: RemoteResult) -> Value {
    let mut value = json!({"node":result.node,"request_id":result.request_id,"ok":result.ok});
    if result.ok {
        value["values"] = json!(result.values.unwrap_or_default());
    } else {
        value["error"] = json!(result
            .error
            .unwrap_or_else(|| "RemoteFunction failed".into()));
    }
    value
}

fn class_is_a(
    view: &rove_client_core::world::WorldView,
    node: &str,
    target: &str,
    parents: &HashMap<String, String>,
) -> bool {
    let mut class = view.class_name(node);
    for _ in 0..64 {
        let Some(current) = class else {
            return false;
        };
        if current == target {
            return true;
        }
        class = parents.get(current).map(String::as_str);
    }
    false
}

fn touch_request(
    value: &Value,
    view: &rove_client_core::world::WorldView,
    scope: u64,
    parents: &HashMap<String, String>,
) -> Result<((u32, u32), (u32, u32), bool), &'static str> {
    let object = value
        .as_object()
        .filter(|object| object.len() == 3)
        .ok_or("touch-request-invalid")?;
    let first = object["first"].as_str().ok_or("touch-first-invalid")?;
    let second = object["second"].as_str().ok_or("touch-second-invalid")?;
    let began = object["began"].as_bool().ok_or("touch-state-invalid")?;
    if first == second
        || !class_is_a(view, first, "BasePart", parents)
        || !class_is_a(view, second, "BasePart", parents)
    {
        return Err("touch-requires-distinct-base-parts");
    }
    let owned = [first, second].into_iter().any(|id| {
        view.get_property(id, "NetworkOwnerV3")
            .and_then(|value| value.as_f64())
            == Some(scope as f64)
    });
    if !owned {
        return Err("touch-requires-received-ownership");
    }
    Ok((
        parse_instance_guid(first)?,
        parse_instance_guid(second)?,
        began,
    ))
}

fn reflected_signal_from_value(value: &Value) -> Result<ReflectedSignal, &'static str> {
    let node = value["node"]
        .as_str()
        .ok_or("remote-signal-node-invalid")?
        .to_owned();
    let name = value["event"]
        .as_str()
        .filter(|name| !name.is_empty())
        .ok_or("remote-signal-name-invalid")?
        .to_owned();
    let argument_types = value["argument_types"]
        .as_array()
        .ok_or("remote-signal-types-invalid")?
        .iter()
        .map(|kind| {
            kind.as_u64()
                .and_then(|kind| u8::try_from(kind).ok())
                .ok_or("remote-signal-type-invalid")
        })
        .collect::<Result<Vec<_>, _>>()?;
    let arguments = value["arguments"]
        .as_array()
        .cloned()
        .ok_or("remote-signal-arguments-invalid")?;
    if argument_types.len() != arguments.len() {
        return Err("remote-signature-length-mismatch");
    }
    Ok(ReflectedSignal {
        node,
        name,
        argument_types,
        arguments,
    })
}

fn server_event_from_value(
    value: &Value,
    view: &rove_client_core::world::WorldView,
) -> Result<ServerEvent, &'static str> {
    let node = value["node"]
        .as_str()
        .ok_or("remote-event-node-invalid")?
        .to_owned();
    let unreliable = match view.class_name(&node) {
        Some("RemoteEvent") => false,
        Some("UnreliableRemoteEvent") => true,
        _ => return Err("remote-event-class-invalid"),
    };
    let arguments = value["arguments"]
        .as_array()
        .cloned()
        .ok_or("remote-event-arguments-invalid")?;
    Ok(ServerEvent {
        node,
        arguments,
        unreliable,
    })
}

fn client_reply_from_value(value: &Value) -> Result<ClientReply, &'static str> {
    let node = value["node"]
        .as_str()
        .ok_or("remote-reply-node-invalid")?
        .to_owned();
    let request_id = value["request_id"]
        .as_i64()
        .and_then(|id| i32::try_from(id).ok())
        .ok_or("remote-reply-id-invalid")?;
    let ok = value["ok"].as_bool().ok_or("remote-reply-status-invalid")?;
    let values = value["values"].as_array().cloned().unwrap_or_default();
    let error = value["error"].as_str().map(str::to_owned);
    if ok && value["values"].as_array().is_none() {
        return Err("remote-reply-values-invalid");
    }
    Ok(ClientReply {
        node,
        request_id,
        ok,
        values,
        error,
    })
}

#[derive(Debug, Default)]
struct SpawnEvidence {
    player_spawned: bool,
    spawn_region_received: bool,
    /// A character model for this player exists, even if it is not yet parented
    /// or fully described (streaming servers create it before the ack).
    character_resolved: bool,
    player_id: Option<String>,
    pause_property_id: Option<u16>,
}

fn is_descendant_of_view(
    view: &rove_client_core::world::WorldView,
    node_id: &str,
    ancestor_id: &str,
) -> bool {
    let mut current = view.parent(node_id);
    for _ in 0..64 {
        let Some(parent) = current else {
            return false;
        };
        if parent == ancestor_id {
            return true;
        }
        current = view.parent(parent);
    }
    false
}

fn is_character_basepart(
    view: &rove_client_core::world::WorldView,
    node_id: &str,
    parents: Option<&HashMap<String, String>>,
) -> bool {
    if let Some(parents) = parents.filter(|p| !p.is_empty()) {
        return view.class_name(node_id) != Some("Terrain")
            && class_is_a(view, node_id, "BasePart", parents);
    }
    matches!(
        view.class_name(node_id),
        Some(
            "Part"
                | "MeshPart"
                | "WedgePart"
                | "CornerWedgePart"
                | "TrussPart"
                | "SpawnLocation"
                | "UnionOperation"
                | "PartOperation"
                | "Seat"
                | "VehicleSeat"
                | "SkateboardPlatform"
        )
    )
}

/// Resolve a character's physical root part via:
/// `Humanoid.RootPart` -> `Character.PrimaryPart` -> child `"HumanoidRootPart"` -> child `"Torso"` (or `"UpperTorso"`).
fn locate_character_root(
    view: &rove_client_core::world::WorldView,
    character_id: &str,
    cached_children: Option<&[String]>,
    parents: Option<&HashMap<String, String>>,
) -> Option<String> {
    let valid_part = |candidate: &str| {
        view.parent(candidate) == Some(character_id)
            && is_character_basepart(view, candidate, parents)
    };
    let mut humanoid_id: Option<String> = None;
    let mut child_hrp: Option<String> = None;
    let mut child_torso: Option<String> = None;
    let mut child_upper_torso: Option<String> = None;

    let mut inspect_child = |id: &str| {
        if humanoid_id.is_none() && view.class_name(id) == Some("Humanoid") {
            humanoid_id = Some(id.to_owned());
        } else if is_character_basepart(view, id, parents) {
            if child_hrp.is_none() && crate::physics_properties::name_is(view, id, "HumanoidRootPart")
            {
                child_hrp = Some(id.to_owned());
            } else if child_torso.is_none() && crate::physics_properties::name_is(view, id, "Torso")
            {
                child_torso = Some(id.to_owned());
            } else if child_upper_torso.is_none()
                && crate::physics_properties::name_is(view, id, "UpperTorso")
            {
                child_upper_torso = Some(id.to_owned());
            }
        }
    };

    if let Some(children) = cached_children {
        for id in children {
            inspect_child(id);
        }
    } else {
        view.for_each_node(|node| {
            if matches!(
                node.parent(),
                rove_client_core::world::ReadOnlyField::Value(parent) if parent == character_id
            ) {
                inspect_child(node.id());
            }
        });
    }

    if let Some(hum) = humanoid_id.as_deref() {
        if let Some(root) = view
            .get_property(hum, "RootPart")
            .and_then(|v| v["$ref"].as_str().map(str::to_owned))
            .filter(|id| valid_part(id))
        {
            return Some(root);
        }
    }
    if let Some(primary) = view
        .get_property(character_id, "PrimaryPart")
        .and_then(|v| v["$ref"].as_str().map(str::to_owned))
        .filter(|id| valid_part(id))
    {
        return Some(primary);
    }
    child_hrp.or(child_torso).or(child_upper_torso)
}

/// Resolve the local player's character, falling back to a Workspace model
/// whose name matches the player when the reference has not arrived yet.
fn locate_character(
    view: &rove_client_core::world::WorldView,
    player_id: &str,
) -> Option<String> {
    if let Some(id) = view
        .get_property(player_id, "Character")
        .and_then(|value| value["$ref"].as_str().map(str::to_owned))
    {
        return Some(id);
    }
    let name = view
        .get_property(player_id, "Name")
        .and_then(|value| value.as_str().map(str::to_owned))?;
    let mut found = None;
    view.for_each_node(|node| {
        if found.is_none()
            && node.class_name() == "Model"
            && matches!(node.name(), rove_client_core::world::ReadOnlyField::Value(n) if n == name)
            && matches!(
                node.parent(),
                rove_client_core::world::ReadOnlyField::Value(parent)
                    if view.class_name(parent) == Some("Workspace")
            )
        {
            found = Some(node.id().to_owned());
        }
    });
    found
}

fn region_contains(position: [f64; 3], regions: &[Value]) -> bool {
    let coordinate = position.map(|value| (value / 64.0).floor() as i64);
    let coordinate_received = regions.iter().any(|region| {
        region["coordinate"]
            .as_array()
            .is_some_and(|values| coordinate_matches(values, coordinate))
    });
    coordinate_received
        && regions.iter().any(|region| {
            let Some(radius) = region["radius"].as_i64() else {
                return false;
            };
            if radius < 1 {
                return false;
            }
            let Some(center) = region["coordinate"].as_array() else {
                return false;
            };
            if center.len() != 3 {
                return false;
            }
            (0..3)
                .map(|axis| {
                    center[axis]
                        .as_i64()
                        .map(|value| (value - coordinate[axis]).abs())
                        .unwrap_or(i64::MAX)
                })
                .max()
                .unwrap_or(i64::MAX)
                < radius
        })
}

fn evaluate_spawn_evidence(
    schema: &rove_client_core::schema::Schema,
    view: &rove_client_core::world::WorldView,
    player_id: String,
    regions: &[Value],
) -> SpawnEvidence {
    let pause_property_id = schema
        .classes
        .iter()
        .find(|class| class.name == "Player")
        .and_then(|class| {
            schema.properties.iter().find(|property| {
                property.name == "GameplayPaused" && class.properties.contains(&property.id)
            })
        })
        .and_then(|property| u16::try_from(property.id).ok());
    let mut evidence = SpawnEvidence {
        player_id: Some(player_id.clone()),
        pause_property_id,
        ..SpawnEvidence::default()
    };
    if view.class_name(&player_id) != Some("Player") {
        trace_gate(&format!("player-class={:?}", view.class_name(&player_id)));
        return evidence;
    }
    let character_id = match locate_character(view, &player_id) {
        Some(id) => {
            evidence.character_resolved = true;
            id
        }
        None => {
            let player_name = view
                .get_property(&player_id, "Name")
                .and_then(|value| value.as_str().map(str::to_owned));
            let mut found = None;
            if let Some(name) = player_name {
                view.for_each_node(|node| {
                    if found.is_none()
                        && node.class_name() == "Model"
                        && matches!(node.name(), rove_client_core::world::ReadOnlyField::Value(n) if n == name)
                        && matches!(
                            node.parent(),
                            rove_client_core::world::ReadOnlyField::Value(parent)
                                if view.class_name(parent) == Some("Workspace")
                        )
                    {
                        found = Some(node.id().to_owned());
                    }
                });
            }
            match found {
                Some(id) => id,
                None => {
                    trace_gate("no-character-property");
                    return evidence;
                }
            }
        }
    };

    if view.class_name(&character_id) != Some("Model") {
        trace_gate(&format!("char-class={:?}", view.class_name(&character_id)));
        return evidence;
    }
    let parent_class = view
        .parent(&character_id)
        .and_then(|parent| view.class_name(parent));
    if parent_class != Some("Workspace") {
        trace_gate(&format!("char-parent={parent_class:?}"));
        return evidence;
    }
    let mut humanoid = None;
    let mut kids: Vec<String> = Vec::new();
    view.for_each_node(|node| {
        if matches!(
            node.parent(),
            rove_client_core::world::ReadOnlyField::Value(parent) if parent == character_id
        ) {
            kids.push(format!("{}:{}", node.id(), node.class_name()));
            if node.class_name() == "Humanoid" {
                humanoid = Some(node.id().to_owned());
            }
        }
    });

    let Some(humanoid_id) = humanoid else {
        trace_gate("no-humanoid");
        return evidence;
    };
    if view
        .get_property(&humanoid_id, "Health")
        .is_some_and(|health| {
            !health
                .as_f64()
                .is_some_and(|value| value.is_finite() && value > 0.0)
        })
    {
        return evidence;
    }
    let Some(root_id) = locate_character_root(view, &character_id, None, None) else {
        trace_gate("no-primary-part");
        return evidence;
    };
    let Some(position) = root_position(view, &root_id) else {
        trace_gate("no-root-position");
        return evidence;
    };
    evidence.spawn_region_received = region_contains(position, regions);
    evidence.player_spawned = true;
    evidence
}

fn trace_gate(message: &str) {
    if std::env::var_os("ROVE_SPAWN_TRACE").is_some() {
        eprintln!("SPAWN-GATE {message}");
    }
}

fn root_position(view: &rove_client_core::world::WorldView, root: &str) -> Option<[f64; 3]> {
    for key in ["ReplicationPV", "CFrame"] {
        let Some(value) = view.get_property(root, key) else {
            continue;
        };
        let Some(position) = value
            .get("$cframe")
            .and_then(|frame| frame.get("position"))
            .or_else(|| value.get("position"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        if position.len() != 3 {
            return None;
        }
        let mut out = [0.0; 3];
        for (destination, value) in out.iter_mut().zip(position) {
            *destination = value.as_f64().filter(|number| number.is_finite())?;
        }
        return Some(out);
    }
    None
}

fn coordinate_matches(values: &[Value], coordinate: [i64; 3]) -> bool {
    values.len() == 3
        && values
            .iter()
            .zip(coordinate)
            .all(|(value, expected)| value.as_i64() == Some(expected))
}

fn parse_instance_guid(id: &str) -> Result<(u32, u32), &'static str> {
    let (scope, index) = id.split_once(':').ok_or("spawn-player-guid-invalid")?;
    let scope = scope
        .parse::<u32>()
        .map_err(|_| "spawn-player-guid-invalid")?;
    let index = index
        .parse::<u32>()
        .map_err(|_| "spawn-player-guid-invalid")?;
    if scope == 0 {
        return Err("spawn-player-guid-invalid");
    }
    Ok((scope, index))
}

fn emit_rpc_outbound(
    world: &mut ReceivedWorld,
    outgoing: &mpsc::UnboundedSender<Effect>,
    reply_budget: &Arc<Semaphore>,
) -> Result<(), &'static str> {
    if world.ready_rpc_outbound.is_empty() {
        return Ok(());
    }
    let permit = reply_budget
        .clone()
        .try_acquire_owned()
        .map_err(|_| "reply-queue-limit")?;
    outgoing
        .send(Effect::RpcOutbound {
            callback_outcomes: (world.remote_client_callback_successes, world.remote_client_callback_errors, world.last_client_callback_error.clone()),
            pending_report: world.rpc.as_ref().map(RpcSession::pending_report).unwrap_or(Value::Null),
            payloads: std::mem::take(&mut world.ready_rpc_outbound),
            _budget: permit,
        })
        .map_err(|_| "session-stopped-before-send")
}

fn worker(
    mut auth: ProgramAuth,
    user_id: u64,
    mut incoming: mpsc::Receiver<Incoming>,
    outgoing: mpsc::UnboundedSender<Effect>,
    stop: Arc<AtomicBool>,
    engine: Option<LiveRuntime>,
    property_acks: PropertyAcknowledgments,
    physics_enabled: bool,
    physics_output: Arc<Mutex<PhysicsOutput>>,
) -> Value {
    // Avoid a cycle where the network waits for the input queue while this
    // worker waits for that same network to drain replies. Permits bound the
    // nonblocking output queue; saturation fails explicitly.
    let reply_budget = Arc::new(Semaphore::new(128));
    // The live receiver tolerates partially-decodable ISR packets.
    std::env::set_var("ROVE_LENIENT_ISR", "1");
    let mut world = match ReceivedWorld::with_property_acks(user_id, property_acks) {
        Ok(mut world) => {
            world.skip_decode_errors = true;
            world
        }
        Err(error) => {
            let _ = outgoing.send(Effect::Failed(error));
            return json!({"ok":false,"error":error});
        }
    };
    world.engine = engine;
    world.physics_enabled = physics_enabled;
    let mut next_physics = Instant::now();
    let mut program_requests = 0u64;
    let mut discarded = 0u64;
    let mut failure = None;
    loop {
        if physics_enabled && !stop.load(Ordering::Acquire) && Instant::now() >= next_physics {
            next_physics = Instant::now() + Duration::from_micros(16_667);
            let stage = Instant::now();
            let frame = if world.physics_error.is_none() {
                match world.advance_prediction() {
                    Ok(frame) => frame.filter(|frame| frame.fixed_steps > 0),
                    Err(warning) => {
                        world.last_physics_warning = Some(warning);
                        world.physics_warnings = world.physics_warnings.saturating_add(1);
                        world.prediction = LocalPrediction::default();
                        None
                    }
                }
            } else {
                None
            };
            world.stage_timings.entry("prediction").or_default().observe(stage);
            // Python updates the estimator on every available local physics tick,
            // even when there are no authored records to send. An ACK must not
            // wait until the next scripted teleport to update the offset.
            if world.owned_part_clock.last_ms.is_some() {
                let isr_pkt_step = world.core.instance_state_report()["last_packet_timestamp"]
                    .as_u64()
                    .map(|s| s as u32);
                let remote_step = match (isr_pkt_step, world.last_isr_timestamp_step) {
                    (Some(a), Some(b)) => {
                        Some(if (b.wrapping_sub(a) as i32) > 0 { b } else { a })
                    }
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                let result=(|| {
                    let permit=reply_budget.clone().try_acquire_owned().map_err(|_|"owned-physics-output-queue-full")?;
                    outgoing.send(Effect::OwnedParts {
                        records:world.ready_owned_parts.drain(..).map(|(_,record,_)|record).collect(),
                        step:world.owned_part_clock.step,
                        remote_step,
                        contacts:std::mem::take(&mut world.ready_physics_contacts),
                        prepared_at:Instant::now(),_budget:permit,
                    }).map_err(|_|"session-stopped-before-physics-send")
                })();
                if let Err(error)=result {failure=Some(error);let _=outgoing.send(Effect::Failed(error));break;}
            }
            if let Ok(mut output) = physics_output.lock() {
                if let Some(frame) = frame {
                    output.coalesced += u64::from(output.latest.is_some());
                    output.produced += 1;
                    output.latest = Some((frame, Instant::now()));
                } else {
                    output.latest = None;
                }
            } else {
                world.physics_error = Some("physics-output-unavailable");
            }
        }
        let message = match incoming.try_recv() {
            Ok(message) => message,
            Err(mpsc::error::TryRecvError::Empty) => {
                let result = if stop.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    world
                        .flush_rpc_outbound()
                        .and_then(|_| emit_rpc_outbound(&mut world, &outgoing, &reply_budget))
                };
                if let Err(error) = result {
                    failure = Some(error);
                    let _ = outgoing.send(Effect::Failed(error));
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            Err(mpsc::error::TryRecvError::Disconnected) => break,
        };
        if stop.load(Ordering::Acquire) {
            discarded += 1;
            continue;
        }
        let result = (|| -> Result<(), &'static str> {
            let payload = &message.payload;
            let kind = payload.first().copied().ok_or("empty-game-packet")?;
            let mut program = false;
            let replies = match (message.application, message.channel, kind) {
                (4, 1, 155) => {
                    program_requests += 1;
                    program = true;
                    vec![auth
                        .handle(payload)
                        .map_err(|_| "signed-program-rejected")?]
                }
                _ => world.route_packet(message.application, message.channel, payload)?,
            };
            if !world.validated_pings.is_empty() {
                let permit = reply_budget
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| "reply-queue-limit")?;
                outgoing
                    .send(Effect::Pings {
                        items: std::mem::take(&mut world.validated_pings),
                        received_clock_word: message.received_clock_word,
                        _budget: permit,
                    })
                    .map_err(|_| "session-stopped-before-send")?;
            }
            for payload in replies {
                let permit = reply_budget
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| "reply-queue-limit")?;
                outgoing
                    .send(Effect::Reply {
                        payload,
                        program,
                        _budget: permit,
                    })
                    .map_err(|_| "session-stopped-before-send")?;
            }
            if let Some(prepared) = world.ready_property_ack.take() {
                let permit = reply_budget
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| "reply-queue-limit")?;
                outgoing
                    .send(Effect::PropertyAck {
                        prepared,
                        _budget: permit,
                    })
                    .map_err(|_| "session-stopped-before-send")?;
            }
            if let Some(payload) = world.ready_streaming_resume.take() {
                let permit = reply_budget
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| "reply-queue-limit")?;
                outgoing
                    .send(Effect::StreamingReady {
                        payload,
                        _budget: permit,
                    })
                    .map_err(|_| "session-stopped-before-send")?;
            }
            if let Some(payload) = world.pending_character_request.take() {
                outgoing
                    .send(Effect::Focus { payload })
                    .map_err(|_| "session-stopped-before-send")?;
            }
            if std::env::var_os("ROVE_SEND_FOCUS").is_some() {
                if let Some(payload) = world.pending_focus.take() {
                    outgoing
                        .send(Effect::Focus { payload })
                        .map_err(|_| "session-stopped-before-send")?;
                }
            }
            emit_rpc_outbound(&mut world, &outgoing, &reply_budget)?;
            Ok(())
        })();
        if let Err(error) = result {
            failure = Some(error);
            let _ = outgoing.send(Effect::Failed(error));
            break;
        }
    }
    let mut report = world.summary();
    let engine = world.finish_engine();
    report["ok"] = json!(failure.is_none() && engine.as_ref().is_none_or(|r| r["ok"] == true));
    report["engine_vm_connected"] =
        json!(engine.as_ref().is_some_and(|r| r["initialized"] == true));
    report["authored_scripts_submitted"] = json!(u64::from(
        engine
            .as_ref()
            .is_some_and(|r| r["source_submitted"] == true)
    ));
    report["engine_runtime"] = json!(engine);
    report["error"] = json!(failure);
    report["client_environment_challenges_received"] = json!(program_requests);
    report["client_environment_auth"] = auth.summary();
    report["client_version"] = serde_json::json!({
        "version": crate::client_version::current_version(),
        "user_agent": crate::client_version::user_agent(),
    });
    report["asset_encryption"] = serde_json::json!({
        "key_seeded": crate::asset_crypto::has_any_key(),
        "registered_assets": crate::asset_crypto::encrypted_assets().len(),
        "decrypt_failures": crate::asset_crypto::failures().len(),
    });
    report["packets_discarded_after_stop"] = json!(discarded);
    report
}

/// Reserve memory before pulling a datagram. This future can wait for budget
/// inside select without stalling clock/reply branches or growing an extra queue.
async fn receive_budgeted_datagram(
    connection:&Connection,budget:&Arc<Semaphore>,clock:PingClock,
)->Result<(rove_client_core::transport::session::UnreliablePacket,u32,OwnedSemaphorePermit), &'static str> {
    const MAX_PAYLOAD:u32=65_536;
    let permit=budget.clone().acquire_many_owned(MAX_PAYLOAD).await.map_err(|_|"incoming-queue-closed")?;
    let packet=receive_unreliable(connection).await.map_err(|_|"datagram-read-failed")?;
    if packet.payload.len()>MAX_PAYLOAD as usize {return Err("incoming-datagram-too-large");}
    Ok((packet,clock.word(),permit))
}

async fn enqueue(
    tx: &mpsc::Sender<Incoming>,
    budget: &Arc<Semaphore>,
    application: u8,
    channel: u32,
    payload: Vec<u8>,
    clock: PingClock,
) -> Result<(), &'static str> {
    let received_clock_word = clock.word();
    if payload.len() > MAX_FRAME {
        return Err("incoming-frame-too-large");
    }
    let permit = budget
        .clone()
        .acquire_many_owned(payload.len() as u32)
        .await
        .map_err(|_| "incoming-queue-closed")?;
    tx.send(Incoming {
        application,
        channel,
        payload,
        received_clock_word,
        _budget: permit,
    })
    .await
    .map_err(|_| "world-owner-stopped")
}

fn start_receivers(
    connection: &Connection,
    tx: mpsc::Sender<Incoming>,
    budget: Arc<Semaphore>,
    failure: Arc<Mutex<Option<Value>>>,
    clock: PingClock,
) -> JoinSet<Result<(), &'static str>> {
    let mut tasks = JoinSet::new();
    let connection = connection.clone();
    tasks.spawn(async move {
        let mut readers=JoinSet::new();
        let mut total=0;
        let result=async {
            // Keep the in-progress accept/header read alive when another
            // receiver finishes; dropping that future could discard a header.
            let mut accepting=Box::pin(ReliableReceiver::accept(&connection));
            loop {
                tokio::select! {
                    accepted=&mut accepting => {
                        let mut receiver=accepted.map_err(|_| "reliable-channel-accept-failed")?;
                        accepting=Box::pin(ReliableReceiver::accept(&connection));
                        total += 1;
                        if total > MAX_STREAMS { return Err("reliable-channel-limit"); }
                        let tx=tx.clone(); let budget=budget.clone(); let failure=failure.clone();
                        readers.spawn(async move {
                            while let Some(payload)=receiver.next().await.map_err(|error| {
                                if let Ok(mut value)=failure.lock() {
                                    if value.is_none() { *value=Some(receive_failure_metadata(receiver.application(),receiver.channel(),&error)); }
                                }
                                "reliable-frame-read-failed"
                            })? {
                                enqueue(&tx,&budget,receiver.application(),receiver.channel(),payload,clock).await?;
                            }
                            Ok::<_, &'static str>(())
                        });
                    }
                    completed=readers.join_next(), if !readers.is_empty() => {
                        completed.ok_or("receiver-task-missing")?.map_err(|_| "receiver-task-failed")??;
                    }
                }
            }
        }.await;
        readers.abort_all(); while readers.join_next().await.is_some() {}
        result
    });
    tasks
}

fn receive_failure_metadata(application: u8, channel: u32, error: &TransportError) -> Value {
    let (kind, code) = match error {
        TransportError::StreamReset { code } => ("peer_stream_reset", Some(*code)),
        TransportError::StreamNotConnected => ("stream_not_connected", None),
        TransportError::StreamProtocolError => ("stream_protocol_error", None),
        TransportError::Routing(_) => ("stream_framing_rejected", None),
        _ => ("stream_read_failed", None),
    };
    json!({"application":application,"channel":channel,"kind":kind,"code":code})
}

/// Run a bounded Rust receive session using only this fresh HTTPS allocation.
/// This is deliberately separate from the older Python script console.
/// Pick up encryption material from the issued join payload. `RandomSeed1/2`
/// (inside SessionId) are 32-byte AES-256 seeds; if present they become the
/// session default so registered assets decrypt without extra calls.
fn seed_asset_keys(issued: &IssuedJoinAllocation) {
    use base64::Engine;
    let mut seeds: Vec<Vec<u8>> = Vec::new();
    let decode = |text: &str| -> Option<Vec<u8>> {
        let trimmed = text.trim().trim_end_matches('=');
        if trimmed.is_empty() {
            return None;
        }
        // Re-pad to a multiple of four; the engine rejects short padding.
        let mut padded = trimmed.to_owned();
        while padded.len() % 4 != 0 {
            padded.push('=');
        }
        base64::engine::general_purpose::STANDARD
            .decode(padded.as_bytes())
            .ok()
    };
    let mut take = |text: &str| {
        if let Some(raw) = decode(text) {
            if matches!(raw.len(), 16 | 24 | 32 | 64) && !seeds.contains(&raw) {
                seeds.push(raw);
            }
        }
    };
    if let Some(obj) = issued.game_join_fields.as_object() {
        if let Some(seed) = obj.get("RandomSeed1").and_then(serde_json::Value::as_str) {
            take(seed);
        }
        if let Some(session) = obj.get("SessionId").and_then(serde_json::Value::as_str) {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(session) {
                if let Some(seed) = parsed.get("RandomSeed2").and_then(serde_json::Value::as_str) {
                    take(seed);
                }
            }
        }
    }
    if std::env::var_os("ROVE_DUMP_JOIN").is_some() {
        eprintln!("SEED_COUNT {}", seeds.len());
    }
    for seed in seeds {
        let hex: String = seed.iter().map(|byte| format!("{byte:02x}")).collect();
        match crate::asset_crypto::register_default(&hex) {
            Ok(()) => {}
            Err(error) => {
                if std::env::var_os("ROVE_DUMP_JOIN").is_some() {
                    eprintln!("SEED_REJECT {}", error.code());
                }
            }
        }
    }
}

pub fn run(issued: &IssuedJoinAllocation, seconds: u64) -> Result<Value, String> {
    run_with_runtime(issued, seconds, None)
}

pub fn run_with_runtime(
    issued: &IssuedJoinAllocation,
    seconds: u64,
    config: Option<RuntimeConfig>,
) -> Result<Value, String> {
    run_with_options(issued, seconds, config, false)
}

/// Longest a session may run: 30 days. Clients that should stay until the
/// user leaves use this, and auto-rejoin takes over if it is ever reached.
pub const MAX_SESSION_SECONDS: u64 = 30 * 24 * 60 * 60;

pub fn run_with_options(
    issued: &IssuedJoinAllocation,
    seconds: u64,
    config: Option<RuntimeConfig>,
    physics_enabled: bool,
) -> Result<Value, String> {
    if !(1..=MAX_SESSION_SECONDS).contains(&seconds) {
        return Err(format!("session duration must be 1..{MAX_SESSION_SECONDS} seconds").into());
    }
    if std::env::var_os("ROVE_DUMP_JOIN").is_some() {
        let mut keys: Vec<&String> = issued
            .game_join_fields
            .as_object()
            .map(|o| o.keys().collect())
            .unwrap_or_default();
        keys.sort();
        eprintln!("JOIN_KEYS {}", serde_json::json!(keys));
        if let Some(obj) = issued.game_join_fields.as_object() {
            for key in &keys {
                let value = &obj[*key];
                let text = value.to_string();
                eprintln!("JOIN_FIELD {key} len={} {}", text.len(), text);
            }
        }
    }
    // Seed any encryption material the join carried before the first fetch.
    seed_asset_keys(issued);
    let allocation = live_transport_allocation(issued)?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let trust = PublicTrust::from_files(
        &root.join("inputs/bytecode-signature-v1-public.bin"),
        &root.join("inputs/bytecode-signature-v1-public.json"),
    )
    .map_err(|e| e.to_string())?;
    let integrity = SessionIntegrity::new();
    let dashboard = config.as_ref().and_then(|config| config.dashboard.clone());
    let mut auth = ProgramAuth::for_allocation(issued, trust).map_err(|e| e.to_string())?;
    auth.set_integrity(integrity.clone());
    // Encoding and credential validation occur before the socket opens.
    let packets = issued
        .game_login_packets(Some((13, 14)))
        .map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "transport-runtime-unavailable")?;
    runtime.block_on(async {
        let started=Instant::now();
        let delivery=Arc::new(rove_client_core::transport::delivery::DatagramDelivery::default());
        let mut isr_clock=crate::isr_clock::IsrClock::default();
        let (endpoint,connection,socket)=tokio::time::timeout(Duration::from_secs(20),
            rove_client_core::transport::connect_webtransport_with_delivery(&allocation,Some(delivery.clone()))).await
            .map_err(|_| "connection-timeout")?.map_err(|_| "connection-failed")?;
        let caps=connection.capability_negotiation().ok_or("capability-negotiation-missing")?;
        if caps.negotiated() & BYTECODE_RANGE_CAPABILITY == 0 {
            connection.close(0u32.into(),b"bytecode range unsupported");
            endpoint.close(0u32.into(),b"bytecode range unsupported");
            return Err("bytecode-range-negotiation-unavailable".into());
        }
        // This code policy is only enabled after the issued server's pinned
        // transport handshake and bytecode-range negotiation succeeded.
    let engine = config
        .map(|mut config| {
            config.pinned_session_code = true;
            LiveRuntime::new_with_integrity(
                config,
                issued.game_id.clone().ok_or("issued-job-id-missing")?,
                integrity.clone(),
            )
        })
        .transpose()?;
        let runtime_rtt = engine.as_ref().map(LiveRuntime::session_rtt);
        let negotiated=caps.negotiated();
        let accepted_at=Instant::now();
        let ping_clock=PingClock::new(accepted_at);
        let mut ping_telemetry=SessionPingTelemetry::new(ping_clock,negotiated,integrity.clone());
        let mut ping_responder=PingResponder::new(128).map_err(|_| "ping-queue-init-failed")?;
        let mut ping_writer=PingWriter::default();
        let sender=ReliableSender::new(&connection);
        let (network_tx,mut network_rx)=mpsc::channel(32);
        let budget=Arc::new(Semaphore::new(QUEUE_BYTES));
        let receive_failure=Arc::new(Mutex::new(None));
        let mut readers=start_receivers(&connection,network_tx.clone(),budget.clone(),receive_failure.clone(),ping_clock);
        let (world_tx,world_rx)=mpsc::channel(32);
        // One held incoming frame bounds backpressure without blocking replies.
        let mut pending_world:Option<Incoming>=None;
        let (effect_tx,mut effects)=mpsc::unbounded_channel();
        let stop=Arc::new(AtomicBool::new(false));
        let worker_stop=stop.clone(); let user_id=issued.user_id;
        let property_acks=PropertyAcknowledgments::new();
        let worker_property_acks=property_acks.clone();
        let physics_output=Arc::new(Mutex::new(PhysicsOutput::default()));
        let worker_physics_output=physics_output.clone();
        let owner=tokio::task::spawn_blocking(move || worker(auth,user_id,world_rx,effect_tx,worker_stop,engine,worker_property_acks,physics_enabled,worker_physics_output));
        let mut clock=SessionWireClock::new();
        let mut sync=TimeSyncProbe::default();
        let mut time_sync_channel_frames=BTreeMap::<u32,u64>::new();
        let mut channels=BTreeMap::new();
        let mut close=None; let mut application_close=None;
        let mut received=0u64; let mut sent_programs=0u64; let mut sent_markers=0u64;
        let mut streaming_ready_sent=0u64;
        let mut remote_client_replies_sent=0u64;
        let mut callback_outcomes=(0u64,0u64,None::<String>);
        let mut pending_rpc_report=Value::Null;
        let mut remote_server_events_sent=0u64;
        let mut unreliable_remote_server_events_sent=0u64;
        let mut remote_server_calls_sent=0u64;
        let mut script_contacts_sent=0u64;
        let mut login_sent=0; let mut unknown_datagrams=0u64; let mut fragmented_datagrams=0u64;
        let mut unreliable_packets_received=0u64;
        let mut unreliable_channels_received=BTreeMap::<String,u64>::new();
        let mut last_received=accepted_at; let mut duration_reached=false;
        let mut user_left=false;
        let mut dashboard_at=Instant::now();
        let mut ram_budget=crate::memory_budget::GrowingMemoryBudget::default();
        let mut ram_sample_at=Instant::now();
        let mut sync_sequence=0;
        let mut physics_sequence=0u64;
        let mut physics_announced=false;
        let mut physics_send_attempts=0u64;
        let mut physics_send_returns=0u64;
        let mut owned_part_records_sent=0u64;
        let mut owned_part_announced=false;
        let send_owned_parts=std::env::var_os("ROVE_SEND_OWNED_PARTS").is_some();
        let mut owned_part_packets_sent=0u64;
        let mut physics_contacts_sent=0u64;
        let mut physics_stale_frames=0u64;
        let session_result=async {
            clock.initialize_replicator().map_err(|_| "wire-clock-init-failed")?;
            for app in [0,4,6] { sender.send(app,CONTROL_CHANNEL,&[0,0]).await.map_err(|_| "control-open-failed")?; }
            sender.open(6,1).await.map_err(|_| "clock-channel-open-failed")?;
            for (channel,wire) in [(2,2),(3,4)] {
                sender.send(6,CONTROL_CHANNEL,&control_open(6,channel,wire).map_err(|_| "clock-channel-invalid")?).await.map_err(|_| "clock-channel-send-failed")?;
            }
            sync.start(&clock).map_err(|_| "clock-probe-start-failed")?;
            for packet in packets { sender.send(4,1,&packet).await.map_err(|_| "login-send-failed")?; login_sent+=1; }
            let deadline=tokio::time::sleep_until((accepted_at+Duration::from_secs(seconds)).into()); tokio::pin!(deadline);
            let mut tick=tokio::time::interval(Duration::from_millis(20)); tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                // Service all ready sources fairly. Python drains received
                // traffic before the next tick; prioritizing continuously-ready
                // effects/reliable frames here can starve game datagrams.
                tokio::select! {
                    _=&mut deadline => { duration_reached=true; return Ok::<_, &'static str>(()); }
                    error=connection.closed() => { close=Some(close_metadata(&error)); return Ok(()); }
                    _=tick.tick() => {
                        if Instant::now()>=ram_sample_at {
                            ram_sample_at=Instant::now()+Duration::from_millis(250);
                            ram_budget.sample_process();
                        }
                        if let Some(dashboard)=dashboard.as_ref() {
                            if dashboard.leave_requested() { user_left=true; return Ok(()); }
                            if Instant::now()>=dashboard_at {
                                dashboard_at=Instant::now()+Duration::from_millis(250);
                                let pings=ping_responder.diagnostics();
                                dashboard.update(json!({"phase":"connected","connected_seconds":accepted_at.elapsed().as_secs_f64(),
                                    "rtt_ms":connection.rtt().as_secs_f64()*1000.0,"messages_received":received,
                                    "ping_requests":pings.requests_received,"ping_replies":pings.replies_sent,
                                    "ping_pending":ping_responder.pending(),"physics_frames_sent":physics_send_returns,
                                    "owned_part_records_sent":owned_part_records_sent,"owned_part_packets_sent":owned_part_packets_sent,
                                    "physics_contact_packets_sent":physics_contacts_sent,"remote_client_replies_sent":remote_client_replies_sent,
                                    "remote_client_callback_successes":callback_outcomes.0,"remote_client_callback_errors":callback_outcomes.1,
                                    "last_client_callback_error":callback_outcomes.2,
                                    "remote_rpc_pending_details":pending_rpc_report,
                                    "unreliable_packets_received":unreliable_packets_received,
                                    "quic_datagram_frames_received":connection.quic_connection().stats().frame_rx.datagram,
                                    "isr_clock_observations":isr_clock.report()["remote_observations"],
                                    "last_packet_age_seconds":last_received.elapsed().as_secs_f64()}));
                            }
                        }
                        ping_writer.flush(&mut ping_responder,&mut ping_telemetry,&sender,&connection).await?;
                        let physics_frame = physics_output.lock().map_err(|_| "physics-output-unavailable")?.latest.take();
                        if let Some((frame,produced_at))=physics_frame {
                            if produced_at.elapsed()>Duration::from_millis(250) {
                                physics_stale_frames+=1;
                            } else {
                                physics_sequence=physics_sequence.checked_add(1).ok_or("physics-sequence-overflow")?;
                                let payload=physics_sender::encode_root_frame_with_rotation(frame.binding.root_part_id,
                                    clock.physics_milliseconds().map_err(|_| "physics-clock-unavailable")?,
                                    physics_sequence,frame.position,frame.rotation,frame.velocity,frame.grounded)?;
                                if !physics_announced {
                                    let announcement=control_open(physics_sender::APPLICATION,physics_sender::CHANNEL,physics_sender::WIRE_ID)
                                        .map_err(|_| "physics-channel-invalid")?;
                                    sender.send(physics_sender::APPLICATION,CONTROL_CHANNEL,&announcement).await
                                        .map_err(|_| "physics-channel-announcement-failed")?;
                                    physics_announced=true;
                                }
                                physics_send_attempts+=1;
                                send_unreliable(&connection,physics_sender::WIRE_ID,physics_sequence,&payload)
                                    .map_err(|_| "physics-send-failed")?;
                                physics_send_returns+=1;
                            }
                        }
                        if let Some(packet)=sync.due(&clock).map_err(|_| "time-sync-clock-failed")? {
                            sync_sequence+=1;
                            send_unreliable(&connection,4,sync_sequence,&packet).map_err(|_| "time-sync-send-failed")?;
                        }
                    }
                    result=readers.join_next(), if !readers.is_empty() => {
                        result.ok_or("reader-task-missing")?.map_err(|_| "reader-task-failed")??;
                    }
                    effect=effects.recv() => match effect.ok_or("world-owner-stopped")? {
                        Effect::Failed(error) => return Err(error),
                        Effect::Pings {items,received_clock_word,..} => {
                            ping_responder.receive_validated_items(&items,received_clock_word,&mut ping_telemetry);
                            ping_writer.flush(&mut ping_responder,&mut ping_telemetry,&sender,&connection).await?;
                        }
                        Effect::Reply { payload,program,.. } => {
                            sender.send(4,1,&payload).await.map_err(|_| "application-reply-send-failed")?;
                            if program {sent_programs+=1;} else {sent_markers+=1;}
                        }
                        Effect::PropertyAck { prepared,.. } => {
                            let written=sender.send(4,1,prepared.payload()).await.is_ok();
                            property_acks.commit(prepared.id(),written).map_err(|_| "property-acknowledgement-accounting-invalid")?;
                            if !written {return Err("property-acknowledgement-send-failed");}
                        }
                        Effect::Focus { payload } => {
                            sender.send(4,1,&payload).await.map_err(|_| "focus-send-failed")?;
                        }
                        Effect::StreamingReady { payload,.. } => {
                            sender.send(4,1,&payload).await.map_err(|_| "streaming-resume-send-failed")?;
                            streaming_ready_sent+=1;
                        }
                        Effect::OwnedParts {records,step,remote_step,contacts,prepared_at,..} => {
                            for outcome in delivery.drain() {
                                match outcome {
                                    rove_client_core::transport::delivery::Delivery::Acknowledged(step)=>isr_clock.acknowledged(step),
                                    rove_client_core::transport::delivery::Delivery::Lost(_)=>isr_clock.lost(),
                                }
                            }
                            if let Some(remote_step)=remote_step {isr_clock.observe_remote(remote_step);}
                            let offset=isr_clock.update(step)?;
                            // Keep physical poses and their contact transitions in
                            // one ordered bounded effect. Dropping/coalescing only
                            // one side would lose or invent begin/end history.
                            if (!records.is_empty() || !contacts.is_empty())
                                && prepared_at.elapsed()>Duration::from_millis(250) {return Err("owned-physics-output-stale");}
                            // Enable uploads now that the ISR wire format
                            // decodes cleanly; the server acks motion via
                            // received_property_changes / position updates.
                            let _ = send_owned_parts;
                            for batch in records.chunks(8) {
                                let payload=crate::isr_sender::packet_with_offset(step,batch,offset)?;
                                if !owned_part_announced {
                                    let announcement=control_open(crate::isr_sender::APPLICATION,crate::isr_sender::CHANNEL,crate::isr_sender::WIRE_ID)
                                        .map_err(|_| "isr-channel-invalid")?;
                                    sender.send(crate::isr_sender::APPLICATION,CONTROL_CHANNEL,&announcement).await
                                        .map_err(|_| "isr-channel-announcement-failed")?;
                                    owned_part_announced=true;
                                }
                                let sequence=owned_part_packets_sent.checked_add(1).ok_or("isr-sequence-overflow")?;
                                rove_client_core::transport::delivery::send_tracked(&connection,&delivery,
                                    crate::isr_sender::WIRE_ID,sequence,&payload,step)?;
                                owned_part_packets_sent=sequence;owned_part_records_sent+=batch.len() as u64;
                            }
                            for payload in contacts {
                                sender.send(4,7,&payload).await.map_err(|_|"physics-contact-send-failed")?;
                                physics_contacts_sent+=1;
                            }
                        }
                        Effect::RpcOutbound { payloads,callback_outcomes:outcomes,pending_report,.. } => {
                            callback_outcomes=outcomes;
                            pending_rpc_report=pending_report;
                            for packet in payloads {
                                match packet.channel {
                                    1 | 7 => sender.send(4,u32::from(packet.channel),&packet.payload).await.map_err(|_| "remote-rpc-send-failed")?,
                                    3 => ping_writer.send_unreliable(&sender,&connection,&packet.payload).await?,
                                    _ => return Err("remote-rpc-channel-invalid"),
                                }
                                match packet.kind {
                                    RpcOutboundKind::ClientReply => remote_client_replies_sent+=1,
                                    RpcOutboundKind::ServerEvent => {
                                        remote_server_events_sent+=1;
                                        unreliable_remote_server_events_sent+=u64::from(packet.channel==3);
                                    }
                                    RpcOutboundKind::ServerCall => remote_server_calls_sent+=1,
                                    RpcOutboundKind::TouchContact => script_contacts_sent+=1,
                                }
                            }
                        }
                    },
                    permit=world_tx.reserve(), if pending_world.is_some() => {
                        permit.map_err(|_| "world-owner-stopped")?.send(pending_world.take().unwrap());
                    }
                    message=network_rx.recv(), if pending_world.is_none() => {
                        let message=message.ok_or("network-receiver-stopped")?;
                        ping_telemetry.observe_packet(message.application,&message.payload);
                        if message.application==4 && message.payload.first()==Some(&0x1b) && message.payload.len()>=18 {
                            ping_telemetry.observe_packet(4,&message.payload[17..]);
                        }
                        received+=1;last_received=Instant::now();
                        if message.channel==CONTROL_CHANNEL {
                            if message.payload.first()==Some(&2) {
                                let (app,channel,wire)=parse_control_open(&message.payload).map_err(|_| "channel-announcement-rejected")?;
                                if channels.len()>=MAX_CHANNELS && !channels.contains_key(&wire) {return Err("unreliable-channel-limit");}
                                if channels.get(&wire).is_some_and(|existing| *existing!=(app,u32::from(channel))) {return Err("unreliable-channel-reassigned");}
                                channels.insert(wire,(app,u32::from(channel)));
                            } else if let Some(reason)=parse_application_close(&message.payload,message.application) {
                                application_close=Some(reason);return Ok(());
                            }
                        } else if message.application==6 {
                            *time_sync_channel_frames.entry(message.channel).or_default()+=1;
                            if matches!(message.channel,1..=3)
                                && sync.receive(&message.payload,&clock,true).map_err(|_| "time-sync-receive-failed")?
                            {
                                if let (Some(runtime),Some(rtt))=(&runtime_rtt,sync.latest_rtt_ms()) { runtime.observe(rtt); }
                            }
                        } else if message.application==0 {
                            if let Some(reason)=parse_application_close(&message.payload,0) {
                                application_close=Some(reason);return Ok(());
                            }
                        } else {
                            pending_world=Some(message);
                        }
                    }
                    datagram=receive_budgeted_datagram(&connection,&budget,ping_clock), if pending_world.is_none() => {
                        let (datagram,received_clock_word,permit)=datagram?;
                        unreliable_packets_received+=1;
                        if !datagram.complete {fragmented_datagrams+=1;continue;}
                        let Some(&(app,channel))=channels.get(&datagram.wire_id) else {unknown_datagrams+=1;continue;};
                        *unreliable_channels_received.entry(format!("{app}:{channel}")).or_default()+=1;
                        ping_telemetry.observe_packet(app,&datagram.payload);
                        if app==4 && datagram.payload.first()==Some(&0x1b) && datagram.payload.len()>=18 {
                            ping_telemetry.observe_packet(4,&datagram.payload[17..]);
                        }
                        received+=1;last_received=Instant::now();
                        if app==6 {
                            *time_sync_channel_frames.entry(channel).or_default()+=1;
                            if matches!(channel,1..=3)
                                && sync.receive(&datagram.payload,&clock,true).map_err(|_| "time-sync-receive-failed")?
                            {
                                if let (Some(runtime),Some(rtt))=(&runtime_rtt,sync.latest_rtt_ms()) { runtime.observe(rtt); }
                            }
                        } else if app==0 {
                            continue;
                        } else {
                            pending_world=Some(Incoming {application:app,channel,payload:datagram.payload,
                                received_clock_word,_budget:permit});
                        }
                    }

                }
            }
        }.await;
        let connected_seconds=accepted_at.elapsed().as_secs_f64();
        // A stream read can wake just before the connection-close future.
        // Capture that actual reason before our own shutdown masks it.
        if session_result.is_err() && close.is_none() {
            close=current_close_metadata(&connection);
            if close.is_none() {
                if let Ok(error)=tokio::time::timeout(Duration::from_millis(100),connection.closed()).await {
                    close=Some(current_close_metadata(&connection).unwrap_or_else(||close_metadata(&error)));
                }
            }
        }
        // Freeze the observation before our own close wakes reliable readers.
        // Shutdown-induced NotConnected is not a peer failure.
        let observed_receive_failure=receive_failure.lock().ok().and_then(|value|value.clone());
        crate::memory_diagnostics::heap("transport_before_stop");
        stop.store(true,Ordering::Release);
        connection.close(0u32.into(),b"rust session complete"); endpoint.close(0u32.into(),b"rust session complete");
        readers.abort_all(); while readers.join_next().await.is_some() {}
        drop(network_tx); drop(network_rx); drop(world_tx);
        let mut report=owner.await.map_err(|_| "world-owner-join-failed")?;
        // A worker can finish validating its last frame while shutdown starts.
        // Account for those requests without sending after the socket is closed.
        while let Ok(effect)=effects.try_recv() {
            if let Effect::Pings {items,received_clock_word,..}=effect {
                ping_responder.receive_validated_items(&items,received_clock_word,&mut ping_telemetry);
            }
        }
        let committed_ping_requests=report["application_ping_requests_received"].clone();
        live_ping::append_report(&mut report,&ping_responder,&ping_telemetry);
        report["property_acknowledgments"]=property_acks.report();
        report["application_ping_requests_committed_by_world"]=committed_ping_requests;
        report["application_ping_accounting_complete"]=json!(
            report["application_ping_accounting_complete"]==true &&
            report["application_ping_requests_received"]==report["application_ping_requests_committed_by_world"]
        );
        let _=tokio::time::timeout(Duration::from_millis(500),endpoint.wait_idle()).await;
        let stats=socket.stats();
        let completed=(duration_reached || user_left) && session_result.is_ok() && report["ok"]==true;
        report["ok"]=json!(completed);
        if let Err(error)=session_result {
            report["transport_error"]=json!(error);
            if report["error"].is_null() { report["error"]=json!(error); }
        }
        report["runtime"]=json!("rust_live_received_world"); report["live_game_session"]=json!(true);
        report["python_processes"]=json!(0);report["game_scripts_executed"]=json!(0);
        report["full_client_implemented"]=json!(false);
        report["game_authentication_attempted"]=json!(login_sent>0);report["login_packets_sent"]=json!(login_sent);
        report["client_environment_responses_sent"]=json!(sent_programs);report["replication_markers_acknowledged"]=json!(sent_markers);
        report["streaming_ready_sent"]=json!(streaming_ready_sent);
        report["remote_client_replies_sent"]=json!(remote_client_replies_sent);
        report["remote_server_events_sent"]=json!(remote_server_events_sent);
        report["unreliable_remote_server_events_sent"]=json!(unreliable_remote_server_events_sent);
        report["remote_server_calls_sent"]=json!(remote_server_calls_sent);
        report["script_contacts_sent"]=json!(script_contacts_sent);
        report["physics_contact_packets_sent"]=json!(physics_contacts_sent);
        let mut physics=report["local_prediction"].clone();
        physics["enabled"]=json!(physics_enabled);
        physics["error"]=report["physics_error"].clone();
        physics["last_warning"]=report["last_physics_warning"].clone();
        physics["warnings"]=report["physics_warnings"].clone();
        physics["network_send_attempt_count"]=json!(physics_send_attempts);
        physics["client_send_return_count"]=json!(physics_send_returns);
        physics["stale_frames_dropped"]=json!(physics_stale_frames);
        physics["application"]=json!(physics_sender::APPLICATION);
        physics["channel"]=json!(physics_sender::CHANNEL);
        physics["rotation_mode"]=json!("identity_selector");
        if let Ok(output)=physics_output.lock() {
            physics["frames_produced"]=json!(output.produced);
            physics["frames_coalesced"]=json!(output.coalesced);
        }
        report["character_physics"]=physics;
        report["owned_part_physics"]["records_sent"]=json!(owned_part_records_sent);
        report["owned_part_physics"]["wire_format"]=json!("isr_legacy_pv");
        report["owned_part_physics"]["application"]=json!(crate::isr_sender::APPLICATION);
        report["owned_part_physics"]["channel"]=json!(crate::isr_sender::CHANNEL);
        report["owned_part_physics"]["clock"]=report["owned_part_clock"].clone();
        report["owned_part_physics"]["remote_clock_offset"]=json!(isr_clock.offset);
        report["owned_part_physics"]["clock_estimator"]=isr_clock.report();
        report["owned_part_physics"]["delivery"]=delivery.report();
        report["owned_part_physics"]["packets_sent"]=json!(owned_part_packets_sent);
        report["owned_part_physics"]["stale_records_dropped"]=json!(0);
        if physics_output.lock().is_ok() {
            report["owned_part_physics"]["queue_policy"]=json!("bounded_ordered_physical_batches");
        }
        report["stage"]=json!(if user_left {"user_left"} else if completed {"receive_duration_complete"} else {"receive_session_ended"});
        report["stopped_by_user"]=json!(user_left);
        report["stayed_open_for_requested_duration"]=json!(duration_reached);
        report["requested_seconds"]=json!(seconds); report["connected_seconds"]=json!(connected_seconds);
        report["elapsed_seconds"]=json!(started.elapsed().as_secs_f64());report["application_messages_received"]=json!(received);
        report["last_application_message_age_seconds"]=json!(last_received.elapsed().as_secs_f64());
        report["close_kind"]=json!(close.map(|c|c.0));report["close_code"]=json!(close.and_then(|c|c.1));report["application_close"]=json!(application_close);
        report["receive_failure"]=observed_receive_failure.unwrap_or(Value::Null);
        let mut time_sync_report=sync.public_report();
        time_sync_report["channel_frames_received"]=json!(time_sync_channel_frames);
        report["time_sync"]=time_sync_report; report["negotiated_capabilities"]=json!(format!("{negotiated:016x}"));
        report["udp_datagrams_sent"]=json!(stats.datagrams_sent);report["udp_datagrams_received"]=json!(stats.datagrams_received);
        report["unreliable_packets_received"]=json!(unreliable_packets_received);
        report["quic_datagram_frames_received"]=json!(connection.quic_connection().stats().frame_rx.datagram);
        report["unreliable_channels_received"]=json!(unreliable_channels_received);
        report["unreliable_channel_mappings"]=json!(channels);
        report["unknown_datagrams"]=json!(unknown_datagrams);report["fragmented_datagrams"]=json!(fragmented_datagrams);
        report["peak_kernel_resident_bytes"]=json!(peak_process_rss_bytes().ok());report["resident_end_bytes"]=json!(current_process_rss_bytes().ok());
        if let Some(peak)=report["peak_kernel_resident_bytes"].as_u64() { ram_budget.observe(peak); }
        report["ram_budget_bytes"]=json!(ram_budget.limit_bytes());
        report["ram_buffer_bytes"]=json!(ram_budget.buffer_bytes());
        report["ram_budget_scope"]=json!("client_process");
        report["ram_budget_is_soft"]=json!(true);
        Ok(report)
    })
}

fn parse_application_close(payload: &[u8], application: u8) -> Option<Value> {
    if payload.len() < 10 || payload[0] != 1 || payload[1] < 8 {
        return None;
    }
    Some(
        json!({"application":application,"reason_class":u32::from_be_bytes(payload[2..6].try_into().ok()?),
        "reason_code":u32::from_be_bytes(payload[6..10].try_into().ok()?)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn owned_world() -> ReceivedWorld {
        use rove_client_core::schema::{ClassDesc, PropertyDesc, Schema};
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![ClassDesc {
                id: 0,
                name: "Part".into(),
                properties: vec![0],
                events: vec![],
                isr_properties: vec![],
                unknown_u16: 0,
            }],
            properties: vec![PropertyDesc {
                id: 0,
                class: 0,
                name: "Transparency".into(),
                type_id: 11,
                enum_id: None,
                lr_type: None,
            }],
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 1,
            decoded_bytes: 0,
        };
        ReceivedWorld::with_core(SessionCore::with_schema(schema, 8, 65536).unwrap(), 42).unwrap()
    }
    #[test]
    fn live_owner_keeps_received_properties_and_releases_consumed_receipts() {
        let mut state = owned_world();
        state.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        let mut create = vec![131, 2, 1];
        create.extend(7u32.to_le_bytes());
        create.extend(0u16.to_le_bytes());
        create.push(0);
        create.extend(0.25f32.to_le_bytes());
        create.extend([255, 255, 0, 0]);
        state.ingest(&create).unwrap();
        assert_eq!(
            state
                .core
                .world_view()
                .unwrap()
                .get_property("1:7", "Transparency"),
            Some(json!(0.25))
        );
        assert_eq!(state.core.journal_stats().records, 0);
        state.ingest(&[131, 1, 1, 7, 0, 0, 0, 0]).unwrap();
        assert_eq!(state.core.world_view().unwrap().node_count(), 0);
        assert_eq!(state.summary()["player_spawned"], false);
    }
    #[test]
    fn marker_replies_wait_for_valid_committed_initial_world_tag() {
        let mut state = owned_world();
        assert!(state.marker(&[132, 1, 2, 3, 4]).is_err());
        state.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        assert!(state.marker(&[132, 1, 2, 3, 4]).unwrap().is_empty());
        let tag = [131, 16, 13, 0, 0, 0, 0];
        assert!(state.ingest(&tag[..6]).is_err());
        assert!(!state.initial_tag);
        assert_eq!(state.markers.len(), 1);
        assert_eq!(
            state.ingest(&tag).unwrap(),
            vec![vec![131, 4, 1, 2, 3, 4, 0]]
        );
        assert_eq!(state.markers.len(), 0);
    }
    #[test]
    fn ping_counts_validate_the_entire_packet_without_manufacturing_replies() {
        let mut payload = vec![131, 5, 0];
        payload.extend([0; 20]);
        payload.extend([0, 0]);
        let counts = PingCounts::from_packet(&payload).unwrap();
        assert_eq!(counts.requests, 1);
        assert_eq!(counts.responses, 0);
        for end in 0..payload.len() {
            assert!(PingCounts::from_packet(&payload[..end]).is_err());
        }
        payload.push(9);
        assert!(PingCounts::from_packet(&payload).is_err());
        let mut state = ReceivedWorld::new(42).unwrap();
        state.pings = counts;
        assert_eq!(state.summary()["application_ping_replies_sent"], 0);
        assert_eq!(
            state.summary()["application_ping_missing_providers"],
            json!(["rust_session_integrity"])
        );
    }
    #[test]
    fn close_report_contains_only_numeric_reason_fields() {
        let mut payload = vec![1, 8];
        payload.extend(12u32.to_be_bytes());
        payload.extend(34u32.to_be_bytes());
        payload.extend(b"private peer reason");
        let result = parse_application_close(&payload, 4).unwrap();
        assert_eq!(
            result,
            json!({"application":4,"reason_class":12,"reason_code":34})
        );
        for end in 0..10 {
            assert!(parse_application_close(&payload[..end], 4).is_none());
        }
    }
    #[test]
    fn receive_failure_report_retains_channel_and_numeric_reset_code() {
        let report = receive_failure_metadata(4, 3, &TransportError::StreamReset { code: 17 });
        assert_eq!(
            report,
            json!({"application":4,"channel":3,"kind":"peer_stream_reset","code":17})
        );
        assert_eq!(
            receive_failure_metadata(6, 1, &TransportError::StreamNotConnected)["kind"],
            "stream_not_connected"
        );
    }
    #[test]
    fn invalid_session_options_fail_before_credentials_or_network() {
        let issued = crate::allocation::test_issued_allocation();
        assert!(run(&issued, 0).is_err());
        assert!(run(&issued, 3601).is_err());
    }

    #[test]
    fn live_owner_offers_implemented_range_without_changing_issued_credentials() {
        let issued = crate::allocation::test_issued_allocation();
        let transport = live_transport_allocation(&issued).unwrap();
        assert_eq!(transport.capabilities, BYTECODE_RANGE_CAPABILITY);
        assert_eq!(issued.capabilities, 0);
        assert_eq!(Some(transport.endpoint), issued.endpoint);
        assert_eq!(Some(transport.backend), issued.backend);
        assert_eq!(Some(&transport.token), issued.token());
        assert_eq!(transport.certificate_sha256, issued.certificate_sha256);
    }

    #[test]
    fn timestamped_physics_decodes_root_frames_isolated_parts_and_remote_world_poses() {
        let cases: Value =
            serde_json::from_str(include_str!("../tests/fixtures/physics-root-frames.json"))
                .unwrap();
        for case in cases.as_array().unwrap() {
            let hex = case["hex"].as_str().unwrap();
            let raw: Vec<u8> = hex
                .as_bytes()
                .chunks_exact(2)
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect();
            let mut state = owned_world();
            state.route_packet(4, 6, &raw).unwrap();
            assert_eq!(state.received_timestamped_packets, 1);
            assert_eq!(
                state.last_remote_physics_timestamp_ms,
                Some(case["timestamp_ms"].as_u64().unwrap())
            );
            assert_eq!(state.received_physics_packets, 1);
            assert_eq!(state.received_physics_roots, 1);
            let decoded = decode_received_physics_packet(&raw[17..]).unwrap();
            assert!(!decoded.stopped_at_complex_subtree);
            assert_eq!(decoded.roots.len(), 1);
            let root = &decoded.roots[0];
            let expected_root = case["root"].as_u64().unwrap();
            assert_eq!(
                root.guid,
                ((expected_root >> 32) as u32, expected_root as u32)
            );
            for axis in 0..3 {
                assert!(
                    (root.position[axis] - case["position"][axis].as_f64().unwrap()).abs() < 0.05
                );
                assert!(
                    (root.linear_velocity[axis] - case["velocity"][axis].as_f64().unwrap()).abs()
                        < 0.05
                );
            }
        }

        // Rotated character root + multi-part isolated batch + complex multi-motor truncation.
        let angle = std::f64::consts::FRAC_PI_3;
        let rotation = [
            angle.cos(),
            0.0,
            angle.sin(),
            0.0,
            1.0,
            0.0,
            -angle.sin(),
            0.0,
            angle.cos(),
        ];
        let rotated_wire = physics_sender::encode_root_frame_with_rotation(
            (1u64 << 32) | 9,
            777_000,
            4,
            [12.5, 64.0, -32.25],
            rotation,
            [4.0, 0.0, -8.0],
            true,
        )
        .unwrap();
        let rotated = decode_received_physics_packet(&rotated_wire[17..]).unwrap();
        assert_eq!(rotated.roots.len(), 1);
        assert_eq!(rotated.roots[0].humanoid_state, 8);
        assert!(!rotated.roots[0].isolated);
        for i in 0..9 {
            assert!((rotated.roots[0].rotation[i] - rotation[i]).abs() < 0.002);
        }

        let batch = vec![
            crate::owned_part_poses::PartFrame {
                id: (1u64 << 32) | 7,
                position: [10.0, 20.0, 30.0],
                rotation,
                linear: [1.0, -2.0, 0.5],
                angular: [0.0, 3.0, 0.0],
            },
            crate::owned_part_poses::PartFrame {
                id: (2u64 << 32) | 11,
                position: [-256.0, 4.0, 512.0],
                rotation: physics_sender::IDENTITY,
                linear: [0.0, 0.0, 0.0],
                angular: [0.0, 0.0, 0.0],
            },
        ];
        let mut batch_wire = physics_sender::encode_owned_parts(888_123, 9, &batch).unwrap();
        // Replace final 0 root-terminator with a multi-motor root followed by arbitrary motor bits:
        batch_wire.pop();
        batch_wire.extend_from_slice(&[1, 99, 0, 0, 0, 0, 1, 8, 5, 0xde, 0xad, 0xbe, 0xef]);

        let mut world = owned_world();
        world.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        let mut create = vec![131, 2, 1];
        create.extend(7u32.to_le_bytes());
        create.extend(0u16.to_le_bytes());
        create.push(0);
        create.extend(0.5f32.to_le_bytes());
        create.extend([255, 255, 0, 0]);
        world.ingest(&create).unwrap();

        world.route_packet(4, 2, &batch_wire).unwrap();
        world.route_packet(4, 2, &[0x1b, 1, 2, 3]).unwrap();
        world.route_packet(4, 6, &[0x85, 1, 2]).unwrap();
        let summary = world.summary();
        assert_eq!(summary["received_timestamped_packets"], 1);
        assert_eq!(summary["last_remote_physics_timestamp_ms"], 888_123);
        assert_eq!(summary["received_physics_packets"], 1);
        assert_eq!(summary["received_physics_roots"], 2);
        assert_eq!(summary["received_physics"]["complex_subtrees_skipped"], 1);
        assert_eq!(summary["received_physics"]["remote_world_roots_observed"], 1);
        assert_eq!(summary["received_physics"]["tracked_remote_roots"], 1);
        assert_eq!(
            summary["received_physics"]["latest_remote_roots"]["1:7"]["remote_timestamp_ms"],
            888_123
        );
        assert_eq!(summary["malformed_aux_packets"], 2);
        assert_eq!(summary["unhandled_game_packets"], json!({}));
    }

    #[test]
    fn touch_transition_batches_decode_bare_and_timestamp_wrapped_frames() {
        let mut world = owned_world();
        let bare = contact_batch(&[((1, 7), (1, 8), true), ((1, 9), (2, 3), false)]).unwrap();
        let compound =
            rove_client_core::replication_out::contact_step_batch(&[((1, 7), (1, 8), true), ((1, 7), (1, 8), false)])
                .unwrap();
        let mut wrapped = vec![0x1b];
        wrapped.extend_from_slice(&45_678u64.to_le_bytes());
        wrapped.extend_from_slice(&2u64.to_le_bytes());
        wrapped.extend_from_slice(&compound);

        world.route_packet(4, 7, &bare).unwrap();
        world.route_packet(4, 7, &wrapped).unwrap();
        // Malformed touch packets: duplicate participant and invalid state > 4.
        world
            .route_packet(4, 7, &[134, 1, 7, 0, 0, 0, 1, 7, 0, 0, 0, 0, 0])
            .unwrap();
        world
            .route_packet(4, 7, &[134, 1, 7, 0, 0, 0, 1, 8, 0, 0, 0, 9, 0])
            .unwrap();

        let summary = world.summary();
        assert_eq!(summary["received_touch_packets"], 2);
        assert_eq!(summary["received_touch_transitions"], 3);
        assert_eq!(summary["received_timestamped_packets"], 1);
        assert_eq!(summary["last_remote_physics_timestamp_ms"], 45_678);
        assert_eq!(summary["malformed_aux_packets"], 2);
        assert_eq!(summary["unhandled_game_packets"], json!({}));
    }

    #[test]
    fn disconnect_and_cluster_packets_record_structured_telemetry() {
        let mut world = owned_world();
        world.route_packet(4, 1, &[21]).unwrap();
        assert_eq!(
            world.summary()["server_disconnect_notification"],
            json!({
                "packet_id": 21,
                "kind": "disconnection_notification",
                "reason_code": null,
                "reason": null,
            })
        );

        world.route_packet(4, 1, &[22]).unwrap();
        assert_eq!(
            world.summary()["server_disconnect_notification"],
            json!({
                "packet_id": 22,
                "kind": "connection_lost",
                "reason_code": null,
                "reason": null,
            })
        );

        world.route_packet(4, 1, &[142]).unwrap();
        assert_eq!(
            world.summary()["server_disconnect_notification"],
            json!({
                "packet_id": 142,
                "kind": "protocol_mismatch",
                "reason_code": 259,
                "reason": null,
            })
        );

        world.route_packet(4, 1, &[146, 0]).unwrap();
        assert_eq!(world.summary()["placeid_verified"], false);
        assert_eq!(
            world.summary()["server_disconnect_notification"],
            json!({
                "packet_id": 146,
                "kind": "placeid_verification_failed",
                "reason_code": 263,
                "reason": null,
            })
        );

        let mut kick = vec![152];
        let msg = b"Kicked by moderator";
        let extra = br#"{"moderator":"auto"}"#;
        kick.extend_from_slice(&(msg.len() as u32).to_le_bytes());
        kick.extend_from_slice(msg);
        kick.extend_from_slice(&(extra.len() as u32).to_le_bytes());
        kick.extend_from_slice(extra);
        world.route_packet(4, 1, &kick).unwrap();

        // ID_CLUSTER (141 / 0x8D): non-streaming and streaming (sub_id=5) Terrain voxel packets.
        let zstd_stub = [0x28u8, 0xb5, 0x2f, 0xfd, 0x00, 0x00, 0x01, 0x00, 0x00];
        let mut cluster_std = vec![141, 1];
        cluster_std.extend_from_slice(&10u32.to_le_bytes());
        cluster_std.extend_from_slice(&(zstd_stub.len() as u32).to_le_bytes());
        cluster_std.extend_from_slice(&512u32.to_le_bytes());
        cluster_std.extend_from_slice(&zstd_stub);

        let mut cluster_stream = vec![141, 1];
        cluster_stream.extend_from_slice(&10u32.to_le_bytes());
        cluster_stream.push(5); // streaming sub_id == 5
        cluster_stream.extend_from_slice(&(-7i32).to_le_bytes());
        cluster_stream.extend_from_slice(&(zstd_stub.len() as u32).to_le_bytes());
        cluster_stream.extend_from_slice(&1024u32.to_le_bytes());
        cluster_stream.extend_from_slice(&zstd_stub);

        world.route_packet(4, 1, &cluster_std).unwrap();
        world.route_packet(4, 2, &cluster_stream).unwrap();

        let summary = world.summary();
        assert_eq!(
            summary["server_disconnect_notification"],
            json!({
                "packet_id": 152,
                "kind": "server_kick",
                "reason_code": 267,
                "reason": "Kicked by moderator",
                "extra": r#"{"moderator":"auto"}"#,
            })
        );
        assert_eq!(summary["received_cluster_packets"], 2);
        assert_eq!(
            summary["received_cluster_bytes"],
            (cluster_std.len() + cluster_stream.len()) as u64
        );
        assert_eq!(summary["received_cluster_uncompressed_bytes"], 1536);
        assert_eq!(summary["handled_auxiliary_packets"]["cluster"], 2);
        assert_eq!(
            summary["handled_auxiliary_packets"]["disconnection_notification"],
            1
        );
        assert_eq!(summary["handled_auxiliary_packets"]["connection_lost"], 1);
        assert_eq!(summary["handled_auxiliary_packets"]["protocol_mismatch"], 1);
        assert_eq!(
            summary["handled_auxiliary_packets"]["placeid_verification"],
            1
        );
        assert_eq!(summary["handled_auxiliary_packets"]["server_kick"], 1);
        assert_eq!(summary["unhandled_game_packets"], json!({}));
    }

    #[test]
    fn destroy_instance_isr_timestamp_and_stream_pin_items_update_session_state() {
        let mut world = owned_world();
        world.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        for id in [7u32, 8u32] {
            let mut create = vec![131, 2, 1];
            create.extend_from_slice(&id.to_le_bytes());
            create.extend_from_slice(&0u16.to_le_bytes());
            create.extend_from_slice(&[255, 255, 0, 0]);
            world.ingest(&create).unwrap();
        }
        assert_eq!(world.core.world_view().unwrap().node_count(), 2);

        // Item 35 (ISRTimestampItem), Item 37 (StreamPinDataItem with count=0 + region + pin),
        // and Item 27 (DestroyInstanceItem batch removing 1:7 and 1:8).
        let mut pkt = vec![131];
        pkt.push(35);
        pkt.extend_from_slice(&4200i32.to_le_bytes());
        pkt.push(37);
        pkt.extend_from_slice(&0u32.to_le_bytes()); // 0 inline instances
        pkt.extend_from_slice(&[0x00, 0x00, 2, 3, (-4i8) as u8]); // absolute i8 region (2, 3, -4)
        pkt.push(1);
        pkt.extend_from_slice(&7u32.to_le_bytes());
        pkt.extend_from_slice(&99i32.to_le_bytes());
        pkt.push(1); // pinned = true
        pkt.push(27);
        pkt.extend_from_slice(&2u32.to_le_bytes());
        pkt.push(1);
        pkt.extend_from_slice(&7u32.to_le_bytes());
        pkt.push(1);
        pkt.extend_from_slice(&8u32.to_le_bytes());
        pkt.push(0); // End Item

        world.ingest(&pkt).unwrap();
        assert_eq!(world.core.world_view().unwrap().node_count(), 0);
        let summary = world.summary();
        assert_eq!(summary["isr_timestamp_items_received"], 1);
        assert_eq!(summary["last_isr_timestamp_step"], 4200);
        assert_eq!(summary["stream_pin_items_received"], 1);
        assert_eq!(summary["unconsumed_receipts"]["streaming_regions"], 1);
        assert_eq!(summary["destroy_instance_batches_received"], 1);
        assert_eq!(summary["destroyed_instances_received"], 2);
        assert!(world.pending_focus.is_some());
    }

    #[test]
    fn worker_routes_all_known_game_and_clock_packets_without_unhandled_leaks() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let trust = PublicTrust::from_files(
            &root.join("inputs/bytecode-signature-v1-public.bin"),
            &root.join("inputs/bytecode-signature-v1-public.json"),
        )
        .unwrap();
        let mut issued = crate::allocation::test_issued_allocation();
        issued.game_id = Some("00000000-0000-0000-0000-000000000001".into());
        let auth = ProgramAuth::for_allocation(&issued, trust).unwrap();
        let (tx, rx) = mpsc::channel(64);
        let (effect_tx, _effect_rx) = mpsc::unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let budget = Arc::new(Semaphore::new(65_536));
        let push = |application: u8, channel: u32, payload: Vec<u8>| {
            let permit = budget.clone().try_acquire_owned().unwrap();
            tx.try_send(Incoming {
                application,
                channel,
                payload,
                received_clock_word: 10,
                _budget: permit,
            })
            .unwrap();
        };

        // Feature config (with case-insensitive DebugAdaptivePVCompressor="False"), pre-globals marker
        // (both 132 and shuffled 176), extended IDA ping (flags=0x10), physics (133 & 231),
        // touches (134 & 189), cluster (141), PlaceId verification (146), kick (152 & 250),
        // every IDA-verified App 4 auxiliary ID, and App 6 (ch 1|2|3) + App 0 frames.
        let mut feature_cfg = vec![0x93, 1, 1, 0];
        let flag_name = b"DebugAdaptivePVCompressor";
        feature_cfg.extend_from_slice(&(flag_name.len() as u16).to_le_bytes());
        feature_cfg.extend_from_slice(flag_name);
        feature_cfg.extend_from_slice(&5u16.to_le_bytes());
        feature_cfg.extend_from_slice(b"False");
        push(4, 1, feature_cfg);
        push(4, 2, vec![132, 1, 2, 3, 4]);
        push(4, 2, vec![176, 5, 6, 7, 8]);
        let mut ping = vec![131, 5, 0x10];
        ping.extend_from_slice(&[0; 21]);
        ping.extend_from_slice(&1.5f32.to_le_bytes());
        ping.push(0);
        push(4, 3, ping);
        push(
            4,
            6,
            physics_sender::encode_root_frame((1u64 << 32) | 5, 500, 1, [0.0; 3], [0.0; 3], true)
                .unwrap(),
        );
        push(4, 2, vec![133, 0]);
        push(4, 2, vec![231, 0]);
        push(4, 7, contact_batch(&[((1, 2), (1, 3), true)]).unwrap());
        let mut alt_touch = contact_batch(&[((1, 4), (1, 5), false)]).unwrap();
        alt_touch[0] = 189;
        push(4, 7, alt_touch);
        push(4, 1, vec![14, 1, 2, 3, 4]);
        push(4, 1, vec![15, 5, 6, 7, 8]);
        push(4, 1, vec![16]);
        push(4, 1, vec![21]);
        push(4, 1, vec![146, 1]);
        let mut cluster = vec![141, 1];
        cluster.extend_from_slice(&9u32.to_le_bytes());
        cluster.extend_from_slice(&4u32.to_le_bytes());
        cluster.extend_from_slice(&64u32.to_le_bytes());
        cluster.extend_from_slice(&[0x28, 0xb5, 0x2f, 0xfd]);
        push(4, 1, cluster.clone());
        let mut kick = vec![250];
        kick.extend_from_slice(&6u32.to_le_bytes());
        kick.extend_from_slice(b"Closed");
        kick.extend_from_slice(&0u32.to_le_bytes());
        push(4, 1, kick);
        for kind in [
            130u8, 135, 136, 137, 139, 140, 144, 145, 154, 162, 163, 164, 165, 166, 181, 191, 203,
            204, 205, 207,
        ] {
            push(4, 1, vec![kind, 0]);
        }
        push(6, 1, vec![3; 25]);
        push(6, 2, vec![3; 25]);
        push(6, 3, vec![3; 33]);
        push(0, 0, vec![0, 0]);
        drop(tx);

        let report = worker(
            auth,
            issued.user_id,
            rx,
            effect_tx,
            stop,
            None,
            PropertyAcknowledgments::new(),
            false,
            Arc::new(Mutex::new(PhysicsOutput::default())),
        );
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["unhandled_game_packets"], json!({}), "{report}");
        assert_eq!(report["malformed_aux_packets"], 0, "{report}");
        assert_eq!(report["server_feature_count"], 1);
        assert_eq!(
            report["instance_state_replication"]["legacy_pv_enabled"],
            true
        );
        assert_eq!(report["placeid_verified"], true);
        assert_eq!(report["received_timestamped_packets"], 1);
        assert_eq!(report["received_physics_packets"], 3);
        assert_eq!(report["received_physics_roots"], 1);
        assert_eq!(report["received_touch_packets"], 2);
        assert_eq!(report["received_touch_transitions"], 2);
        assert_eq!(report["received_cluster_packets"], 1);
        assert_eq!(report["received_cluster_bytes"], cluster.len() as u64);
        assert_eq!(
            report["server_disconnect_notification"]["reason"],
            "Closed"
        );
        assert_eq!(report["handled_auxiliary_packets"]["app6_time_sync"], 3);
        assert_eq!(report["handled_auxiliary_packets"]["app0_control"], 1);

        // Verify genuinely unknown App 4 packet IDs still surface in unhandled_game_packets.
        let mut unknown_check = owned_world();
        unknown_check.route_packet(4, 1, &[254, 1, 2]).unwrap();
        assert_eq!(
            unknown_check.summary()["unhandled_game_packets"],
            json!({"254": 1})
        );
    }
}
#[cfg(test)]
mod runtime_tests {
    use super::*;
    fn engine_world() -> ReceivedWorld {
        use rove_client_core::schema::{ClassDesc, PropertyDesc, Schema};
        let classes = [
            ("Workspace", vec![]),
            ("Players", vec![]),
            ("Player", vec![0]),
            ("Part", vec![1]),
        ]
        .into_iter()
        .enumerate()
        .map(|(id, (name, properties))| ClassDesc {
            id,
            name: name.into(),
            properties,
            events: vec![],
            isr_properties: vec![],
            unknown_u16: 0,
        })
        .collect();
        let properties = vec![
            PropertyDesc {
                id: 0,
                class: 2,
                name: "UserId".into(),
                type_id: 12,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 1,
                class: 3,
                name: "Transparency".into(),
                type_id: 11,
                enum_id: None,
                lr_type: None,
            },
        ];
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes,
            properties,
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 2,
            decoded_bytes: 0,
        };
        ReceivedWorld::with_core(SessionCore::with_schema(schema, 8, 65536).unwrap(), 42).unwrap()
    }
    fn spawn_schema() -> rove_client_core::schema::Schema {
        use rove_client_core::schema::{ClassDesc, PropertyDesc, Schema};
        let classes = [
            ("Players", vec![]),
            ("Player", vec![0, 1, 2]),
            ("Workspace", vec![]),
            ("Model", vec![3]),
            ("Humanoid", vec![4]),
            ("Part", vec![5]),
        ]
        .into_iter()
        .enumerate()
        .map(|(id, (name, properties))| ClassDesc {
            id,
            name: name.into(),
            properties,
            events: vec![],
            isr_properties: vec![],
            unknown_u16: 0,
        })
        .collect();
        let properties = [
            (0, 2, "UserId", 12),
            (1, 2, "Character", 12),
            (2, 2, "GameplayPaused", 9),
            (3, 3, "PrimaryPart", 12),
            (4, 4, "Health", 11),
            (5, 5, "CFrame", 27),
        ]
        .into_iter()
        .map(|(id, class, name, type_id)| PropertyDesc {
            id,
            class,
            name: name.into(),
            type_id,
            enum_id: None,
            lr_type: None,
        })
        .collect();
        Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes,
            properties,
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 6,
            decoded_bytes: 0,
        }
    }

    fn spawn_snapshot() -> Value {
        json!({"version":1,"sequence":0,"nodes":[
            {"id":"1:1","class_name":"Players","parent":null,"properties":{}},
            {"id":"1:2","class_name":"Player","parent":"1:1","properties":{"UserId":42,"Character":{"$ref":"1:3"},"GameplayPaused":true}},
            {"id":"1:3","class_name":"Model","parent":"1:4","properties":{"PrimaryPart":{"$ref":"1:6"}}},
            {"id":"1:4","class_name":"Workspace","parent":null,"properties":{}},
            {"id":"1:5","class_name":"Humanoid","parent":"1:3","properties":{"Health":100}},
            {"id":"1:6","class_name":"Part","name":"HumanoidRootPart","parent":"1:3","properties":{"CFrame":{"position":[64,128,-64]}}}
        ]})
    }

    #[test]
    fn spawn_and_region_evidence_gate_the_native_resume_packet() {
        let schema = spawn_schema();
        let world = rove_client_core::world::WorldStore::from_snapshot(&spawn_snapshot()).unwrap();
        let regions = vec![json!({"coordinate":[1,2,-1],"radius":1,"version":1})];
        let evidence = evaluate_spawn_evidence(&schema, &world.view(), "1:2".into(), &regions);
        assert!(evidence.player_spawned);
        assert!(evidence.spawn_region_received);
        assert_eq!(evidence.pause_property_id, Some(2));
        let packet = streaming_ready(
            (1, 2),
            2,
            9,
            StreamingEvidence {
                player_spawned: evidence.player_spawned,
                spawn_region_received: evidence.spawn_region_received,
            },
        )
        .unwrap();
        assert_eq!(packet, [131, 3, 1, 2, 0, 0, 0, 2, 0, 0, 0, 0]);

        let uncovered = evaluate_spawn_evidence(&schema, &world.view(), "1:2".into(), &[]);
        assert!(uncovered.player_spawned);
        assert!(!uncovered.spawn_region_received);
        assert!(streaming_ready(
            (1, 2),
            2,
            9,
            StreamingEvidence {
                player_spawned: uncovered.player_spawned,
                spawn_region_received: uncovered.spawn_region_received,
            },
        )
        .is_err());

        let mut missing_humanoid = spawn_snapshot();
        missing_humanoid["nodes"]
            .as_array_mut()
            .unwrap()
            .retain(|node| node["id"] != "1:5");
        let world = rove_client_core::world::WorldStore::from_snapshot(&missing_humanoid).unwrap();
        let evidence = evaluate_spawn_evidence(&schema, &world.view(), "1:2".into(), &regions);
        assert!(!evidence.player_spawned);
    }

    fn fixture_globals() -> Vec<u8> {
        let mut packet = vec![129, 0, 0, 0, 0, 0, 0, 0, 1, 2];
        for (id, class) in [(1u32, 0u16), (2, 1)] {
            packet.push(1);
            packet.extend(id.to_le_bytes());
            packet.extend(class.to_le_bytes());
            packet.extend([0, 0]);
        }
        packet
    }
    fn fixture_create(id: u32, class: u16, property: &[u8], parent: u32) -> Vec<u8> {
        let mut packet = vec![131, 2, 1];
        packet.extend(id.to_le_bytes());
        packet.extend(class.to_le_bytes());
        packet.push(0);
        packet.extend(property);
        packet.extend([255, 255]);
        packet.push(1);
        packet.extend(parent.to_le_bytes());
        packet.push(0);
        packet
    }
    fn ack_world() -> ReceivedWorld {
        use rove_client_core::schema::{ClassDesc, PropertyDesc, Schema};
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![ClassDesc {
                id: 0,
                name: "Part".into(),
                properties: vec![0],
                events: vec![],
                isr_properties: vec![],
                unknown_u16: 0,
            }],
            properties: vec![PropertyDesc {
                id: 0,
                class: 0,
                name: "CFrame".into(),
                type_id: 27,
                enum_id: None,
                lr_type: None,
            }],
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 1,
            decoded_bytes: 0,
        };
        ReceivedWorld::with_core(SessionCore::with_schema(schema, 8, 65536).unwrap(), 42).unwrap()
    }

    fn cframe_set(id: u32, reset: bool) -> Vec<u8> {
        let mut packet = vec![131, 3, 1];
        packet.extend(id.to_le_bytes());
        packet.extend(0u16.to_le_bytes());
        packet.push(u8::from(reset));
        packet.extend(1.0f32.to_le_bytes());
        packet.extend(2.0f32.to_le_bytes());
        packet.extend(3.0f32.to_le_bytes());
        packet.push(2);
        packet.push(0);
        packet
    }

    #[test]
    fn received_instance_state_uses_live_world_receipts_without_property_acks() {
        let mut schema = ack_world().core.schema().unwrap().clone();
        schema.classes[0].properties.clear();
        schema.classes[0].isr_properties = vec![0];
        schema.properties[0].name = "ReplicationPV".into();
        schema.properties[0].type_id = 57;
        let core = SessionCore::with_schema(schema, 8, 65536).unwrap();
        let mut world = ReceivedWorld::with_core(core, 42).unwrap();
        world.core.set_instance_state_legacy_pv(true);
        world.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        let mut create = vec![131, 2, 1];
        create.extend(7u32.to_le_bytes());
        create.extend([0, 0, 255, 255, 0, 0]);
        world.ingest(&create).unwrap();
        let mut packet = vec![161];
        packet.extend(100u32.to_le_bytes());
        packet.extend(1u32.to_le_bytes());
        packet.extend(0i32.to_le_bytes());
        packet.extend([1, 0, 0, 0, 1]);
        packet.extend(7u32.to_le_bytes());
        packet.extend([0, 0, 1, 0]);
        packet.extend(1u64.to_le_bytes());
        packet.extend([1, 0, 0xe1]);
        let before = world.core.world_sequence().unwrap();
        assert!(world.ingest_at(&packet, 200).unwrap().is_empty());
        assert_eq!(world.core.world_sequence(), Some(before + 1));
        assert_eq!(world.core.instance_state_report()["records_applied"], 1);
        assert!(world.ready_property_ack.is_none());
        assert_eq!(world.core.world_view().unwrap().get_property("1:7", "ReplicationPV").unwrap()["position"], json!([0.,0.,0.]));
        packet.pop();
        assert!(world.ingest_at(&packet, 300).unwrap().is_empty());
        assert_eq!(world.core.world_sequence(), Some(before + 1));
        assert_eq!(world.core.instance_state_report()["packets_rejected"], 1);
    }

    #[test]
    fn cframe_receipts_prepare_and_commit_native_acknowledgements() {
        let mut world = ack_world();
        world.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        let mut create = vec![131, 2, 1];
        create.extend(7u32.to_le_bytes());
        create.extend(0u16.to_le_bytes());
        create.push(0);
        create.extend(1.0f32.to_le_bytes());
        create.extend(2.0f32.to_le_bytes());
        create.extend(3.0f32.to_le_bytes());
        create.push(2);
        create.extend([255, 255, 0, 0]);
        world.ingest(&create).unwrap();
        assert!(world.ready_property_ack.take().is_none());

        world.ingest_at(&cframe_set(7, false), 100).unwrap();
        let first = world.ready_property_ack.take().unwrap();
        assert_eq!(
            first.payload(),
            rove_client_core::property_acknowledgments::encode_property_ack((1, 7), 0, 1, 24)
                .unwrap()
                .as_slice()
        );
        world.property_acks.commit(first.id(), true).unwrap();

        world.ingest_at(&cframe_set(7, false), 200).unwrap();
        let second = world.ready_property_ack.take().unwrap();
        assert_eq!(
            second.payload(),
            rove_client_core::property_acknowledgments::encode_property_ack((1, 7), 0, 2, 48)
                .unwrap()
                .as_slice()
        );
        world.property_acks.commit(second.id(), true).unwrap();
        assert_eq!(world.property_acks.report()["replies_sent"], 2);
        assert_eq!(world.property_acks.report()["pending"], 0);
        assert_eq!(world.simulation_clock.step, 48);

        // Independent network channels may arrive in the reverse timestamp
        // order. Their actual local processing clock still advances normally.
        world.prediction_started = Instant::now() - Duration::from_millis(300);
        for received_clock_word in [u32::MAX, 1] {
            let message=Incoming {application:4,channel:1,payload:cframe_set(7,false),
                received_clock_word,_budget:Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap()};
            world.ingest_received(&message).unwrap();
            let ack=world.ready_property_ack.take().unwrap();
            world.property_acks.commit(ack.id(),true).unwrap();
        }
        assert_eq!(world.property_acks.report()["replies_sent"],4);
        assert!(world.simulation_clock.step>=72 && world.simulation_clock.step<1000);
    }

    #[test]
    fn remote_callback_reply_is_encoded_after_an_idle_poll() {
        use rove_client_core::schema::{ClassDesc, EventArgument, EventDesc, PropertyDesc, Schema};
        let argument = |type_id| EventArgument {
            type_id,
            enum_id: 0,
        };
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![
                ClassDesc {
                    id: 0,
                    name: "Players".into(),
                    properties: vec![],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 1,
                    name: "Player".into(),
                    properties: vec![0],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 2,
                    name: "RemoteFunction".into(),
                    properties: vec![],
                    events: vec![0, 1, 2, 5],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 3,
                    name: "RemoteEvent".into(),
                    properties: vec![],
                    events: vec![3],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 4,
                    name: "UnreliableRemoteEvent".into(),
                    properties: vec![],
                    events: vec![4],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 5,
                    name: "ProximityPrompt".into(),
                    properties: vec![],
                    events: vec![6],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 6,
                    name: "Part".into(),
                    properties: vec![1],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
            ],
            properties: vec![
                PropertyDesc {
                    id: 0,
                    class: 1,
                    name: "UserId".into(),
                    type_id: 12,
                    enum_id: None,
                    lr_type: None,
                },
                PropertyDesc {
                    id: 1,
                    class: 6,
                    name: "NetworkOwnerV3".into(),
                    type_id: 12,
                    enum_id: None,
                    lr_type: None,
                },
            ],
            events: vec![
                EventDesc {
                    id: 0,
                    class: 2,
                    name: "RemoteOnInvokeClient".into(),
                    arguments: vec![argument(10), argument(29)],
                },
                EventDesc {
                    id: 1,
                    class: 2,
                    name: "RemoteOnInvokeSuccess".into(),
                    arguments: vec![argument(10), argument(29)],
                },
                EventDesc {
                    id: 2,
                    class: 2,
                    name: "RemoteOnInvokeError".into(),
                    arguments: vec![argument(10), argument(2)],
                },
                EventDesc {
                    id: 3,
                    class: 3,
                    name: "OnRemoteServerEvent".into(),
                    arguments: vec![argument(29)],
                },
                EventDesc {
                    id: 4,
                    class: 4,
                    name: "OnRemoteServerEvent".into(),
                    arguments: vec![argument(29)],
                },
                EventDesc {
                    id: 5,
                    class: 2,
                    name: "RemoteOnInvokeServer".into(),
                    arguments: vec![argument(10), argument(28), argument(29)],
                },
                EventDesc {
                    id: 6,
                    class: 5,
                    name: "TriggeredActionReplicated".into(),
                    arguments: vec![argument(69)],
                },
            ],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 1,
            decoded_bytes: 0,
        };
        let mut world =
            ReceivedWorld::with_core(SessionCore::with_schema(schema, 8, 65536).unwrap(), 42)
                .unwrap();
        world.engine = Some(
            LiveRuntime::new(
                RuntimeConfig::owned_fixture(
                    "local p=game:GetService('Players'); local r=p:FindFirstChildWhichIsA('RemoteFunction'); task.spawn(function() shared.serverResult=table.pack(pcall(function() return r:InvokeServer(5) end)) end); r.OnClientInvoke=function(x,frame) task.wait(.005); if x==45 then local v=shared.serverError; if v then return v[1],v[2] end; return false,'pending' end; if x==44 then task.spawn(function() shared.serverError=table.pack(pcall(function() return r:InvokeServer('fail') end)) end); return 'started' end; if x==43 then return frame end; if x==42 then local v=shared.serverResult; if v then return v[1],v[2],v[3],v[4] end; return false,'pending' end; if x==0 then error('expected failure') end; return x+1 end; p:FindFirstChildWhichIsA('RemoteEvent'):FireServer('hello',2); p:FindFirstChildWhichIsA('UnreliableRemoteEvent'):FireServer(true); fireproximityprompt(p:FindFirstChildWhichIsA('ProximityPrompt')); local parts={}; for _,child in p:GetChildren() do if child:IsA('Part') then table.insert(parts,child) end end; firetouchinterest(parts[1],parts[2],true); firetouchinterest(parts[1],parts[2],false); return true",
                ),
                "remote-reply-test".into(),
            )
            .unwrap(),
        );
        world
            .ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0])
            .unwrap();
        world
            .ingest(&fixture_create(2, 1, &42f64.to_le_bytes(), 1))
            .unwrap();
        world
            .ingest(&[131, 2, 1, 3, 0, 0, 0, 2, 0, 255, 255, 1, 1, 0, 0, 0, 0])
            .unwrap();
        world
            .ingest(&[131, 2, 1, 4, 0, 0, 0, 3, 0, 255, 255, 1, 1, 0, 0, 0, 0])
            .unwrap();
        world
            .ingest(&[131, 2, 1, 5, 0, 0, 0, 4, 0, 255, 255, 1, 1, 0, 0, 0, 0])
            .unwrap();
        world
            .ingest(&[131, 2, 1, 6, 0, 0, 0, 5, 0, 255, 255, 1, 1, 0, 0, 0, 0])
            .unwrap();
        world
            .ingest(&fixture_create(7, 6, &1f64.to_le_bytes(), 1))
            .unwrap();
        world
            .ingest(&fixture_create(8, 6, &1f64.to_le_bytes(), 1))
            .unwrap();
        world.ingest(&[131, 16, 13, 0, 0, 0, 0]).unwrap();

        let mut request = vec![131, 7, 1, 3, 0, 0, 0, 0, 0, 82, 1, 12];
        request.extend(2f64.to_le_bytes());
        request.push(0);
        world.ingest(&request).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if world
                .ready_rpc_outbound
                .iter()
                .any(|packet| packet.kind == RpcOutboundKind::ClientReply)
                && world
                    .ready_rpc_outbound
                    .iter()
                    .any(|packet| packet.kind == RpcOutboundKind::ServerCall)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut expected = vec![131, 7, 1, 3, 0, 0, 0, 1, 0, 82, 1, 12];
        expected.extend(3f64.to_le_bytes());
        expected.push(0);
        let replies = world
            .ready_rpc_outbound
            .iter()
            .filter(|packet| packet.kind == RpcOutboundKind::ClientReply)
            .collect::<Vec<_>>();
        assert_eq!(
            replies,
            vec![&EncodedRpcPacket {
                channel: 1,
                kind: RpcOutboundKind::ClientReply,
                payload: expected,
            }]
        );
        let reliable = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| {
                packet.kind == RpcOutboundKind::ServerEvent
                    && packet.channel == 1
                    && packet.payload.get(3) == Some(&4)
            })
            .unwrap();
        let mut expected = vec![131, 7, 1, 4, 0, 0, 0, 3, 0, 2, 2, 5];
        expected.extend(b"hello");
        expected.push(12);
        expected.extend(2f64.to_le_bytes());
        expected.push(0);
        assert_eq!(reliable.payload, expected);
        let unreliable = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| packet.kind == RpcOutboundKind::ServerEvent && packet.channel == 3)
            .unwrap();
        assert_eq!(
            unreliable.payload,
            vec![131, 7, 1, 5, 0, 0, 0, 4, 0, 1, 9, 1, 0]
        );
        let reflected = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| {
                packet.kind == RpcOutboundKind::ServerEvent && packet.payload.get(3) == Some(&6)
            })
            .unwrap();
        assert_eq!(
            reflected.payload,
            vec![131, 7, 1, 6, 0, 0, 0, 6, 0, 1, 2, 0, 0, 0, 0]
        );
        let touch = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| packet.kind == RpcOutboundKind::TouchContact)
            .unwrap();
        assert_eq!(touch.channel, 7);
        assert_eq!(
            touch.payload,
            vec![134, 1, 7, 0, 0, 0, 1, 8, 0, 0, 0, 0, 1, 7, 0, 0, 0, 1, 8, 0, 0, 0, 3, 0]
        );
        let call = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| packet.kind == RpcOutboundKind::ServerCall)
            .unwrap();
        let mut expected = vec![131, 7, 1, 3, 0, 0, 0, 5, 0, 2, 1, 2, 0, 0, 0, 1, 12];
        expected.extend(5f64.to_le_bytes());
        expected.push(0);
        assert_eq!(call.payload, expected);
        assert_eq!(world.ready_rpc_outbound.len(), 6);
        assert_eq!(world.rpc.as_ref().unwrap().pending_len(), 1);
        world.flush_rpc_outbound().unwrap();
        assert_eq!(world.ready_rpc_outbound.len(), 6);

        world.ready_rpc_outbound.clear();
        let mut response = vec![131, 7, 1, 3, 0, 0, 0, 1, 0, 2, 3, 2, 6];
        response.extend(b"server");
        response.extend([30, 1, 12]);
        response.extend(7f64.to_le_bytes());
        response.extend([0, 0]);
        world.ingest(&response).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if world
                .engine
                .as_mut()
                .unwrap()
                .active_remote_server_requests()
                .unwrap()
                .is_empty()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(world
            .engine
            .as_mut()
            .unwrap()
            .active_remote_server_requests()
            .unwrap()
            .is_empty());

        let mut query = vec![131, 7, 1, 3, 0, 0, 0, 0, 0, 86, 1, 12];
        query.extend(42f64.to_le_bytes());
        query.push(0);
        world.ingest(&query).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if !world.ready_rpc_outbound.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut expected = vec![131, 7, 1, 3, 0, 0, 0, 1, 0, 86, 4, 9, 1, 2, 6];
        expected.extend(b"server");
        expected.extend([30, 1, 12]);
        expected.extend(7f64.to_le_bytes());
        expected.extend([0, 0]);
        assert_eq!(
            world.ready_rpc_outbound,
            vec![EncodedRpcPacket {
                channel: 1,
                kind: RpcOutboundKind::ClientReply,
                payload: expected,
            }]
        );
        assert_eq!(world.rpc.as_ref().unwrap().pending_len(), 0);

        world.ready_rpc_outbound.clear();
        let mut start_error = vec![131, 7, 1, 3, 0, 0, 0, 0, 0, 88, 1, 12];
        start_error.extend(44f64.to_le_bytes());
        start_error.push(0);
        world.ingest(&start_error).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if world
                .ready_rpc_outbound
                .iter()
                .any(|packet| packet.kind == RpcOutboundKind::ClientReply)
                && world
                    .ready_rpc_outbound
                    .iter()
                    .any(|packet| packet.kind == RpcOutboundKind::ServerCall)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let call = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| packet.kind == RpcOutboundKind::ServerCall)
            .unwrap();
        assert_eq!(
            call.payload,
            vec![131, 7, 1, 3, 0, 0, 0, 5, 0, 4, 1, 2, 0, 0, 0, 1, 2, 4, b'f', b'a', b'i', b'l', 0]
        );
        let reply = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| packet.kind == RpcOutboundKind::ClientReply)
            .unwrap();
        assert_eq!(
            reply.payload,
            vec![
                131, 7, 1, 3, 0, 0, 0, 1, 0, 88, 1, 2, 7, b's', b't', b'a', b'r', b't', b'e', b'd',
                0
            ]
        );

        world.ready_rpc_outbound.clear();
        world
            .ingest(&[131, 7, 1, 3, 0, 0, 0, 1, 0, 2, 0, 0])
            .unwrap();
        assert!(world.ready_rpc_outbound.is_empty());
        assert_eq!(world.summary()["remote_server_results_received"], 1);

        let mut server_error = vec![131, 7, 1, 3, 0, 0, 0, 2, 0, 4, 6];
        server_error.extend(b"denied");
        server_error.push(0);
        world.ingest(&server_error).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if world
                .engine
                .as_mut()
                .unwrap()
                .active_remote_server_requests()
                .unwrap()
                .is_empty()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(world
            .engine
            .as_mut()
            .unwrap()
            .active_remote_server_requests()
            .unwrap()
            .is_empty());

        let mut query_error = vec![131, 7, 1, 3, 0, 0, 0, 0, 0, 90, 1, 12];
        query_error.extend(45f64.to_le_bytes());
        query_error.push(0);
        world.ingest(&query_error).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if !world.ready_rpc_outbound.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut expected = vec![131, 7, 1, 3, 0, 0, 0, 1, 0, 90, 2, 9, 0, 2, 6];
        expected.extend(b"denied");
        expected.push(0);
        assert_eq!(
            world.ready_rpc_outbound,
            vec![EncodedRpcPacket {
                channel: 1,
                kind: RpcOutboundKind::ClientReply,
                payload: expected,
            }]
        );
        assert_eq!(world.summary()["remote_server_results_received"], 2);
        assert_eq!(world.summary()["remote_server_errors_received"], 1);
        assert_eq!(world.rpc.as_ref().unwrap().pending_len(), 0);

        world.ready_rpc_outbound.clear();
        let mut request = vec![131, 7, 1, 3, 0, 0, 0, 0, 0, 13, 1, 12];
        request.extend(0f64.to_le_bytes());
        request.push(0);
        world.ingest(&request).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if !world.ready_rpc_outbound.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut expected = vec![131, 7, 1, 3, 0, 0, 0, 2, 0, 13, 37];
        expected.extend(b"persistent-source:1: expected failure");
        expected.push(0);
        assert_eq!(
            world.ready_rpc_outbound,
            vec![EncodedRpcPacket {
                channel: 1,
                kind: RpcOutboundKind::ClientReply,
                payload: expected,
            }]
        );
        assert_eq!(world.rpc.as_ref().unwrap().pending_len(), 0);

        world.ready_rpc_outbound.clear();
        let mut request = vec![131, 7, 1, 3, 0, 0, 0, 0, 0, 88, 2, 12];
        request.extend(43f64.to_le_bytes());
        request.push(27);
        for component in [1f32, 2.0, 3.0] {
            request.extend(component.to_le_bytes());
        }
        request.extend([17, 0]);
        world.ingest(&request).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if !world.ready_rpc_outbound.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut expected = vec![131, 7, 1, 3, 0, 0, 0, 1, 0, 88, 1, 27];
        for component in [1f32, 2.0, 3.0] {
            expected.extend(component.to_le_bytes());
        }
        expected.extend([17, 0]);
        assert_eq!(
            world.ready_rpc_outbound,
            vec![EncodedRpcPacket {
                channel: 1,
                kind: RpcOutboundKind::ClientReply,
                payload: expected,
            }]
        );
        let report = world.finish_engine().unwrap();
        assert_eq!(report["ok"], true, "{report}");
    }

    #[test]
    fn live_world_drives_one_persistent_vm_with_late_local_player_and_ordered_events() {
        let mut world = engine_world();
        let source = r#"
            assert(game:IsLoaded())
            local player=game:GetService('Players').LocalPlayer
            assert(player and player.UserId==42)
            local part=workspace.ChildAdded:Wait()
            assert(part:IsA('Part') and part.Transparency==0.25)
            local localPart=Instance.new('Part'); localPart.Parent=workspace
            assert(localPart:IsDescendantOf(game)); localPart:Destroy()
            return player.UserId,part.Transparency,localPart.Parent==nil
        "#;
        world.engine = Some(
            LiveRuntime::new(
                RuntimeConfig::owned_fixture(source),
                "owned-test-session".into(),
            )
            .unwrap(),
        );
        world.ingest(&fixture_globals()).unwrap();
        world
            .ingest(&fixture_create(3, 2, &42f64.to_le_bytes(), 2))
            .unwrap();
        assert_eq!(world.local_player().unwrap().as_deref(), Some("1:3"));
        world.ingest(&[131, 16, 13, 0, 0, 0, 0]).unwrap();
        world
            .ingest(&fixture_create(4, 3, &0.25f32.to_le_bytes(), 1))
            .unwrap();
        let report = world.finish_engine().unwrap();
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["snapshot_initializations"], 1);
        assert_eq!(report["unapplied_queue_records"], 0);
        assert_eq!(report["source_completed_successfully"], true, "{report}");
        assert_eq!(report["script_result"]["values"], json!([42.0, 0.25, true]));
        assert_eq!(world.core.journal_stats().records, 0);
        assert_eq!(world.core.world_view().unwrap().node_count(), 4);
    }
    #[test]
    fn session_player_resolution_is_unique_and_uses_received_identity() {
        let mut world = engine_world();
        world.ingest(&fixture_globals()).unwrap();
        world
            .ingest(&fixture_create(3, 2, &41f64.to_le_bytes(), 2))
            .unwrap();
        assert_eq!(world.local_player().unwrap(), None);
        world
            .ingest(&fixture_create(4, 2, &42f64.to_le_bytes(), 2))
            .unwrap();
        assert_eq!(world.local_player().unwrap().as_deref(), Some("1:4"));
        world
            .ingest(&fixture_create(5, 2, &42f64.to_le_bytes(), 2))
            .unwrap();
        assert_eq!(
            world.local_player().unwrap_err(),
            "ambiguous-session-player"
        );
    }

    #[test]
    fn authored_script_errors_do_not_stop_the_live_world_consumer() {
        for source in ["error('owned script failure')", "local = syntax_error"] {
            let mut world = engine_world();
            world.engine = Some(
                LiveRuntime::new(RuntimeConfig::owned_fixture(source), "owned-session".into())
                    .unwrap(),
            );
            world.ingest(&fixture_globals()).unwrap();
            world
                .ingest(&fixture_create(3, 2, &42f64.to_le_bytes(), 2))
                .unwrap();
            world.ingest(&[131, 16, 13, 0, 0, 0, 0]).unwrap();
            world
                .ingest(&fixture_create(4, 3, &0.25f32.to_le_bytes(), 1))
                .unwrap();
            let report = world.finish_engine().unwrap();
            assert_eq!(report["ok"], true, "{report}");
            assert_eq!(report["script_result"]["ok"], false, "{report}");
            assert_eq!(report["source_completed_successfully"], false);
            assert_eq!(report["updates_applied"], 4);
            assert_eq!(report["last_applied_sequence"], 4);
            assert_eq!(report["unapplied_queue_records"], 0);
        }
    }

    #[test]
    fn locate_character_root_resolves_humanoid_rootpart_primarypart_hrp_child_and_r6_torso() {
        let base = |char_props: Value, hum_props: Value, root_name: &str| {
            rove_client_core::world::WorldStore::from_snapshot(&json!({
                "version": 1,
                "sequence": 1,
                "nodes": [
                    {"id": "1:1", "class_name": "Workspace", "parent": null, "properties": {}},
                    {"id": "1:2", "class_name": "Model", "parent": "1:1", "properties": char_props},
                    {"id": "1:3", "class_name": "Humanoid", "parent": "1:2", "properties": hum_props},
                    {"id": "1:4", "class_name": "Part", "name": root_name, "parent": "1:2", "properties": {
                        "CFrame": {"position": [10.0, 5.0, -2.0]}
                    }}
                ]
            }))
            .unwrap()
        };

        // 1. Humanoid.RootPart wins even when Character.PrimaryPart is unset and name is custom:
        let s1 = base(json!({}), json!({"RootPart": {"$ref": "1:4"}}), "CustomRoot");
        assert_eq!(
            locate_character_root(&s1.view(), "1:2", None, None).as_deref(),
            Some("1:4")
        );

        // 2. Character.PrimaryPart resolves when Humanoid.RootPart is unset:
        let s2 = base(json!({"PrimaryPart": {"$ref": "1:4"}}), json!({}), "Root");
        assert_eq!(
            locate_character_root(&s2.view(), "1:2", None, None).as_deref(),
            Some("1:4")
        );

        // 3. Streamed R15 child "HumanoidRootPart" resolves when both refs are unset:
        let s3 = base(json!({}), json!({}), "HumanoidRootPart");
        assert_eq!(
            locate_character_root(&s3.view(), "1:2", None, None).as_deref(),
            Some("1:4")
        );

        // 4. Classic R6 child "Torso" resolves when PrimaryPart and HRP are absent:
        let s4 = base(json!({}), json!({}), "Torso");
        assert_eq!(
            locate_character_root(&s4.view(), "1:2", None, None).as_deref(),
            Some("1:4")
        );
    }

    #[test]
    fn pre_ready_prediction_and_owned_part_isr_errors_do_not_brick_physics() {
        // Uninitialized session (no schema, no globals, no world_view): returns Ok(None) cleanly.
        let mut unready = ReceivedWorld::new(42).unwrap();
        unready.physics_enabled = true;
        assert_eq!(unready.advance_prediction().unwrap(), None);
        assert_eq!(unready.physics_error, None);

        // Session with globals + player, plus an unencodable OwnedPartCFrame intent
        // (schema has Part without ISR ReplicationPV): owned part is rejected, character
        // prediction continues, and physics_error stays None!
        let mut world = engine_world();
        world.physics_enabled = true;
        world.ingest(&fixture_globals()).unwrap();
        assert_eq!(world.advance_prediction().unwrap(), None);
        world
            .ingest(&fixture_create(3, 2, &42f64.to_le_bytes(), 2))
            .unwrap();
        assert_eq!(world.advance_prediction().unwrap(), None);
        assert_eq!(world.physics_error, None);
    }

    #[cfg(feature = "rust-host")]
    #[test]
    fn live_physics_packet_forwards_remote_player_pose_into_luau_vm() {
        use rove_client_core::schema::{ClassDesc, PropertyDesc, Schema};
        let classes = [
            ("Workspace", vec![]),
            ("Players", vec![]),
            ("Player", vec![0, 1]),
            ("Model", vec![2]),
            ("Part", vec![3, 4]),
        ]
        .into_iter()
        .enumerate()
        .map(|(id, (name, properties))| ClassDesc {
            id,
            name: name.into(),
            properties,
            events: vec![],
            isr_properties: vec![],
            unknown_u16: 0,
        })
        .collect();
        let properties = vec![
            PropertyDesc {
                id: 0,
                class: 2,
                name: "UserId".into(),
                type_id: 12,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 1,
                class: 2,
                name: "Character".into(),
                type_id: 28,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 2,
                class: 3,
                name: "PrimaryPart".into(),
                type_id: 28,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 3,
                class: 4,
                name: "Name".into(),
                type_id: 2,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 4,
                class: 4,
                name: "Anchored".into(),
                type_id: 9,
                enum_id: None,
                lr_type: None,
            },
        ];
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes,
            properties,
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 5,
            decoded_bytes: 0,
        };

        let source = r#"
            local Players = game:GetService("Players")
            local targetRoot
            for _ = 1, 80 do
                for _, p in ipairs(Players:GetChildren()) do
                    if p ~= Players.LocalPlayer and p.Character then
                        local hrp = p.Character:FindFirstChild("HumanoidRootPart")
                        if hrp and math.abs(hrp.Position.X - 64) < 1 then
                            targetRoot = hrp
                            break
                        end
                    end
                end
                if targetRoot then break end
                task.wait(0.01)
            end
            assert(targetRoot ~= nil, "remote ID_PHYSICS pose never reached Luau VM")
            return math.round(targetRoot.Position.X), math.round(targetRoot.Position.Z)
        "#;

        let mut world =
            ReceivedWorld::with_core(SessionCore::with_schema(schema, 16, 131_072).unwrap(), 42)
                .unwrap();
        world.engine = Some(
            LiveRuntime::new(RuntimeConfig::owned_fixture(source), "remote-pose-e2e".into())
                .unwrap(),
        );

        // Globals: 1:1 Workspace, 1:2 Players
        world.ingest(&fixture_globals()).unwrap();

        // Create LocalPlayer (1:3, UserId=42)
        let mut p_local = vec![131, 2, 1];
        p_local.extend(3u32.to_le_bytes());
        p_local.extend(2u16.to_le_bytes());
        p_local.push(0);
        p_local.extend(42f64.to_le_bytes());
        p_local.push(1);
        p_local.push(0); // Character = null
        p_local.extend([255, 255, 1]);
        p_local.extend(2u32.to_le_bytes());
        p_local.push(0);
        world.ingest(&p_local).unwrap();

        // Create Remote Character Model (1:11, PrimaryPart = 1:12) and HRP (1:12) + Remote Player (1:10, UserId=99)
        let mut hrp = vec![131, 2, 1];
        hrp.extend(12u32.to_le_bytes());
        hrp.extend(4u16.to_le_bytes());
        hrp.push(0); // prop 0 of Part = Name ("HumanoidRootPart")
        let hrp_name = b"HumanoidRootPart";
        hrp.push(hrp_name.len() as u8);
        hrp.extend_from_slice(hrp_name);
        hrp.push(1); // prop 1 of Part = Anchored (false)
        hrp.push(0);
        hrp.extend([255, 255, 1]);
        hrp.extend(11u32.to_le_bytes()); // parent = 1:11 (created next or create model first)
        hrp.push(0);

        let mut model = vec![131, 2, 1];
        model.extend(11u32.to_le_bytes());
        model.extend(3u16.to_le_bytes());
        model.push(0); // PrimaryPart = 1:12
        model.push(1);
        model.extend(12u32.to_le_bytes());
        model.extend([255, 255, 1]);
        model.extend(1u32.to_le_bytes()); // parent = 1:1 Workspace
        model.push(0);

        let mut p_remote = vec![131, 2, 1];
        p_remote.extend(10u32.to_le_bytes());
        p_remote.extend(2u16.to_le_bytes());
        p_remote.push(0);
        p_remote.extend(99f64.to_le_bytes());
        p_remote.push(1); // Character = 1:11
        p_remote.push(1);
        p_remote.extend(11u32.to_le_bytes());
        p_remote.extend([255, 255, 1]);
        p_remote.extend(2u32.to_le_bytes()); // parent = 1:2 Players
        p_remote.push(0);

        world.ingest(&model).unwrap();
        world.ingest(&hrp).unwrap();
        world.ingest(&p_remote).unwrap();
        world.ingest(&[131, 16, 13, 0, 0, 0, 0]).unwrap();

        // Route a real timestamp-wrapped ID_PHYSICS (0x1b + 133) frame for 1:12 at (64, 12, -32):
        let wire = physics_sender::encode_root_frame(
            (1u64 << 32) | 12,
            500_000,
            1,
            [64.0, 12.0, -32.0],
            [12.0, 0.0, -4.0],
            true,
        )
        .unwrap();
        for _ in 0..25 {
            world.route_packet(4, 6, &wire).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }

        let summary = world.summary();
        assert!(summary["received_physics"]["remote_poses_forwarded_to_vm"].as_u64().unwrap() >= 1);
        let report = world.finish_engine().unwrap();
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["source_completed_successfully"], true, "{report}");
        assert_eq!(report["script_result"]["values"], json!([64.0, -32.0]));
    }
}
