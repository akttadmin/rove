//! Outgoing instance-state records using the session's received ISR schema.
//! Unknown remote/local clock offset is represented explicitly, never guessed.
use crate::{owned_part_poses::PartFrame, physics_codec::{encode_position, encode_velocity}};
use rove_client_core::{schema::Schema, world::WorldView};
use std::sync::OnceLock;

pub(crate) const APPLICATION: u8 = 4;
pub(crate) const CHANNEL: u8 = 5;
pub(crate) const WIRE_ID: u32 = 10;
const MAX_DATAGRAM: usize = 1100;

struct StackGuid {
    buf: [u8; 24],
    len: usize,
}

impl StackGuid {
    fn new(id: u64) -> Self {
        use std::io::Write;
        let mut buf = [0u8; 24];
        let mut cursor = &mut buf[..];
        write!(cursor, "{}:{}", id >> 32, id as u32).expect("u32:u32 fits in 24 bytes");
        let len = 24 - cursor.len();
        Self { buf, len }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).expect("ASCII guid")
    }
}

fn trace_enabled() -> bool {
    static TRACE: OnceLock<bool> = OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("ROVE_ISR_SEND_TRACE").is_some())
}

pub(crate) fn record_into(
    output: &mut Vec<u8>,
    schema: &Schema,
    view: &WorldView,
    frame: &PartFrame,
) -> Result<(), &'static str> {
    output.clear();
    let guid = StackGuid::new(frame.id);
    let id = guid.as_str();
    let name = view.class_name(id).ok_or("isr-part-unavailable")?;
    if trace_enabled() {
        eprintln!(
            "ISR-SEND part={} name={} scope_owner={:?}",
            id,
            name,
            view.get_property(id, "NetworkOwnerV3")
        );
    }
    let class_index = schema
        .classes
        .iter()
        .position(|class| class.name == name)
        .ok_or("isr-class-unavailable")?;
    let class = &schema.classes[class_index];
    if class.id != class_index
        || class_index > u16::MAX as usize
        || class.isr_properties.is_empty()
        || class.isr_properties.len() > 256
    {
        return Err("isr-property-table-invalid");
    }
    let mut selected = None;
    for (bit, &index) in class.isr_properties.iter().enumerate() {
        let property = schema
            .properties
            .get(index as usize)
            .ok_or("isr-property-index-invalid")?;
        if property.name == "ReplicationPV" {
            if property.type_id != 57 || selected.replace(bit).is_some() {
                return Err("isr-pv-schema-ambiguous");
            }
        }
    }
    let bit = selected.ok_or("isr-pv-schema-unavailable")?;
    let pos = encode_position(frame.position).map_err(|_| "isr-position-invalid")?;
    let rot = crate::physics_sender::encode_rotation(frame.rotation)?;
    let lin = encode_velocity(frame.linear).map_err(|_| "isr-velocity-invalid")?;
    let ang = encode_velocity(frame.angular).map_err(|_| "isr-velocity-invalid")?;
    let body_len = 1 + pos.len() + rot.len() + lin.len() + ang.len();
    let mask_words = class.isr_properties.len().div_ceil(64);
    output.reserve(9 + 6 + mask_words * 8 + body_len);
    if let Err(err) =
        crate::physics_sender::reference(output, (frame.id >> 32) as u32, frame.id as u32)
    {
        output.clear();
        return Err(err);
    }
    output.extend_from_slice(&(class_index as u16).to_le_bytes());
    output.extend_from_slice(&(class.isr_properties.len() as u16).to_le_bytes());
    for word in 0..mask_words {
        let mask = if word == bit / 64 { 1u64 << (bit % 64) } else { 0 };
        output.extend_from_slice(&mask.to_le_bytes());
    }
    output.extend_from_slice(&(body_len as u16).to_le_bytes());
    output.push(0); // LOD 0, explicit position/rotation/both velocities
    output.extend_from_slice(&pos);
    output.extend_from_slice(&rot);
    output.extend_from_slice(&lin);
    output.extend_from_slice(&ang);
    Ok(())
}

pub(crate) fn record(schema: &Schema, view: &WorldView, frame: &PartFrame) -> Result<Vec<u8>, &'static str> {
    let mut output = Vec::new();
    record_into(&mut output, schema, view, frame)?;
    Ok(output)
}

#[allow(dead_code)]
pub(crate) fn packet(local_step: u32, records: &[Vec<u8>]) -> Result<Vec<u8>, &'static str> {
    packet_with_offset(local_step,records,None)
}

pub(crate) fn packet_with_offset_into<R: AsRef<[u8]>>(
    output: &mut Vec<u8>,
    local_step: u32,
    records: &[R],
    offset: Option<i32>,
) -> Result<(), &'static str> {
    output.clear();
    if offset.is_some_and(|v| !(-0x7fff_fffe..=0x7fff_fffe).contains(&v)) {
        return Err("isr-clock-reserved-offset");
    }
    let body_bytes: usize = records.iter().map(|r| r.as_ref().len()).sum();
    if records.is_empty()
        || records.len() > 8
        || records.iter().any(|r| r.as_ref().is_empty())
        || 17 + body_bytes > MAX_DATAGRAM
    {
        return Err("isr-packet-batch-invalid");
    }
    output.reserve(17 + body_bytes);
    output.push(161);
    output.extend_from_slice(&local_step.to_le_bytes());
    output.extend_from_slice(&1u32.to_le_bytes()); // one group
    output.extend_from_slice(&offset.map_or(i32::MAX, |v| -v).to_le_bytes()); // unknown until actual delivery history
    output.extend_from_slice(&(records.len() as u16).to_le_bytes());
    output.extend_from_slice(&[0, 0]); // LOD 0, current state at this group's own local step
    for record in records {
        output.extend_from_slice(record.as_ref());
    }
    Ok(())
}

pub(crate) fn packet_with_offset(local_step:u32,records:&[Vec<u8>],offset:Option<i32>)->Result<Vec<u8>, &'static str> {
    let mut output = Vec::new();
    packet_with_offset_into(&mut output, local_step, records, offset)?;
    Ok(output)
}

#[cfg(test)]
#[path = "isr_sender_tests.rs"]
mod tests;
