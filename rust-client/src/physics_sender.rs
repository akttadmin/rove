//! Own-root client-current physics records. This is the same restricted branch
//! as scripts/live_character_physics.py; successful encoding/sending does not
//! establish peer acceptance or support for motors and dependent bodies.

use crate::physics_codec::{encode_position, encode_velocity};
#[path = "physics_rotation.rs"]
mod rotation;
pub(crate) use rotation::{validate as validate_rotation, IDENTITY};
pub(crate) use rotation::encode as encode_rotation;

pub const APPLICATION: u8 = 4;
pub const CHANNEL: u8 = 6;
// Clock channels use 2/4 and the ping writer uses 6. Outgoing IDs are local.
pub const WIRE_ID: u32 = 8;

fn reference_len(scope: u32) -> Result<usize, &'static str> {
    if scope == 0 || scope == u32::MAX {
        return Err("physics-root-reference-invalid");
    }
    let mut word = scope;
    let mut bytes = 5; // final varint byte + 4-byte index
    while word >= 128 {
        bytes += 1;
        word >>= 7;
    }
    Ok(bytes)
}

pub(crate) fn reference(output: &mut Vec<u8>, scope: u32, index: u32) -> Result<(), &'static str> {
    if scope == 0 || scope == u32::MAX {
        return Err("physics-root-reference-invalid");
    }
    let mut word = scope;
    while word >= 128 {
        output.push((word as u8 & 0x7f) | 0x80);
        word >>= 7;
    }
    output.push(word as u8);
    output.extend_from_slice(&index.to_le_bytes());
    Ok(())
}

/// Encode the owned root into a caller-owned buffer so steady-state ticks can
/// reuse capacity without per-frame heap allocations.
pub fn encode_root_frame_into(
    output: &mut Vec<u8>,
    root: u64,
    timestamp_ms: u64,
    sequence: u64,
    position: [f64; 3],
    orientation: [f64; 9],
    velocity: [f64; 3],
    grounded: bool,
) -> Result<(), &'static str> {
    output.clear();
    let packed_rotation = if orientation == IDENTITY {
        None
    } else {
        Some(rotation::encode(orientation)?)
    };
    if sequence == 0 {
        return Err("physics-sequence-invalid");
    }
    let scope = (root >> 32) as u32;
    let ref_bytes = reference_len(scope)?;
    let pos = encode_position(position).map_err(|_| "physics-position-invalid")?;
    let vel = encode_velocity(velocity).map_err(|_| "physics-velocity-invalid")?;
    let exact_len = 27 + ref_bytes + pos.len() + packed_rotation.map_or(0, |r| r.len()) + vel.len();
    output.reserve(exact_len);
    output.push(0x1b);
    output.extend_from_slice(&timestamp_ms.to_le_bytes());
    output.extend_from_slice(&sequence.to_le_bytes());
    output.push(0x85);
    reference(output, scope, root as u32)?;
    output.extend_from_slice(&[0, 1]); // No cached block; current body present.
    output.push(if grounded { 8 } else { 5 }); // Running / Freefall.
    output.push(0); // Empty motor block for the supported own-root branch.
    output.push(if packed_rotation.is_some() { 0 } else { 1 });
    output.extend_from_slice(&pos);
    if let Some(packed) = packed_rotation {
        output.extend_from_slice(&packed);
    }
    output.extend_from_slice(&vel);
    output.extend_from_slice(&[0, 0, 0, 0]); // Zero angular vel, null world ref, end children, end roots.
    Ok(())
}

/// Encode the owned root in world coordinates with compact velocities and the
/// native identity rotation selector. No received world value is overwritten.
pub fn encode_root_frame(
    root: u64,
    timestamp_ms: u64,
    sequence: u64,
    position: [f64; 3],
    velocity: [f64; 3],
    grounded: bool,
) -> Result<Vec<u8>, &'static str> {
    encode_root_frame_with_rotation(root, timestamp_ms, sequence, position, IDENTITY, velocity, grounded)
}

/// Preserve the requested root orientation instead of replacing it with identity.
pub fn encode_root_frame_with_rotation(
    root: u64,
    timestamp_ms: u64,
    sequence: u64,
    position: [f64; 3],
    orientation: [f64; 9],
    velocity: [f64; 3],
    grounded: bool,
) -> Result<Vec<u8>, &'static str> {
    let mut output = Vec::new();
    encode_root_frame_into(
        &mut output,
        root,
        timestamp_ms,
        sequence,
        position,
        orientation,
        velocity,
        grounded,
    )?;
    Ok(output)
}

#[allow(dead_code)]
pub(crate) fn encode_owned_parts_into(
    output: &mut Vec<u8>,
    timestamp_ms: u64,
    sequence: u64,
    frames: &[crate::owned_part_poses::PartFrame],
) -> Result<(), &'static str> {
    output.clear();
    if sequence == 0 {
        return Err("physics-sequence-invalid");
    }
    if frames.is_empty() || frames.len() > 8 {
        return Err("physics-part-batch-invalid");
    }
    output.reserve(19 + 40 * frames.len());
    output.push(0x1b);
    output.extend_from_slice(&timestamp_ms.to_le_bytes());
    output.extend_from_slice(&sequence.to_le_bytes());
    output.push(0x85);
    for frame in frames {
        if let Err(err) = reference(output, (frame.id >> 32) as u32, frame.id as u32) {
            output.clear();
            return Err(err);
        }
        output.extend_from_slice(&[0, 1, 0x20, 0]); // no cache, body, isolated, zero motors
        // Use the same native quaternion branch as the independent Python
        // isolated-part codec, including identity rotations.
        output.push(0);
        let pos = match encode_position(frame.position) {
            Ok(pos) => pos,
            Err(_) => {
                output.clear();
                return Err("physics-position-invalid");
            }
        };
        let rot = match rotation::encode(frame.rotation) {
            Ok(rot) => rot,
            Err(err) => {
                output.clear();
                return Err(err);
            }
        };
        let lin = match encode_velocity(frame.linear) {
            Ok(vel) => vel,
            Err(_) => {
                output.clear();
                return Err("physics-velocity-invalid");
            }
        };
        let ang = match encode_velocity(frame.angular) {
            Ok(vel) => vel,
            Err(_) => {
                output.clear();
                return Err("physics-velocity-invalid");
            }
        };
        output.extend_from_slice(&pos);
        output.extend_from_slice(&rot);
        output.extend_from_slice(&lin);
        output.extend_from_slice(&ang);
        output.push(0); // current record's world-coordinate reference
    }
    output.push(0); // end top-level roots; bit5 omits dependent-body terminators
    Ok(())
}

/// Isolated-part client-current records have no Humanoid state or child list.
/// All authority/topology checks belong to the received-world owner.
#[allow(dead_code)]
pub(crate) fn encode_owned_parts(timestamp_ms: u64, sequence: u64,
    frames: &[crate::owned_part_poses::PartFrame]) -> Result<Vec<u8>, &'static str> {
    let mut output = Vec::new();
    encode_owned_parts_into(&mut output, timestamp_ms, sequence, frames)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_missing_root_and_nonfinite_vectors() {
        for root in [0, 1, u64::MAX] {
            assert!(encode_root_frame(root, 1, 1, [0.; 3], [0.; 3], false).is_err());
        }
        assert!(encode_root_frame(1 << 32 | 7, 1, 1, [f64::NAN; 3], [0.; 3], false).is_err());
        assert!(encode_root_frame(1 << 32 | 7, 1, 1, [0.; 3], [f64::INFINITY; 3], false).is_err());
    }

    #[test]
    fn independent_python_codec_fixtures() {
        // Generated by the existing Python header/root/current/vector codecs,
        // not by this encoder. Inputs contain no captured session credentials.
        let cases = include_str!("../tests/fixtures/physics-root-frames.json");
        let cases: serde_json::Value = serde_json::from_str(cases).unwrap();
        for case in cases.as_array().unwrap() {
            let vector = |name: &str| std::array::from_fn(|i| case[name][i].as_f64().unwrap());
            let encoded = encode_root_frame(
                case["root"].as_u64().unwrap(),
                case["timestamp_ms"].as_u64().unwrap(),
                case["sequence"].as_u64().unwrap(),
                vector("position"),
                vector("velocity"),
                case["grounded"].as_bool().unwrap(),
            )
            .unwrap();
            let hex: String = encoded.iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(hex, case["hex"].as_str().unwrap());
        }
    }

    #[test]
    fn caller_buffers_reuse_capacity_across_root_and_isolated_part_frames() {
        let mut root_buf = Vec::with_capacity(64);
        let root_cap = root_buf.capacity();
        for seq in 1..=32u64 {
            let pos = [seq as f64 * 4.0, -12.5, 1024.0];
            let vel = [1.5, -2.0, 0.25];
            encode_root_frame_into(
                &mut root_buf,
                (129u64 << 32) | 7,
                1000 + seq,
                seq,
                pos,
                IDENTITY,
                vel,
                seq % 2 == 0,
            )
            .unwrap();
            let expected = encode_root_frame(
                (129u64 << 32) | 7,
                1000 + seq,
                seq,
                pos,
                vel,
                seq % 2 == 0,
            )
            .unwrap();
            assert_eq!(root_buf, expected);
            assert_eq!(expected.len(), expected.capacity());
            assert_eq!(root_buf.capacity(), root_cap);
        }
        assert!(encode_root_frame_into(
            &mut root_buf,
            0,
            1000,
            1,
            [0.; 3],
            IDENTITY,
            [0.; 3],
            false
        )
        .is_err());
        assert!(root_buf.is_empty());

        let part = crate::owned_part_poses::PartFrame {
            id: (2u64 << 32) | 99,
            position: [10., 20., 30.],
            rotation: IDENTITY,
            linear: [0., -5., 0.],
            angular: [0.; 3],
        };
        let batch = vec![part; 8];
        let mut parts_buf = Vec::with_capacity(360);
        let parts_cap = parts_buf.capacity();
        for seq in 1..=16u64 {
            encode_owned_parts_into(&mut parts_buf, 500 + seq, seq, &batch).unwrap();
            assert_eq!(parts_buf, encode_owned_parts(500 + seq, seq, &batch).unwrap());
            assert_eq!(parts_buf.capacity(), parts_cap);
        }
    }
}
