use std::collections::BTreeMap;

use super::*;

/// A small deterministic generator, so a failing sequence can be replayed from its seed.
struct Steps(u64);

impl Steps {
    fn next(&mut self, below: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % below
    }
}

fn key(n: u64) -> Vec<u8> {
    n.to_be_bytes().to_vec()
}

fn built_fresh(store: &mut MemoryNodes, map: &BTreeMap<Vec<u8>, Vec<u8>>) -> Root {
    let mut root = None;
    for (k, v) in map {
        root = Some(insert(store, root, k, v).unwrap());
    }
    root
}

#[test]
fn random_inserts_and_removes_agree_with_an_ordered_map() {
    for seed in 1..=20u64 {
        let mut steps = Steps(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let (mut store, mut root, mut model) = (MemoryNodes::default(), None, BTreeMap::new());
        for _ in 0..400 {
            let k = key(steps.next(120));
            if steps.next(3) == 0 {
                root = remove(&mut store, root, &k).unwrap();
                model.remove(&k);
            } else {
                let v = steps.next(1000).to_be_bytes().to_vec();
                root = Some(insert(&mut store, root, &k, &v).unwrap());
                model.insert(k.clone(), v);
            }
            assert_eq!(get(&store, root, &k).unwrap().map(Vec::from), model.get(&k).cloned(), "seed {seed}");
            assert_eq!(len(&store, root).unwrap(), model.len() as u64, "seed {seed}");
        }
        let mut all: Vec<_> = entries(&store, root).unwrap().into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        all.sort();
        assert_eq!(all, model.clone().into_iter().collect::<Vec<_>>(), "seed {seed}");
        assert_eq!(root, built_fresh(&mut store, &model), "seed {seed}: the shape depends on history");
    }
}

#[test]
fn removing_every_entry_leaves_the_empty_map() {
    let mut store = MemoryNodes::default();
    let mut root = None;
    for n in 0..100 {
        root = Some(insert(&mut store, root, &key(n), b"v").unwrap());
    }
    for n in 0..100 {
        root = remove(&mut store, root, &key(n)).unwrap();
    }
    assert_eq!(root, None);
}

#[test]
fn removing_a_missing_key_keeps_the_same_root() {
    let mut store = MemoryNodes::default();
    let root = Some(insert(&mut store, None, &key(1), b"v").unwrap());
    assert_eq!(remove(&mut store, root, &key(2)).unwrap(), root);
}

#[test]
fn a_change_writes_bytes_that_grow_with_the_log_of_the_map() {
    let cost_at = |size: u64| {
        let mut store = MemoryNodes::default();
        let mut root = None;
        for n in 0..size {
            root = Some(insert(&mut store, root, &key(n), &[7; 100]).unwrap());
        }
        let before = store.bytes_written();
        insert(&mut store, root, &key(size / 2), &[8; 100]).unwrap();
        store.bytes_written() - before
    };
    let (small, large) = (cost_at(1_000), cost_at(100_000));
    // 100 times the entries is log16(100), about 1.7 more levels, which the hashes can round up to 3. Each level
    // adds one branch of at most 16 node names.
    assert!(large <= small + 3 * (16 * 32 + 16), "1k entries: {small} bytes, 100k: {large} bytes");
}

#[test]
fn a_corrupt_branch_is_refused_not_followed() {
    let mut store = MemoryNodes::default();
    let tiny = Node::Branch { count: 3, children: vec![(0, NodeId([0; 32]))] }.encode().unwrap();
    let id = store.put(tiny).unwrap();
    assert!(get(&store, Some(id), b"k").is_err());
}

#[test]
fn a_branch_without_children_is_refused() {
    let mut store = MemoryNodes::default();
    let hollow = Node::Branch { count: 20, children: vec![] }.encode().unwrap();
    let id = store.put(hollow).unwrap();
    assert!(len(&store, Some(id)).is_err(), "its count would disagree with its entries");
    assert!(entries(&store, Some(id)).is_err());
}

#[test]
fn a_value_over_the_field_limit_is_refused_and_nothing_is_stored() {
    let mut store = MemoryNodes::default();
    let one_byte_over_a_field = vec![0; (1 << 16) + 1];
    assert!(insert(&mut store, None, b"k", &one_byte_over_a_field).is_err());
    assert!(store.is_empty());
}

#[test]
fn a_map_built_at_once_equals_one_built_entry_by_entry() {
    let mut store = MemoryNodes::default();
    let model: BTreeMap<Vec<u8>, Vec<u8>> = (0..300u64).map(|n| (key(n), vec![n as u8])).collect();
    let entries = model.iter().map(|(k, v)| (k.clone().into(), v.clone().into())).collect();
    assert_eq!(from_entries(&mut store, entries).unwrap(), built_fresh(&mut store, &model));
    assert_eq!(from_entries(&mut store, vec![]).unwrap(), None);
}

#[test]
fn diff_names_exactly_the_keys_that_differ() {
    let mut store = MemoryNodes::default();
    let mut a = None;
    for n in 0..500 {
        a = Some(insert(&mut store, a, &key(n), b"same").unwrap());
    }
    let mut b = remove(&mut store, a, &key(7)).unwrap();
    b = Some(insert(&mut store, b, &key(8), b"changed").unwrap());
    b = Some(insert(&mut store, b, &key(900), b"new").unwrap());
    let mut changes = diff(&store, a, b).unwrap();
    changes.sort();
    let expected: Vec<Change> = vec![
        (key(7).into(), Some(b"same".as_slice().into()), None),
        (key(8).into(), Some(b"same".as_slice().into()), Some(b"changed".as_slice().into())),
        (key(900).into(), None, Some(b"new".as_slice().into())),
    ];
    let mut expected = expected;
    expected.sort();
    assert_eq!(changes, expected);
    assert!(diff(&store, a, a).unwrap().is_empty());
    assert_eq!(diff(&store, None, b).unwrap().len(), 500, "every key of a map differs from the empty map");
}
