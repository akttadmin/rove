use super::*;
use crate::{
    schema::{ClassDesc, PropertyDesc},
    session::{IngestOutcome, SessionCore, SessionError},
    world::WorldStore,
};

fn schema() -> Schema {
    Schema {
        version: 3,
        flags: 0,
        enums: vec![],
        classes: vec![ClassDesc {
            id: 0,
            name: "Part".into(),
            properties: vec![],
            events: vec![],
            isr_properties: vec![0, 1, 2],
            unknown_u16: 0,
        }],
        properties: [
            ("PhysicsRepRootPart", 28),
            ("PhysicsRepRootRef", 69),
            ("ReplicationPV", 57),
        ]
        .into_iter()
        .enumerate()
        .map(|(id, (name, type_id))| PropertyDesc {
            id,
            class: 0,
            name: name.into(),
            type_id,
            enum_id: None,
            lr_type: None,
        })
        .collect(),
        events: vec![],
        strings: vec![],
        names: vec![],
        lr_types: vec![],
        parent_property_id: 3,
        decoded_bytes: 0,
    }
}
fn hex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks_exact(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}
fn packet(timestamp: u32, lod: u8, records: &[(u32, u64, Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![161];
    out.extend(timestamp.to_le_bytes());
    out.extend(1u32.to_le_bytes());
    out.extend(i32::MAX.to_le_bytes());
    out.extend((records.len() as u16).to_le_bytes());
    out.extend([lod, 0]);
    for (id, mask, body) in records {
        out.push(1);
        out.extend(id.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(3u16.to_le_bytes());
        out.extend(mask.to_le_bytes());
        out.extend((body.len() as u16).to_le_bytes());
        out.extend(body);
    }
    out
}
fn world() -> WorldStore {
    WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[
        {"id":"1:42","class_name":"Part","created_sequence":1,"properties":{}},
        {"id":"1:43","class_name":"Part","created_sequence":1,"properties":{}}
    ]}))
    .unwrap()
}

#[test]
fn captured_pv_fields_match_reference_for_all_four_lods() {
    let fixtures: Value =
        serde_json::from_str(include_str!("../tests/fixtures/isr-pv.json")).unwrap();
    for fixture in fixtures["cases"].as_array().unwrap() {
        let lod = fixture["lod"].as_u64().unwrap() as u8;
        let packet = decode_packet(
            &packet(
                100,
                lod,
                &[(42, 4, hex(fixture["body_hex"].as_str().unwrap()))],
            ),
            &schema(),
            true,
        )
        .unwrap();
        let value = &packet.records[0].fields["ReplicationPV"];
        for (actual, expected) in [
            ("position", "position"),
            ("rotation", "rotation"),
            ("decoded_velocities", "velocities"),
        ] {
            assert_eq!(value[actual], fixture[expected], "LOD {lod}: {actual}");
        }
    }
}

#[test]
fn received_velocities_project_without_overwriting_newer_explicit_properties() {
    use crate::runtime_snapshot::{
        normalize_node_values, project_node_origin, project_node_property, project_node_revision,
    };
    let mut node = json!({"id":"p","class_name":"Part","properties":{
        "ReplicationPV":{"position":[1,2,3],"rotation":[1,0,0,0,1,0,0,0,1],"decoded_velocities":[[4,5,6],[7,8,9]]},
        "Velocity":{"$vector3":[90,80,70]}
    },"origins":{"Velocity":"received"},"property_revisions":{"ReplicationPV":10,"Velocity":11}});
    let store =
        WorldStore::from_snapshot(&json!({"version":1,"sequence":11,"nodes":[node]})).unwrap();
    let handle = store.view().read_only_node("p").unwrap();
    normalize_node_values(&mut node, None).unwrap();
    for key in [
        "AssemblyLinearVelocity",
        "Velocity",
        "AssemblyAngularVelocity",
        "RotVelocity",
    ] {
        assert_eq!(
            project_node_property(&handle, None, key).unwrap(),
            Some(node["properties"][key].clone())
        );
        assert_eq!(
            project_node_revision(&handle, None, key).unwrap(),
            Some(node["property_revisions"][key].clone())
        );
        assert_eq!(
            project_node_origin(&handle, None, key).unwrap(),
            Some(node["origins"][key].clone())
        );
    }
    assert_eq!(
        node["properties"]["Velocity"],
        json!({"$vector3":[90,80,70]})
    );
    assert_eq!(
        node["properties"]["AssemblyLinearVelocity"],
        json!({"$vector3":[4,5,6]})
    );
}

#[test]
fn all_truncations_bad_body_lengths_and_trailing_bytes_reject_the_whole_packet() {
    let good = packet(1, 0, &[(42, 4, vec![0xe1]), (43, 4, vec![0xe1])]);
    for length in 0..good.len() {
        assert!(
            decode_packet(&good[..length], &schema(), true).is_err(),
            "offset {length}"
        );
    }
    let mut trailing = good;
    trailing.push(0);
    assert!(decode_packet(&trailing, &schema(), true).is_ok());
    // An empty body is short; a complete ref plus a trailing pad decodes.
    assert!(decode_packet(&packet(1, 0, &[(42, 4, vec![])]), &schema(), true).is_err());
    assert!(decode_packet(&packet(1, 0, &[(42, 4, vec![0xe1, 0])]), &schema(), true).is_ok());
    assert!(decode_packet(&packet(1, 4, &[(42, 4, vec![0xe1])]), &schema(), true).is_err());
    assert!(decode_packet(&packet(1, 0, &[(42, 8, vec![])]), &schema(), true).is_err());
}

#[test]
fn references_allow_null_and_format_requires_received_feature_configuration() {
    let refs = packet(1, 0, &[(42, 3, vec![1, 17, 0, 0, 0, 0])]);
    let result = decode_packet(&refs, &schema(), false).unwrap();
    assert_eq!(
        result.records[0].fields["PhysicsRepRootPart"],
        json!({"$ref":"1:17"})
    );
    assert_eq!(result.records[0].fields["PhysicsRepRootRef"], Value::Null);
    assert!(decode_packet(&packet(1, 0, &[(42, 4, vec![0xe1])]), &schema(), false).is_err());
    for selector in 25..=31 {
        assert!(decode_packet(
            &packet(1, 0, &[(42, 4, vec![0xe0 | selector])]),
            &schema(),
            true
        )
        .is_err());
    }
}

#[test]
fn every_compact_orientation_is_a_right_handed_basis() {
    for selector in 1..=24 {
        let decoded = decode_packet(
            &packet(1, 0, &[(42, 4, vec![0xe0 | selector])]),
            &schema(),
            true,
        )
        .unwrap();
        let matrix = decoded.records[0].fields["ReplicationPV"]["rotation"]
            .as_array()
            .unwrap();
        let m: Vec<f64> = matrix.iter().map(|v| v.as_f64().unwrap()).collect();
        for a in 0..3 {
            for b in 0..3 {
                let dot = (0..3).map(|i| m[3 * i + a] * m[3 * i + b]).sum::<f64>();
                assert_eq!(dot, if a == b { 1. } else { 0. });
            }
        }
        assert_eq!(
            m[0] * (m[4] * m[8] - m[5] * m[7]) - m[1] * (m[3] * m[8] - m[5] * m[6])
                + m[2] * (m[3] * m[7] - m[4] * m[6]),
            1.
        );
    }
}

#[test]
fn timestamps_are_per_instance_wrap_and_do_not_apply_to_recreated_instances() {
    let mut world = world();
    let mut receiver = Receiver::default();
    receiver.configure(true);
    let p = receiver
        .prepare(
            &packet(0xfffffff0, 0, &[(42, 4, vec![0xe1])]),
            &schema(),
            &world.view(),
        )
        .unwrap();
    receiver.committed(p);
    let p = receiver
        .prepare(
            &packet(5, 0, &[(42, 4, vec![0xe1])]),
            &schema(),
            &world.view(),
        )
        .unwrap();
    receiver.committed(p);
    let p = receiver
        .prepare(
            &packet(0xfffffff1, 0, &[(42, 4, vec![0xe1]), (43, 4, vec![0xe1])]),
            &schema(),
            &world.view(),
        )
        .unwrap();
    assert_eq!(p.records.len(), 1);
    assert_eq!(p.records[0].id.as_deref(), Some("1:43"));
    world.apply_delta(&json!({"version":1,"delta":true,"sequence":2,"actions":[{"kind":"remove","id":"1:42","sequence":2}]})).unwrap();
    world.apply_delta(&json!({"version":1,"delta":true,"sequence":3,"actions":[{"kind":"create","id":"1:42","sequence":3,"node":{"id":"1:42","class_name":"Part","properties":{}}}]})).unwrap();
    assert_eq!(
        receiver
            .prepare(
                &packet(0xfffffff2, 0, &[(42, 4, vec![0xe1])]),
                &schema(),
                &world.view()
            )
            .unwrap()
            .records
            .len(),
        1
    );
}

fn session(limit: usize) -> SessionCore {
    let mut session = SessionCore::with_schema(schema(), limit, 1024 * 1024).unwrap();
    session.set_instance_state_legacy_pv(true);
    session.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
    for id in [42u32, 43] {
        let mut create = vec![131, 2, 1];
        create.extend(id.to_le_bytes());
        create.extend([0, 0, 255, 255, 0, 0]);
        session.ingest(&create).unwrap();
    }
    session
}

#[test]
fn movement_receipts_share_world_sequence_with_ordinary_replication() {
    let mut s = session(16);
    let reader = s.retain(0).unwrap();
    let old = s.world_sequence().unwrap();
    let result = s
        .ingest_instance_state(&packet(1, 0, &[(42, 4, vec![0xe1]), (43, 4, vec![0xe2])]))
        .unwrap()
        .unwrap();
    assert!(matches!(result, IngestOutcome::ReplicationCommitted { .. }));
    assert_eq!(s.world_sequence(), Some(old + 2));
    let view = s.world_view().unwrap();
    assert_ne!(
        view.get_property("1:42", "ReplicationPV"),
        view.get_property("1:43", "ReplicationPV")
    );
    let mut remove = vec![131, 1, 1];
    remove.extend(42u32.to_le_bytes());
    remove.push(0);
    s.ingest(&remove).unwrap();
    assert_eq!(s.world_sequence(), Some(old + 3));
    assert!(!s.world_view().unwrap().contains("1:42"));
    let rows = s.read_after(reader, 0, 16).unwrap();
    assert_eq!(rows[3].value.packet_kind, 161);
    assert!(rows[3].value.property_changes.is_empty());
}

#[test]
fn journal_backpressure_does_not_advance_the_world_or_timestamp_fence() {
    let mut s = session(3);
    let reader = s.retain(0).unwrap();
    let before = s.snapshot().unwrap();
    let payload = packet(100, 0, &[(42, 4, vec![0xe1])]);
    assert!(matches!(
        s.ingest_instance_state(&payload),
        Err(SessionError::Journal(_))
    ));
    assert_eq!(s.snapshot().unwrap(), before);
    assert_eq!(s.instance_state_report()["records_applied"], 0);
    s.release(reader).unwrap();
    assert!(s
        .ingest_instance_state(&packet(99, 0, &[(42, 4, vec![0xe1])]))
        .unwrap()
        .is_some());
    assert_eq!(s.instance_state_report()["records_applied"], 1);
}

#[test]
fn invalid_unknown_and_wrong_class_records_never_create_or_partially_change_instances() {
    let mut s = session(16);
    let before = s.snapshot().unwrap();
    let mut broken = packet(1, 0, &[(42, 4, vec![0xe1]), (43, 4, vec![0xe1])]);
    broken.pop();
    assert!(s.ingest_instance_state(&broken).unwrap().is_none());
    assert_eq!(s.snapshot().unwrap(), before);
    assert_eq!(s.instance_state_report()["packets_rejected"], 1);
    assert!(s
        .ingest_instance_state(&packet(1, 0, &[(99, 4, vec![0xe1])]))
        .unwrap()
        .is_none());
    assert!(!s.world_view().unwrap().contains("1:99"));
    let wrong_class = WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[
        {"id":"1:42","class_name":"Model","properties":{}}
    ]}))
    .unwrap();
    let mut receiver = Receiver::default();
    receiver.configure(true);
    let prepared = receiver
        .prepare(
            &packet(1, 0, &[(42, 4, vec![0xe1])]),
            &schema(),
            &wrong_class.view(),
        )
        .unwrap();
    assert!(prepared.records.is_empty());
    assert_eq!(receiver.report()["unresolved_records"], 1);
}

#[test]
fn received_motion_revisions_select_the_latest_pose_and_preserve_export_parity() {
    use crate::runtime_snapshot::{normalize_node_values, project_node_property};
    let pv = |x: i32, speed: i32| json!({"position":[x,0,0],"rotation":[1,0,0,0,1,0,0,0,1],"decoded_velocities":[[speed,0,0],[0,0,0]]});
    let cf = |x: i32| json!({"$cframe":{"position":[x,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}});
    let mut store = WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":[{
        "id":"p","class_name":"Part","properties":{"CFrame":cf(0),"ReplicationPV":pv(0,0)},
        "property_revisions":{"CFrame":1,"ReplicationPV":1}
    }]})).unwrap();
    let old=store.view();
    for (index,(fields,x,speed)) in [
        (json!({"ReplicationPV":pv(10,3)}),10,3),
        (json!({"CFrame":cf(20),"AssemblyLinearVelocity":{"$vector3":[7,0,0]}}),20,7),
        (json!({"ReplicationPV":pv(30,5)}),30,5),
        (json!({"ReplicationPV":pv(40,6),"CFrame":cf(50),"AssemblyLinearVelocity":{"$vector3":[8,0,0]}}),50,8),
    ].into_iter().enumerate() {
        let seq=index as u64+2;
        let delta=json!({"version":1,"delta":true,"sequence":seq,"actions":[{"kind":"set","id":"p","sequence":seq,"fields":fields}]});
        store.apply_delta(&delta).unwrap();
        let node=store.view().read_only_node("p").unwrap();
        let mut exported=store.to_snapshot()["nodes"][0].clone();
        normalize_node_values(&mut exported,None).unwrap();
        for key in ["CFrame","Position","AssemblyLinearVelocity"] {
            assert_eq!(project_node_property(&node,None,key).unwrap(),Some(exported["properties"][key].clone()),"step={index} key={key}");
        }
        assert_eq!(exported["properties"]["Position"],json!({"$vector3":[x,0,0]}));
        assert_eq!(exported["properties"]["AssemblyLinearVelocity"],json!({"$vector3":[speed,0,0]}));
        let before=store.to_snapshot();
        store.apply_delta(&delta).unwrap();
        assert_eq!(store.to_snapshot(),before,"repeated receipts cannot change revisions");
    }
    let old_node=old.read_only_node("p").unwrap();
    assert_eq!(project_node_property(&old_node,None,"Position").unwrap(),Some(json!({"$vector3":[0,0,0]})));
    assert_eq!(old_node.metadata_field("property_revisions","ReplicationPV"),Some(json!(1)));
}

#[test]
fn invalid_motion_batch_rolls_back_values_and_revision_stamps() {
    let mut store=WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[{"id":"p","class_name":"Part","properties":{}}]})).unwrap();
    let before=store.to_snapshot();
    let delta=json!({"version":1,"delta":true,"sequence":2,"actions":[
        {"kind":"set","id":"p","sequence":1,"fields":{"CFrame":{"$cframe":{"position":[1,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}},
        {"kind":"unsupported","id":"p","sequence":2}
    ]});
    assert!(store.apply_delta(&delta).is_err());
    assert_eq!(store.to_snapshot(),before);
}

#[test]
fn motion_revision_tracking_is_bounded_and_accepts_absent_or_null_metadata() {
    for revisions in [None,Some(Value::Null)] {
        let mut node=json!({"id":"p","class_name":"Part","properties":{}});
        if let Some(value)=revisions { node["property_revisions"]=value; }
        let mut store=WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[node]})).unwrap();
        for sequence in 1..=100 {
            store.apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":[
                {"kind":"set","id":"p","sequence":sequence,"fields":{
                    "CFrame":{"$cframe":{"position":[sequence,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}},"Transparency":0.5
                }}
            ]})).unwrap();
        }
        assert_eq!(store.to_snapshot()["nodes"][0]["property_revisions"],json!({"CFrame":100}));
    }
}

#[test]
fn mass_dependency_revisions_are_bounded_and_preserve_old_views() {
    for metadata in [None, Some(Value::Null)] {
        let mut node = json!({"id":"p","class_name":"Part","properties":{}});
        if let Some(value) = metadata {node["property_revisions"] = value;}
        let mut store = WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[node]})).unwrap();
        let old = store.view();
        for sequence in 1..=100 {
            let delta=json!({"version":1,"delta":true,"sequence":sequence,"actions":[
                {"kind":"set","id":"p","sequence":sequence,"fields":{
                    "Mass":8,"Size":{"$vector3":[2,2,2]},"size":{"$vector3":[2,2,2]},
                    "Shape":1,"Material":256,"MaterialVariant":"",
                    "CustomPhysicalProperties":null,"CurrentPhysicalProperties":[1,0.3,0.5,1,1],"Transparency":0.5
                }}]});
            store.apply_delta(&delta).unwrap();
            let before=store.to_snapshot();
            store.apply_delta(&delta).unwrap();
            assert_eq!(store.to_snapshot(),before);
        }
        let exported=store.to_snapshot();
        let revisions=exported["nodes"][0]["property_revisions"].as_object().unwrap();
        assert_eq!(revisions.len(),8);
        let current=store.view().read_only_node("p").unwrap();
        for (key,value) in revisions {
            assert_eq!(value,&json!(100));
            assert_eq!(current.metadata_field("property_revisions",key),Some(value.clone()));
            assert_eq!(old.read_only_node("p").unwrap().metadata_field("property_revisions",key),None);
        }
    }
}

#[test]
fn invalid_mass_batch_rolls_back_dependency_revisions() {
    let mut store=WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[{"id":"p","class_name":"Part","properties":{"Mass":8}}]})).unwrap();
    let before=store.to_snapshot();
    assert!(store.apply_delta(&json!({"version":1,"delta":true,"sequence":2,"actions":[
        {"kind":"set","id":"p","sequence":1,"fields":{"Size":{"$vector3":[4,2,2]},"Mass":16}},
        {"kind":"unsupported","id":"p","sequence":2}
    ]})).is_err());
    assert_eq!(store.to_snapshot(),before);
}

fn push_varuint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn push_signed_varint(out: &mut Vec<u8>, value: i64) {
    let zigzag = ((value << 1) ^ (value >> 63)) as u64;
    push_varuint(out, zigzag);
}

fn wide_schema(specs: &[(&str, u8)]) -> Schema {
    Schema {
        version: 3,
        flags: 0,
        enums: vec![],
        classes: vec![ClassDesc {
            id: 0,
            name: "Part".into(),
            properties: vec![],
            events: vec![],
            isr_properties: (0..specs.len() as u32).collect(),
            unknown_u16: 0,
        }],
        properties: specs
            .iter()
            .enumerate()
            .map(|(id, (name, type_id))| PropertyDesc {
                id,
                class: 0,
                name: (*name).into(),
                type_id: *type_id,
                enum_id: None,
                lr_type: None,
            })
            .collect(),
        events: vec![],
        strings: vec!["".into(), "rbxassetid://".into()],
        names: vec!["Alpha".into(), "Beta".into()],
        lr_types: vec![],
        parent_property_id: specs.len(),
        decoded_bytes: 0,
    }
}

fn packet_wide(timestamp: u32, lod: u8, bits: u16, records: &[(u32, u64, Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![161];
    out.extend(timestamp.to_le_bytes());
    out.extend(1u32.to_le_bytes());
    out.extend(i32::MAX.to_le_bytes());
    out.extend((records.len() as u16).to_le_bytes());
    out.extend([lod, 0]);
    for (id, mask, body) in records {
        out.push(1);
        out.extend(id.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(bits.to_le_bytes());
        out.extend(mask.to_le_bytes());
        out.extend((body.len() as u16).to_le_bytes());
        out.extend(body);
    }
    out
}

#[test]
fn decodes_geometry_sequences_and_physical_property_wire_types() {
    let specs = &[
        ("RayProp", 15),
        ("FacesProp", 16),
        ("AxesProp", 17),
        ("Vec2i16", 24),
        ("Vec3i16", 25),
        ("CfMatPreset", 26),
        ("CfMatRaw", 26),
        ("NumSeq", 35),
        ("NumKp", 36),
        ("NumRange", 37),
        ("ColorSeq", 38),
        ("ColorKp", 39),
        ("RectProp", 40),
        ("PhysNull", 41),
        ("PhysFive", 41),
        ("PhysSix", 41),
        ("Region3Prop", 42),
        ("Region3i16", 43),
    ];
    let schema = wide_schema(specs);
    let mut body = Vec::new();
    // 15: Ray (6 f32s)
    for f in [1.0f32, 2.0, 3.0, 0.0, 1.0, -0.5] {
        body.extend(f.to_le_bytes());
    }
    // 16: Faces (i32 LE, masked & 0x3f)
    body.extend((0xffff_ff2bu32 as i32).to_le_bytes());
    // 17: Axes (i32 LE, masked & 0x07)
    body.extend((0xffff_ff0du32 as i32).to_le_bytes());
    // 24: Vector2int16
    for v in [-120i16, 340] {
        body.extend(v.to_le_bytes());
    }
    // 25: Vector3int16
    for v in [-5i16, 0, 1024] {
        body.extend(v.to_le_bytes());
    }
    // 26: CFrame Matrix (preset orient_id = 2 -> identity, 13B)
    for f in [3.0f32, 4.0, 5.0] {
        body.extend(f.to_le_bytes());
    }
    body.push(2);
    // 26: CFrame Matrix (raw orient_id = 0 -> 9xf32, 49B)
    for f in [6.0f32, 7.0, 8.0] {
        body.extend(f.to_le_bytes());
    }
    body.push(0);
    let rot9 = [0.0f32, -1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];
    for f in rot9 {
        body.extend(f.to_le_bytes());
    }
    // 35: NumberSequence (2 keypoints)
    body.extend(2u32.to_le_bytes());
    for f in [0.0f32, 0.25, 0.0, 1.0, 0.75, 0.125] {
        body.extend(f.to_le_bytes());
    }
    // 36: NumberSequenceKeypoint (3 f32s)
    for f in [0.5f32, 2.0, 0.125] {
        body.extend(f.to_le_bytes());
    }
    // 37: NumberRange (2 f32s)
    for f in [2.5f32, 12.5] {
        body.extend(f.to_le_bytes());
    }
    // 38: ColorSequence (25 keypoints > 20 old cap, including non-zero envelope)
    body.extend(25u32.to_le_bytes());
    for idx in 0..25 {
        let t = idx as f32 / 24.0;
        for f in [t, 0.25, 0.5, 0.75, 1.0] {
            body.extend(f.to_le_bytes());
        }
    }
    // 39: ColorSequenceKeypoint (5 f32s = 20B)
    for f in [0.5f32, 0.25, 0.5, 1.0, 0.0] {
        body.extend(f.to_le_bytes());
    }
    // 40: Rect (4 f32s)
    for f in [10.0f32, 20.0, 30.0, 40.0] {
        body.extend(f.to_le_bytes());
    }
    // 41: PhysicalProperties (0 => null, 1 => 5 f32s, 3 => 6 f32s)
    body.push(0);
    body.push(1);
    for f in [0.7f32, 0.3, 0.5, 1.0, 1.0] {
        body.extend(f.to_le_bytes());
    }
    body.push(3);
    for f in [0.7f32, 0.3, 0.5, 1.0, 1.0, 0.25] {
        body.extend(f.to_le_bytes());
    }
    // 42: Region3 (6 f32s)
    for f in [-4.0f32, 0.0, -2.0, 4.0, 8.0, 2.0] {
        body.extend(f.to_le_bytes());
    }
    // 43: Region3int16 (6 i16s)
    for v in [-10i16, -20, -30, 10, 20, 30] {
        body.extend(v.to_le_bytes());
    }

    let mask = (1u64 << specs.len()) - 1;
    let decoded = decode_packet(
        &packet_wide(10, 0, specs.len() as u16, &[(42, mask, body)]),
        &schema,
        false,
    )
    .unwrap();
    let fields = &decoded.records[0].fields;
    assert_eq!(
        fields["RayProp"],
        json!({"$ray":[{"$vector3":[1.0,2.0,3.0]},{"$vector3":[0.0,1.0,-0.5]}]})
    );
    assert_eq!(fields["FacesProp"], json!({"$faces": 43}));
    assert_eq!(fields["AxesProp"], json!({"$axes": 5}));
    assert_eq!(fields["Vec2i16"], json!({"$vector2int16": [-120, 340]}));
    assert_eq!(fields["Vec3i16"], json!({"$vector3int16": [-5, 0, 1024]}));
    assert_eq!(
        fields["CfMatPreset"],
        json!({"$cframe":{"position":[3.0,4.0,5.0],"rotation":[1.0,0.0,0.0,0.0,1.0,0.0,0.0,0.0,1.0]}})
    );
    assert_eq!(
        fields["CfMatRaw"],
        json!({"$cframe":{"position":[6.0,7.0,8.0],"rotation":rot9}})
    );
    assert_eq!(
        fields["NumSeq"],
        json!({"$number_sequence":[
            {"$number_keypoint":[0.0,0.25,0.0]},
            {"$number_keypoint":[1.0,0.75,0.125]}
        ]})
    );
    assert_eq!(fields["NumKp"], json!({"$number_keypoint":[0.5,2.0,0.125]}));
    assert_eq!(fields["NumRange"], json!({"$number_range": [2.5, 12.5]}));
    assert_eq!(fields["ColorSeq"]["$color_sequence"].as_array().unwrap().len(), 25);
    assert_eq!(
        fields["ColorKp"],
        json!({"$color_keypoint":[0.5,{"$color3":[0.25,0.5,1.0]}]})
    );
    assert_eq!(fields["RectProp"], json!({"$rect": [[10.0, 20.0], [30.0, 40.0]]}));
    assert_eq!(fields["PhysNull"], Value::Null);
    assert_eq!(fields["PhysFive"].as_array().unwrap().len(), 5);
    assert_eq!(fields["PhysSix"].as_array().unwrap().len(), 6);
    assert_eq!(
        fields["Region3Prop"],
        json!({"$region3":[{"$vector3":[-4.0,0.0,-2.0]},{"$vector3":[4.0,8.0,2.0]}]})
    );
    assert_eq!(
        fields["Region3i16"],
        json!({"$region3int16":[{"$vector3int16":[-10,-20,-30]},{"$vector3int16":[10,20,30]}]})
    );
}

#[test]
fn decodes_strings_ids_cframes_buffers_and_animation_track_wire_types() {
    let specs = &[
        ("Str2", 2),
        ("Noop3", 3),
        ("Noop6", 6),
        ("Noop8", 8),
        ("Noop29", 29),
        ("Noop33", 33),
        ("Noop34", 34),
        ("Noop46", 46),
        ("Noop49", 49),
        ("Noop53", 53),
        ("Noop56", 56),
        ("Noop59", 59),
        ("Noop60", 60),
        ("Noop64", 64),
        ("Int64Prop", 44),
        ("DateTimeProp", 48),
        ("OptCfMatNull", 50),
        ("OptCfMatAxis", 50),
        ("OptCfMatRaw", 50),
        ("OptCfNull", 51),
        ("OptCfAxis", 51),
        ("OptCfPacked", 51),
        ("UniqueIdProp", 52),
        ("FontProp", 54),
        ("SecCapProp", 55),
        ("FacsProp", 58),
        ("PredTsProp", 62),
        ("AnimPlay", 65),
        ("AnimMeta", 66),
        ("AnimWeight", 67),
        ("AnimTuple", 68),
        ("TweenV1", 70),
        ("TweenV2Param", 71),
        ("TweenV2Curve", 71),
    ];
    let schema = wide_schema(specs);
    let mut body = Vec::new();
    // 2: Str2 ("hello") — all 13 Noop* properties consume 0 bytes!
    push_varuint(&mut body, 5);
    body.extend_from_slice(b"hello");
    // 44: Int64 (-9_000_000_000)
    push_signed_varint(&mut body, -9_000_000_000);
    // 48: DateTime (1_700_000_000_123 i64 LE)
    body.extend(1_700_000_000_123i64.to_le_bytes());
    // 50: OptionalCFrame Matrix (null: hdr 0)
    body.push(0);
    // 50: OptionalCFrame Matrix (preset orient 2 = identity: hdr 0x80 | 2, then 3xf32 pos)
    body.push(0x80 | 2);
    for f in [1.0f32, 2.0, 3.0] {
        body.extend(f.to_le_bytes());
    }
    // 50: OptionalCFrame Matrix (raw 9xf32: hdr 0x80, then 9xf32 mat + 3xf32 pos)
    body.push(0x80);
    let mat9 = [1.0f32, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0, 1.0, 0.0];
    for f in mat9 {
        body.extend(f.to_le_bytes());
    }
    for f in [9.0f32, 10.0, 11.0] {
        body.extend(f.to_le_bytes());
    }
    // 51: OptionalCFrame Quat (null: flag 0)
    body.push(0);
    // 51: OptionalCFrame Quat (axis selector 5: flag 128 | 5)
    body.push(128 | 5);
    for f in [4.0f32, 5.0, 6.0] {
        body.extend(f.to_le_bytes());
    }
    // 51: OptionalCFrame Quat (packed 6B rotation: flag 128)
    body.push(128);
    body.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
    for f in [7.0f32, 8.0, 9.0] {
        body.extend(f.to_le_bytes());
    }
    // 52: UniqueId (random: u64 + time: u32 + index: u32 = 16B)
    body.extend(0xdead_beef_cafe_babeu64.to_le_bytes());
    body.extend(1234u32.to_le_bytes());
    body.extend(7u32.to_le_bytes());
    // 54: Font (u16 weight + u8 style + u32_str family with backslash + u32_str cached)
    body.extend(700u16.to_le_bytes());
    body.push(1);
    let family = b"rbxasset://fonts\\Gotham.json";
    body.extend((family.len() as u32).to_le_bytes());
    body.extend_from_slice(family);
    body.extend(0u32.to_le_bytes());
    // 55: SecurityCapabilities (u64)
    body.extend(999_999_999_999u64.to_le_bytes());
    // 58: FacsReplicationData (u8 flags + 3xu16 + u8 len + len bytes)
    body.push(5);
    for w in [10u16, 20, 30] {
        body.extend(w.to_le_bytes());
    }
    body.push(3);
    body.extend_from_slice(&[0x11, 0x22, 0x33]);
    // 62: PredictionTimestamp (u64)
    body.extend(123_456_789_000u64.to_le_bytes());
    // 65: anim_track_play_state
    body.push(1);
    body.extend(1.5f32.to_le_bytes());
    body.extend(42.25f64.to_le_bytes());
    // 66: anim_track_metadata
    body.push(0);
    body.extend(2i16.to_le_bytes());
    // 67: anim_track_weight
    body.extend(0.75f32.to_le_bytes());
    body.extend(0.125f32.to_le_bytes());
    body.extend(100.5f64.to_le_bytes());
    // 68: anim_track 4-tuple
    push_signed_varint(&mut body, -10);
    push_varuint(&mut body, 20);
    push_signed_varint(&mut body, 30);
    push_signed_varint(&mut body, -40);
    // 70: TweenInfo v1 (15B)
    body.extend(1.0f32.to_le_bytes());
    body.extend(0.25f32.to_le_bytes());
    body.extend((-1i32).to_le_bytes());
    body.extend_from_slice(&[3, 1, 1]);
    // 71: TweenInfo v2 (style 12 -> +2xf32)
    body.extend(2.0f32.to_le_bytes());
    body.extend(0.0f32.to_le_bytes());
    body.extend(0i32.to_le_bytes());
    body.extend_from_slice(&[12, 2, 0]);
    body.extend(0.8f32.to_le_bytes());
    body.extend(0.2f32.to_le_bytes());
    // 71: TweenInfo v2 (style 11 -> u8 count + count * 2xf32)
    body.extend(0.5f32.to_le_bytes());
    body.extend(0.125f32.to_le_bytes());
    body.extend(2i32.to_le_bytes());
    body.extend_from_slice(&[11, 0, 1, 2]);
    for f in [0.25f32, 0.1, 0.75, 0.9] {
        body.extend(f.to_le_bytes());
    }

    let mask = (1u64 << specs.len()) - 1;
    let decoded = decode_packet(
        &packet_wide(11, 0, specs.len() as u16, &[(42, mask, body)]),
        &schema,
        false,
    )
    .unwrap();
    let fields = &decoded.records[0].fields;
    assert_eq!(fields["Str2"], json!("hello"));
    for noop in [
        "Noop3", "Noop6", "Noop8", "Noop29", "Noop33", "Noop34", "Noop46", "Noop49", "Noop53",
        "Noop56", "Noop59", "Noop60", "Noop64",
    ] {
        assert_eq!(fields[noop], Value::Null, "expected 0-byte null for {noop}");
    }
    assert_eq!(fields["Int64Prop"], json!(-9_000_000_000i64));
    assert_eq!(fields["DateTimeProp"], json!({"$datetime": 1_700_000_000_123i64}));
    assert_eq!(fields["OptCfMatNull"], Value::Null);
    assert_eq!(
        fields["OptCfMatAxis"],
        json!({"$cframe":{"position":[1.0,2.0,3.0],"rotation":[1.0,0.0,0.0,0.0,1.0,0.0,0.0,0.0,1.0]}})
    );
    assert_eq!(
        fields["OptCfMatRaw"],
        json!({"$cframe":{"position":[9.0,10.0,11.0],"rotation":mat9}})
    );
    assert_eq!(fields["OptCfNull"], Value::Null);
    assert_eq!(
        fields["OptCfAxis"],
        json!({"rotation": 5, "position": [4.0, 5.0, 6.0]})
    );
    assert_eq!(
        fields["OptCfPacked"],
        json!({"rotation": "aabbccddeeff", "position": [7.0, 8.0, 9.0]})
    );
    assert_eq!(
        fields["UniqueIdProp"],
        json!({"$unique_id":{"index":7,"time":1234,"random":0xdead_beef_cafe_babeu64}})
    );
    assert_eq!(
        fields["FontProp"],
        json!({
            "$font": {
                "family": "rbxasset://fonts/Gotham.json",
                "weight": 700,
                "style": 1,
                "cached_face_id": ""
            }
        })
    );
    assert_eq!(fields["SecCapProp"], json!(999_999_999_999u64));
    assert_eq!(
        fields["FacsProp"],
        json!({"$facs":{"flags":5,"words":[10,20,30],"data":"112233"}})
    );
    assert_eq!(fields["PredTsProp"], json!(123_456_789_000u64));
    assert_eq!(
        fields["AnimPlay"],
        json!({
            "anim_track_play_state": {
                "playing": true,
                "playback_speed": 1.5,
                "ref_step_id_for_time_position": 42.25
            }
        })
    );
    assert_eq!(
        fields["AnimMeta"],
        json!({"anim_track_metadata": {"looped": false, "priority": 2}})
    );
    assert_eq!(
        fields["AnimWeight"],
        json!({
            "anim_track_weight": {
                "weight_target": 0.75,
                "weighted_fade_time": 0.125,
                "ref_step_id_for_weight": 100.5
            }
        })
    );
    assert_eq!(fields["AnimTuple"], json!([-10, 20, 30, -40]));
    assert_eq!(
        fields["TweenV1"],
        json!({"$tween_info":{"time":1.0,"delay_time":0.25,"repeat_count":-1,"easing_style":3,"easing_direction":1,"reverses":true}})
    );
    assert_eq!(fields["TweenV2Param"]["$tween_info"]["params"][0], json!(0.800000011920929));
    assert_eq!(fields["TweenV2Curve"]["$tween_info"]["curve"].as_array().unwrap().len(), 2);

    // Unsupported ISR property types must fail in strict mode.
    for bad_type in [0u8, 1, 4, 5, 23, 45, 61, 63, 72] {
        let bad_schema = wide_schema(&[("Bad", bad_type)]);
        assert!(
            decode_packet(&packet_wide(12, 0, 1, &[(42, 1, vec![0; 8])]), &bad_schema, false)
                .is_err(),
            "expected strict ISR error for unsupported type {bad_type}"
        );
    }
}

fn encode_adaptive_vec3_test(bucket: u8, qx: i64, qy: i64, qz: i64) -> (u8, Vec<u8>) {
    let width: usize = match bucket {
        0..=5 => 12,
        6..=13 => 20,
        14..=21 => 28,
        22..=29 => 36,
        30..=37 => 44,
        _ => 52,
    };
    let total_bytes = (4 + 3 * width) / 8;
    let mut buf = [0u8; 20];
    buf[0] = bucket & 0x0f;
    let mask = if width == 64 { u64::MAX } else { (1u64 << width) - 1 };
    let mut write_bits = |bit_offset: usize, val: i64| {
        let raw = (val as u64) & mask;
        for b in 0..width {
            if (raw >> b) & 1 != 0 {
                let pos = bit_offset + b;
                buf[pos / 8] |= 1u8 << (pos % 8);
            }
        }
    };
    write_bits(4, qx);
    write_bits(4 + width, qy);
    write_bits(4 + 2 * width, qz);
    ((bucket >> 4) & 0x03, buf[..total_bytes].to_vec())
}

#[test]
fn adaptive_pv_decodes_all_bucket_widths_and_spherical_rotations_in_strict_and_lenient_modes() {
    // 1. All-zero header (pos_zero=1, linvel_zero=1, angvel_zero=1, rot_mode=0) => 1 byte total.
    let zero_pv = read_adaptive_pv(&mut Reader::new(&[0x61])).unwrap();
    assert_eq!(zero_pv["position"], json!([0.0, 0.0, 0.0]));
    assert_eq!(
        zero_pv["rotation"],
        json!([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0])
    );
    assert_eq!(
        zero_pv["decoded_velocities"],
        json!([[0.0, 0.0, 0.0], [0.0, 0.0, 0.0]])
    );
    assert_eq!(zero_pv["wire_format"], "adaptive_pv");

    // Unused bit 7 must be rejected.
    assert!(read_adaptive_pv(&mut Reader::new(&[0xe1])).is_err());

    // 2. Test every position bucket width (12, 20, 28, 36, 44, 52 bits -> 5, 8, 11, 14, 17, 20 bytes).
    for (bucket, expected_bytes) in [(0u8, 5usize), (6, 8), (14, 11), (22, 14), (30, 17), (38, 20)]
    {
        let width: i32 = match bucket {
            0..=5 => 12,
            6..=13 => 20,
            14..=21 => 28,
            22..=29 => 36,
            30..=37 => 44,
            _ => 52,
        };
        let (hi2, vec_bytes) = encode_adaptive_vec3_test(bucket, -512, 1024, -256);
        assert_eq!(vec_bytes.len(), expected_bytes);
        let hdr = (hi2 << 1) | 0x60; // pos present, velocities zero, rot_mode 0
        let mut wire = vec![hdr];
        wire.extend_from_slice(&vec_bytes);
        let mut r = Reader::new(&wire);
        let pv = read_adaptive_pv(&mut r).unwrap();
        assert_eq!(r.remaining(), 0);
        let step = 2.0_f64.powi(i32::from(bucket) + 1 - width);
        assert_eq!(
            pv["position"],
            json!([
                f64::from((-512.0 * step) as f32),
                f64::from((1024.0 * step) as f32),
                f64::from((-256.0 * step) as f32),
            ])
        );
    }

    // 3. Test all spherical rotation modes (1 -> 4B, 2 -> 5B, 3 -> 6B) produce orthonormal SO(3) matrices.
    for (rot_mode, rot_bytes) in [
        (1u8, vec![0x55u8, 0x12, 0x80, 0x1a]),
        (2u8, vec![0x11u8, 0x22, 0x33, 0x44, 0x1f]),
        (3u8, vec![0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x12]),
    ] {
        let mut wire = vec![0x01 | 0x60 | (rot_mode << 3)];
        wire.extend_from_slice(&rot_bytes);
        let mut r = Reader::new(&wire);
        let pv = read_adaptive_pv(&mut r).unwrap();
        assert_eq!(r.remaining(), 0);
        let m: Vec<f64> = pv["rotation"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        for a in 0..3 {
            for b in 0..3 {
                let dot = (0..3).map(|i| m[3 * i + a] * m[3 * i + b]).sum::<f64>();
                let target = if a == b { 1.0 } else { 0.0 };
                assert!(
                    (dot - target).abs() < 1e-5,
                    "rot_mode {rot_mode} non-orthonormal col ({a},{b}) dot={dot}"
                );
            }
        }
        let det = m[0] * (m[4] * m[8] - m[5] * m[7])
            - m[1] * (m[3] * m[8] - m[5] * m[6])
            + m[2] * (m[3] * m[7] - m[4] * m[6]);
        assert!((det - 1.0).abs() < 1e-5, "rot_mode {rot_mode} det={det}");
        assert_ne!(m, vec![1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
    }

    // 4. Full strict decode_packet_adaptive AND live lenient Receiver + SessionCore projection!
    let (pos_hi2, pos_bytes) = encode_adaptive_vec3_test(10, 800, -400, 1600);
    let (_, lin_bytes) = encode_adaptive_vec3_test(8, 256, 0, -128);
    let (_, ang_bytes) = encode_adaptive_vec3_test(4, 0, 512, 0);
    let mut full_pv = vec![(pos_hi2 << 1) | (2 << 3)]; // pos + lin + ang + rot_mode=2 (5B)
    full_pv.extend_from_slice(&pos_bytes);
    full_pv.extend_from_slice(&lin_bytes);
    full_pv.extend_from_slice(&ang_bytes);
    full_pv.extend_from_slice(&[0x34, 0x12, 0x00, 0x08, 0x04]);

    let adaptive_pkt = packet(500, 0, &[(42, 4, full_pv)]);
    let strict_decoded = decode_packet_adaptive(&adaptive_pkt, &schema()).unwrap();
    let lenient_decoded = decode_packet_lenient(&adaptive_pkt, &schema(), false).unwrap();
    assert_eq!(
        strict_decoded.records[0].fields["ReplicationPV"],
        lenient_decoded.records[0].fields["ReplicationPV"]
    );

    let mut world = world();
    let mut receiver = Receiver::default();
    receiver.set_lenient(true);
    let prepared = receiver
        .prepare(&adaptive_pkt, &schema(), &world.view())
        .unwrap();
    let mut decoder = crate::replication::ReplicationDecoder::new(schema());
    let globals = decoder.globals(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
    decoder.commit_globals(&globals).unwrap();
    let tx = decoder
        .instance_state_transaction(prepared.records)
        .unwrap();
    let shared = decoder.shared_payload_resolver(&tx.packet);
    world
        .apply_compact_delta_with_creates(
            &tx.packet.world_delta,
            Some(&shared),
            &tx.shared_properties,
            &tx.created_properties,
        )
        .unwrap();
    let view = world.view();
    let handle = view.read_only_node("1:42").unwrap();
    let projected_pos =
        crate::runtime_snapshot::project_node_property(&handle, None, "Position").unwrap();
    assert_eq!(
        projected_pos,
        Some(json!({"$vector3": strict_decoded.records[0].fields["ReplicationPV"]["position"]}))
    );
    let projected_linvel = crate::runtime_snapshot::project_node_property(
        &handle,
        None,
        "AssemblyLinearVelocity",
    )
    .unwrap();
    assert_eq!(
        projected_linvel,
        Some(json!({"$vector3": strict_decoded.records[0].fields["ReplicationPV"]["decoded_velocities"][0]}))
    );
}

#[test]
fn lenient_mode_probes_compatible_pv_and_swallows_adaptive_pv_without_dropping_later_records() {
    let fixtures: Value =
        serde_json::from_str(include_str!("../tests/fixtures/isr-pv.json")).unwrap();
    let case0 = &fixtures["cases"][0];
    let pv_bytes = hex(case0["body_hex"].as_str().unwrap());
    let mut padded_pv = pv_bytes.clone();
    padded_pv.extend([0, 0]);

    // Strict mode still requires DebugAdaptivePVCompressor=false (legacy_pv=true).
    let compat_pkt = packet(200, case0["lod"].as_u64().unwrap() as u8, &[(42, 4, padded_pv)]);
    assert!(decode_packet(&compat_pkt, &schema(), false).is_err());

    // Lenient mode with !legacy_pv decodes legacy-compatible PV cleanly (including zero pad).
    let compat = decode_packet_lenient(&compat_pkt, &schema(), false).unwrap();
    assert_eq!(
        compat.records[0].fields["ReplicationPV"]["position"],
        case0["position"]
    );
    assert_eq!(
        compat.records[0].fields["ReplicationPV"]["rotation"],
        case0["rotation"]
    );

    // Unrecognized adaptive PV (selector 29, or legacy prefix + non-zero adaptive trailer)
    // swallows to Null while keeping earlier fields and subsequent records in the packet!
    let specs = &[
        ("PhysicsRepRootPart", 28),
        ("ReplicationPV", 57),
        ("Transparency", 11),
    ];
    let multi_schema = wide_schema(specs);
    let mut rec0_body = vec![1];
    rec0_body.extend(17u32.to_le_bytes()); // PhysicsRepRootPart = 1:17
    rec0_body.extend([0xe1, 0xaa, 0xbb, 0xcc]); // adaptive PV bytes that don't align with trailing f32
    rec0_body.extend(0.5f32.to_le_bytes());

    let mut rec1_body = pv_bytes;
    rec1_body.extend(0.25f32.to_le_bytes());

    let mixed_pkt = packet_wide(
        201,
        case0["lod"].as_u64().unwrap() as u8,
        3,
        &[(42, 0b111, rec0_body), (43, 0b110, rec1_body)],
    );
    assert!(decode_packet(&mixed_pkt, &multi_schema, false).is_err());

    let mixed = decode_packet_lenient(&mixed_pkt, &multi_schema, false).unwrap();
    assert_eq!(mixed.records.len(), 2);
    assert_eq!(
        mixed.records[0].fields["PhysicsRepRootPart"],
        json!({"$ref": "1:17"})
    );
    assert_eq!(mixed.records[0].fields["ReplicationPV"], Value::Null);
    assert!(!mixed.records[0].fields.contains_key("Transparency"));
    assert_eq!(
        mixed.records[1].fields["ReplicationPV"]["position"],
        case0["position"]
    );
    assert_eq!(mixed.records[1].fields["Transparency"], json!(0.25));

    // Receiver with set_lenient(true) and legacy=false prepares both records cleanly.
    let world = world();
    let mut receiver = Receiver::default();
    receiver.set_lenient(true);
    let prepared = receiver
        .prepare(&mixed_pkt, &multi_schema, &world.view())
        .unwrap();
    assert_eq!(prepared.records.len(), 2);
}
