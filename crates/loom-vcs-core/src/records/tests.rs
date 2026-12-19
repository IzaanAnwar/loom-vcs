use super::*;

fn change(n: u8) -> ChangeId {
    ChangeId::new(&[n; 16]).unwrap()
}

fn commit(n: u8) -> CommitId {
    CommitId::new(&[n; 20]).unwrap()
}

fn publish(n: u8) -> PublishRecord {
    PublishRecord {
        change: change(n),
        remote: "origin".into(),
        branch: format!("work-{n}"),
        sent: commit(n),
        base: "main".into(),
        pr: Some(PrNumber(u64::from(n))),
    }
}

fn landing(n: u8, carry: Option<ChangeId>) -> LandingRecord {
    LandingRecord { change: change(n), sent: commit(n), landed: commit(n + 100), carry }
}

fn branch(state: BranchState, teammate_head: Option<CommitId>) -> BranchRecord {
    BranchRecord { remote: "origin".into(), branch: "work".into(), change: change(1), state, teammate_head }
}

#[test]
fn every_record_reads_back_as_written_and_names_its_commits() {
    let mut store = MemoryRecords::default();
    let records = (publish(1), PublishRecord { pr: None, ..publish(2) }, landing(3, Some(change(9))), landing(4, None));
    write(&mut store, &records.0).unwrap();
    write(&mut store, &records.1).unwrap();
    write(&mut store, &records.2).unwrap();
    write(&mut store, &records.3).unwrap();
    for state in BranchState::ALL {
        let record = branch(*state, Some(commit(7)));
        assert_eq!(BranchRecord::from_stored(&record.to_stored().unwrap()).unwrap(), record);
    }
    write(&mut store, &branch(BranchState::Shared, Some(commit(7)))).unwrap();

    assert_eq!(read_all::<PublishRecord>(&store).unwrap(), [records.0, records.1]);
    assert_eq!(read_all::<LandingRecord>(&store).unwrap(), [records.2.clone(), records.3]);
    assert_eq!(store.list(RecordKind::Landing).unwrap()[0].commits, [commit(3), commit(103)]);
    assert_eq!(store.list(RecordKind::Branch).unwrap()[0].commits, [commit(7)]);
    assert_eq!(read::<LandingRecord>(&store, &LandingRecord::key_for(&change(3))).unwrap(), Some(records.2));
}

#[test]
fn writing_a_record_again_replaces_it() {
    let mut store = MemoryRecords::default();
    write(&mut store, &branch(BranchState::Published, None)).unwrap();
    write(&mut store, &branch(BranchState::Replaced, Some(commit(8)))).unwrap();
    assert_eq!(read_all::<BranchRecord>(&store).unwrap(), [branch(BranchState::Replaced, Some(commit(8)))]);
}

#[test]
fn a_damaged_or_unknown_record_is_refused_not_guessed() {
    let stored = publish(1).to_stored().unwrap();
    for cut in 0..stored.value.len() {
        let damaged = Stored { value: stored.value[..cut].into(), ..stored.clone() };
        assert!(PublishRecord::from_stored(&damaged).is_err(), "cut at {cut}");
    }
    let mut longer = stored.value.to_vec();
    longer.push(0);
    assert!(PublishRecord::from_stored(&Stored { value: longer.into(), ..stored.clone() }).is_err());
    let mut newer = stored.value.to_vec();
    newer[0] = codec::VERSION + 1;
    let err = PublishRecord::from_stored(&Stored { value: newer.into(), ..stored.clone() }).unwrap_err();
    assert!(err.to_string().contains("version"), "{err}");
    assert!(LandingRecord::from_stored(&stored).is_err(), "a publish record is not a landing");
}

#[test]
fn a_name_over_the_field_limit_is_refused_when_written() {
    let record = PublishRecord { branch: "b".repeat(5000), ..publish(1) };
    assert!(record.to_stored().is_err());
}

#[test]
fn kinds_keep_their_tags() {
    for kind in RecordKind::ALL {
        assert_eq!(RecordKind::from_tag(kind.tag()), Some(*kind));
    }
    assert_eq!(RecordKind::from_tag(0), None);
}

#[test]
fn landed_reads_landings_and_reapply_returns_only_the_touched_ones_that_landed() {
    let mut store = MemoryRecords::default();
    write(&mut store, &landing(1, Some(change(9)))).unwrap();
    write(&mut store, &landing(2, None)).unwrap();
    write(&mut store, &publish(3)).unwrap();

    assert_eq!(store.landed(&change(1)).unwrap(), Some(landing(1, Some(change(9)))));
    assert_eq!(store.landed(&change(3)).unwrap(), None, "published is not landed");
    let touched = [change(3), change(2), change(5)];
    assert_eq!(store.reapply(&touched).unwrap(), [landing(2, None)]);
}

#[test]
fn landed_commits_are_every_sent_and_landed_commit_and_no_published_one() {
    let mut store = MemoryRecords::default();
    write(&mut store, &landing(1, None)).unwrap();
    write(&mut store, &landing(2, Some(change(9)))).unwrap();
    write(&mut store, &publish(3)).unwrap();

    let expected = [commit(1), commit(2), commit(101), commit(102)].into_iter().collect();
    assert_eq!(store.landed_commits().unwrap(), expected);
}
