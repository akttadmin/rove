//! Stream private capture rows into the Rust decoder without a Python loader
//! or a full capture JSON tree. Never executes scripts or sends captured data.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{
    de::{self, DeserializeSeed, SeqAccess, Visitor},
    Deserialize,
};
use std::{fmt, io::Read};

#[derive(Deserialize)]
struct Row {
    direction: Option<String>,
    application: Option<u8>,
    channel: Option<u32>,
    data_base64: Option<String>,
}

enum Filter<'a> {
    Selected(&'a [(u32, u8)]),
    AllApp4Game,
}

struct Capture<'a, F> {
    accept: &'a mut F,
    count: usize,
    filter: Filter<'a>,
}
impl<'de, F: FnMut(u32, &[u8], usize) -> Result<(), String>> Visitor<'de> for Capture<'_, F> {
    type Value = usize;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("capture row array")
    }
    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<usize, A::Error> {
        while let Some(row) = seq.next_element::<Row>()? {
            if row.direction.as_deref() != Some("received") || row.application != Some(4) {
                continue;
            }
            let Some(channel) = row.channel else {
                continue;
            };
            match self.filter {
                Filter::Selected(kinds) => {
                    if !kinds.iter().any(|(expected_ch, _)| *expected_ch == channel) {
                        continue;
                    }
                }
                Filter::AllApp4Game => {
                    if channel == 0 {
                        continue;
                    }
                }
            }
            let encoded = row
                .data_base64
                .ok_or_else(|| de::Error::custom("received row has no payload"))?;
            if encoded.len() > 24 * 1024 * 1024 {
                return Err(de::Error::custom("capture payload exceeds limit"));
            }
            let payload = STANDARD
                .decode(encoded)
                .map_err(|_| de::Error::custom("invalid capture payload encoding"))?;
            if payload.len() > 16 * 1024 * 1024 {
                return Err(de::Error::custom("capture packet exceeds limit"));
            }
            match self.filter {
                Filter::Selected(kinds) => {
                    if !payload
                        .first()
                        .is_some_and(|kind| kinds.contains(&(channel, *kind)))
                    {
                        continue;
                    }
                }
                Filter::AllApp4Game => {
                    if payload.is_empty() {
                        continue;
                    }
                }
            }
            self.count += 1;
            (self.accept)(channel, &payload, self.count).map_err(de::Error::custom)?;
        }
        Ok(self.count)
    }
}
impl<'de, F: FnMut(u32, &[u8], usize) -> Result<(), String>> DeserializeSeed<'de>
    for Capture<'_, F>
{
    type Value = usize;
    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<usize, D::Error> {
        de.deserialize_seq(self)
    }
}

pub fn read<R: Read>(
    input: R,
    mut accept: impl FnMut(&[u8], usize) -> Result<(), String>,
) -> Result<usize, String> {
    let mut wrapped = |_channel: u32, payload: &[u8], index: usize| accept(payload, index);
    read_filtered(
        input,
        &mut wrapped,
        Filter::Selected(&[(1, 129), (1, 131), (1, 151)]),
    )
}

/// Replay received configuration (`ID_PROTOCOL_SYNC` `147`), schema (`151`),
/// globals (`129`), ordinary replication (`ID_DATA` `131`), and `ID_ISR` (`161`)
/// in capture order.
pub fn read_instance_state<R: Read>(
    input: R,
    mut accept: impl FnMut(&[u8], usize) -> Result<(), String>,
) -> Result<usize, String> {
    let mut wrapped = |_channel: u32, payload: &[u8], index: usize| accept(payload, index);
    read_filtered(
        input,
        &mut wrapped,
        Filter::Selected(&[
            (1, 147),
            (1, 151),
            (1, 129),
            (1, 131),
            (3, 131),
            (5, 161),
        ]),
    )
}

/// Replay all received Application 4 game packets across non-control channels
/// (including physics `(2|6, 27|133|231)`, touches `(7, 27|134|189)`,
/// `ID_CLUSTER` terrain `(1|2, 141)`, `ID_REQUEST_MARKER` `(1|2, 132|176)`,
/// `ID_PLACEID_VERIFICATION` `(1, 146)`, `ID_KICK` / disconnect `(1, 21|22|142|152|250)`,
/// `ID_LARGE_REPLICATOR` `(1, 165)`, and `ID_INPUT` `(1, 166|191)`).
pub fn read_all_game_packets<R: Read>(
    input: R,
    mut accept: impl FnMut(&[u8], usize) -> Result<(), String>,
) -> Result<usize, String> {
    read_all_game_frames(input, |_channel, payload, index| accept(payload, index))
}

/// Channel-preserving variant of [`read_all_game_packets`] for session-router replay.
pub fn read_all_game_frames<R: Read>(
    input: R,
    mut accept: impl FnMut(u32, &[u8], usize) -> Result<(), String>,
) -> Result<usize, String> {
    read_filtered(input, &mut accept, Filter::AllApp4Game)
}

/// Inspection only (`155` `0x9B` and shuffled alt `207` `0xCF`).
/// Captured checks must never supply replies in a new session.
pub fn read_program_checks<R: Read>(
    input: R,
    mut accept: impl FnMut(&[u8], usize) -> Result<(), String>,
) -> Result<usize, String> {
    let mut wrapped = |_channel: u32, payload: &[u8], index: usize| accept(payload, index);
    read_filtered(input, &mut wrapped, Filter::Selected(&[(1, 155), (1, 207)]))
}

fn read_filtered<R: Read>(
    input: R,
    accept: &mut impl FnMut(u32, &[u8], usize) -> Result<(), String>,
    filter: Filter<'_>,
) -> Result<usize, String> {
    let mut de = serde_json::Deserializer::from_reader(input);
    let count = Capture {
        accept,
        count: 0,
        filter,
    }
    .deserialize(&mut de)
    .map_err(|e| e.to_string())?;
    de.end()
        .map_err(|_| "trailing capture JSON data".to_string())?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn instance_state_replay_preserves_mixed_channel_order_and_excludes_sent_data() {
        let row = |direction, app, channel, data: &[u8]| json!({"direction":direction,"application":app,"channel":channel,"data_base64":STANDARD.encode(data)});
        let capture = json!([
            row("received", 4, 1, &[147]), row("received", 4, 1, &[151]),
            row("sent", 4, 5, &[161]), row("received", 2, 5, &[161]),
            row("received", 4, 1, &[161]), row("received", 4, 1, &[129]),
            row("received", 4, 5, &[161, 1]), row("received", 4, 3, &[131]),
            row("received", 4, 5, &[161, 2]), row("received", 4, 1, &[155])
        ]);
        let mut received = Vec::new();
        let count = read_instance_state(capture.to_string().as_bytes(), |p, _| {
            received.push(p.to_vec()); Ok(())
        }).unwrap();
        assert_eq!(count, 6);
        assert_eq!(received, vec![vec![147],vec![151],vec![129],vec![161,1],vec![131],vec![161,2]]);
    }
    #[test]
    fn selects_only_received_world_packets_in_order() {
        let row = |direction, app, channel, data: &[u8]| json!({"direction":direction,"application":app,"channel":channel,"data_base64":STANDARD.encode(data)});
        let capture = json!([
            row("sent", 4, 1, &[151]),
            row("received", 4, 3, &[131]),
            row("received", 4, 1, &[147]),
            row("received", 4, 1, &[151, 1]),
            row("received", 4, 1, &[129, 2]),
            row("received", 4, 1, &[131, 3])
        ]);
        let mut accepted = Vec::new();
        assert_eq!(
            read(capture.to_string().as_bytes(), |p, n| {
                accepted.push((n, p.to_vec()));
                Ok(())
            })
            .unwrap(),
            3
        );
        assert_eq!(
            accepted,
            vec![(1, vec![151, 1]), (2, vec![129, 2]), (3, vec![131, 3])]
        );
    }
    #[test]
    fn rejects_bad_json_bad_encoding_and_consumer_failure() {
        for source in [
            "[",
            "[]null",
            r#"[{"direction":"received","application":4,"channel":1,"data_base64":"bad!"}]"#,
        ] {
            assert!(read(source.as_bytes(), |_, _| Ok(())).is_err());
        }
        let source=json!([{"direction":"received","application":4,"channel":1,"data_base64":STANDARD.encode([131])}]).to_string();
        assert!(
            read(source.as_bytes(), |_, _| Err("consumer rejected".into()))
                .unwrap_err()
                .contains("consumer rejected")
        );
    }
    #[test]
    fn all_game_packets_replay_accepts_physics_touches_cluster_and_disconnect_across_channels() {
        let row = |direction, app, channel, data: &[u8]| {
            json!({
                "direction": direction,
                "application": app,
                "channel": channel,
                "data_base64": STANDARD.encode(data),
            })
        };
        let capture = json!([
            row("received", 4, 0, &[2, 4, 6, 8]),
            row("sent", 4, 6, &[27, 1]),
            row("received", 6, 2, &[3; 25]),
            row("received", 4, 2, &[27, 1, 2]),
            row("received", 4, 6, &[133, 0]),
            row("received", 4, 7, &[134, 0]),
            row("received", 4, 1, &[132, 9, 0, 0, 0]),
            row("received", 4, 1, &[141, 1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            row("received", 4, 1, &[152, 4, 0, 0, 0, b'K', b'i', b'c', b'k', 0, 0, 0, 0]),
            row("received", 4, 5, &[161, 4]),
            row("received", 4, 1, &[])
        ]);
        let mut replayed = Vec::new();
        let count = read_all_game_frames(capture.to_string().as_bytes(), |ch, payload, index| {
            replayed.push((index, ch, payload.to_vec()));
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 7);
        assert_eq!(
            replayed,
            vec![
                (1, 2, vec![27, 1, 2]),
                (2, 6, vec![133, 0]),
                (3, 7, vec![134, 0]),
                (4, 1, vec![132, 9, 0, 0, 0]),
                (5, 1, vec![141, 1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
                (6, 1, vec![152, 4, 0, 0, 0, b'K', b'i', b'c', b'k', 0, 0, 0, 0]),
                (7, 5, vec![161, 4]),
            ]
        );
        let mut checks = Vec::new();
        let check_capture = json!([
            row("received", 4, 1, &[155, 1]),
            row("received", 4, 1, &[207, 2]),
            row("received", 4, 2, &[155, 3])
        ]);
        assert_eq!(
            read_program_checks(check_capture.to_string().as_bytes(), |p, _| {
                checks.push(p.to_vec());
                Ok(())
            })
            .unwrap(),
            2
        );
        assert_eq!(checks, vec![vec![155, 1], vec![207, 2]]);
    }
}
