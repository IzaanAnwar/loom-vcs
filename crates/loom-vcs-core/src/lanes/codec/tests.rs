use super::*;

fn binding(tag: u8) -> Binding {
    Binding { backend: BackendKind::Directory, version: 3, bytes: vec![tag; 5].into() }
}

fn generation(id: u64) -> Gen {
    Gen { id: GenId(id), binding: binding(id as u8), seen: TreeId::new(&[id as u8; 20]).unwrap() }
}

fn lane(pending: Option<Pending>) -> Lane {
    Lane {
        id: CopyId(7),
        name_key: NameKey::of("Feature").unwrap(),
        place: binding(9),
        state: LaneState::Active,
        change: ChangeId::new(&[4; 16]).unwrap(),
        live: Some(generation(1)),
        pending,
    }
}

#[test]
fn every_lane_shape_reads_back_as_written() {
    let shapes = [
        None,
        Some(Pending { kind: PendingKind::Create, slot: GenId(2), next: Some(generation(2)), prior: None }),
        Some(Pending {
            kind: PendingKind::Update,
            slot: GenId(2),
            next: Some(generation(2)),
            prior: Some(generation(1)),
        }),
        Some(Pending { kind: PendingKind::Archive, slot: GenId(3), next: None, prior: Some(generation(1)) }),
    ];
    for pending in shapes {
        let lane = lane(pending);
        assert_eq!(decode_lane(&encode_lane(&lane).unwrap()).unwrap(), lane);
    }
}

#[test]
fn a_lane_whose_name_folds_longer_reads_back_as_written() {
    let mut lane = lane(None);
    lane.name_key = NameKey::of(&"\u{130}".repeat(86)).unwrap();
    assert_eq!(decode_lane(&encode_lane(&lane).unwrap()).unwrap(), lane);
}

#[test]
fn retired_and_foreign_records_read_back_as_written() {
    let retired = Retired {
        generation: generation(3),
        slot: GenId(4),
        change: Some(ChangeId::new(&[1; 16]).unwrap()),
        prune: PruneState::RootRemoving,
        last_capture: TreeId::new(&[2; 20]).unwrap(),
    };
    assert_eq!(decode_retired(&encode_retired(&retired).unwrap()).unwrap(), retired);
    assert_eq!(decode_binding(&encode_binding(&binding(5)).unwrap()).unwrap(), binding(5));
}

#[test]
fn a_record_from_a_newer_format_is_refused_by_name() {
    let mut bytes = encode_lane(&lane(None)).unwrap();
    bytes[0] = LANE_FORMAT + 1;
    let err = decode_lane(&bytes).unwrap_err().to_string();
    assert!(err.contains("lane format 2") && err.contains("left unchanged"), "{err}");
}

#[test]
fn a_record_from_an_older_format_is_refused_by_name() {
    let mut bytes = encode_lane(&lane(None)).unwrap();
    bytes[0] = LANE_FORMAT - 1;
    let err = decode_lane(&bytes).unwrap_err().to_string();
    assert!(err.contains("lane format 0, older") && err.contains("left unchanged"), "{err}");
}

#[test]
fn a_cut_or_padded_record_is_corrupt() {
    let bytes = encode_lane(&lane(None)).unwrap();
    for cut in 1..bytes.len() {
        assert!(decode_lane(&bytes[..cut]).is_err(), "cut at {cut} was accepted");
    }
    let mut padded = bytes.clone();
    padded.push(0);
    assert!(decode_lane(&padded).is_err());
}

#[test]
fn a_huge_length_is_refused_before_anything_is_allocated() {
    let mut bytes = vec![LANE_FORMAT];
    bytes.extend_from_slice(&7u64.to_be_bytes());
    bytes.extend_from_slice(&u32::MAX.to_be_bytes());
    let err = decode_lane(&bytes).unwrap_err().to_string();
    assert!(err.contains("claims"), "{err}");
}

#[test]
fn a_stored_name_that_is_not_one_component_is_refused() {
    let mut lane = lane(None);
    lane.name_key = NameKey::of("ab").unwrap();
    let mut bytes = encode_lane(&lane).unwrap();
    let name_at = 1 + 8 + 4;
    assert_eq!(&bytes[name_at..name_at + 2], b"ab");
    bytes[name_at + 1] = b'/';
    assert!(decode_lane(&bytes).is_err());
}
