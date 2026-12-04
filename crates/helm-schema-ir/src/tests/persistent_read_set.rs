use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use helm_schema_core::{Predicate, ValuesPath};
use test_util::prelude::sim_assert_eq;

use super::ReadSet;
use crate::value::{ReadCoverage, RuntimeRead};

fn read(index: usize) -> RuntimeRead {
    RuntimeRead {
        validity: None,
        coverage: if index.is_multiple_of(2) {
            ReadCoverage::ExactPath
        } else {
            ReadCoverage::UnknownRegion
        },
        path: ValuesPath::parse(&format!("key{index:04}")),
        condition: Predicate::truthy_path(format!("flag{}", index % 3)),
    }
}

fn addresses(set: &ReadSet) -> BTreeMap<RuntimeRead, *const RuntimeRead> {
    set.iter()
        .map(|entry| (entry.clone(), std::ptr::from_ref(entry)))
        .collect()
}

#[test]
fn insertion_and_union_match_complete_sorted_read_sets() {
    let mut left = ReadSet::default();
    let mut right = ReadSet::default();
    let mut expected = BTreeSet::new();
    for index in (0..257).map(|index| (index * 73) % 257) {
        let entry = read(index);
        expected.insert(entry.clone());
        if index % 3 == 0 {
            left.insert(entry);
        } else {
            right.insert(entry);
        }
    }
    let union = left.union(&right);
    sim_assert_eq!(have: union.iter().cloned().collect::<Vec<_>>(), want: expected.into_iter().collect::<Vec<_>>());
    let reverse = right.union(&left);
    sim_assert_eq!(have: union, want: reverse);
    sim_assert_eq!(have: union.iter().len(), want: 257);

    let coverages = [
        ReadCoverage::ExactPath,
        ReadCoverage::UnknownRegion,
        ReadCoverage::DefaultFallback,
        ReadCoverage::RootMergeFallback,
        ReadCoverage::OpaqueValuesRoot,
        ReadCoverage::SerializedInfluence,
        ReadCoverage::MemberHost { allows_nil: false },
        ReadCoverage::MemberHost { allows_nil: true },
        ReadCoverage::MapArgument { allows_nil: false },
        ReadCoverage::MapArgument { allows_nil: true },
    ];
    let mut mixed = ReadSet::default();
    for index in (0..257).map(|index| (index * 73) % 257) {
        let mut entry = read(index);
        entry.coverage = coverages[index % coverages.len()];
        mixed.insert(entry);
    }
    let original_addresses = addresses(&mixed);
    for coverage in coverages {
        let filtered = mixed.without_coverage(coverage);
        let expected = mixed
            .iter()
            .filter(|read| read.coverage != coverage)
            .cloned()
            .collect::<BTreeSet<_>>();
        sim_assert_eq!(have: filtered.iter().cloned().collect::<BTreeSet<_>>(), want: expected);
        for (entry, address) in addresses(&filtered) {
            sim_assert_eq!(have: original_addresses.get(&entry), want: Some(&address));
        }
        let unchanged = filtered.without_coverage(coverage);
        assert!(
            filtered
                .log
                .as_ref()
                .zip(unchanged.log.as_ref())
                .is_some_and(|(left, right)| Rc::ptr_eq(left, right))
        );
    }
}

#[test]
fn forks_duplicates_and_identical_unions_keep_the_same_log_and_entries() {
    let mut original: ReadSet = (0..128).map(read).collect();
    let frozen = original.clone();
    let old_addresses = addresses(&frozen);
    assert!(
        original
            .log
            .as_ref()
            .zip(frozen.log.as_ref())
            .is_some_and(|(left, right)| Rc::ptr_eq(left, right))
    );
    let identical = original.union(&frozen);
    assert!(
        original
            .log
            .as_ref()
            .zip(identical.log.as_ref())
            .is_some_and(|(left, right)| Rc::ptr_eq(left, right))
    );
    original.insert(read(17));
    sim_assert_eq!(have: original.len(), want: 128);
    original.insert(read(1000));
    let merged = original.union(&frozen);
    let merged_addresses = addresses(&merged);
    for (entry, address) in old_addresses {
        sim_assert_eq!(have: merged_addresses.get(&entry), want: Some(&address));
    }
    sim_assert_eq!(have: frozen.len(), want: 128);
    sim_assert_eq!(have: original.len(), want: 129);
    original.clear();
    sim_assert_eq!(have: original.len(), want: 0);
    sim_assert_eq!(have: frozen.len(), want: 128);
}

#[test]
fn divergent_forks_union_without_cloning_any_shared_read_entry() {
    let base: ReadSet = (0..128).map(read).collect();
    let mut left = base.clone();
    let mut right = base.clone();
    left.insert(read(1000));
    right.insert(read(2000));
    let union = left.union(&right);
    let actual = addresses(&union);
    for (entry, address) in addresses(&base) {
        sim_assert_eq!(have: actual.get(&entry), want: Some(&address));
    }
    sim_assert_eq!(have: union.len(), want: 130);
}

#[test]
fn one_read_key_keeps_each_recording_time_validity_witness() {
    fn witness(flag: &str) -> RuntimeRead {
        let mut read = read(0);
        let atom = helm_schema_core::ValidityAtom::new(
            Predicate::True,
            true,
            Some(Predicate::truthy_path(flag)),
            &mut |_| None,
        );
        read.validity = Some(helm_schema_core::Validity::new(None, vec![atom]));
        read
    }

    let first = witness("first");
    let second = witness("second");
    let left: ReadSet = [read(0), first.clone()].into_iter().collect();
    let right: ReadSet = [first.clone(), second.clone()].into_iter().collect();
    let mut joined = left.union(&right);
    sim_assert_eq!(have: joined.len(), want: 1);
    sim_assert_eq!(have: joined.iter().len(), want: 3);
    joined.insert(first.clone());
    sim_assert_eq!(have: joined.iter().len(), want: 3);
    let mut expected = vec![read(0), first, second];
    expected.sort();
    sim_assert_eq!(
        have: joined.recorded(ReadCoverage::ExactPath).into_iter().cloned().collect::<Vec<_>>(),
        want: expected
    );
}

#[test]
fn projection_retains_the_first_equal_condition_in_each_exit() {
    let first = read(0);
    let alternate = read(0);
    sim_assert_eq!(have: first, want: alternate);
    assert_ne!(first.condition.node_id(), alternate.condition.node_id());

    let earlier = ReadSet::from_iter([first.clone()]);
    let later = ReadSet::from_iter([alternate.clone()]);
    let joined = earlier.union(&later);
    let reversed = later.union(&earlier);
    let witnesses = ReadSet::collect_projection_witnesses([&joined, &joined, &reversed], |_| true);
    sim_assert_eq!(
        have: witnesses.iter().map(|read| read.condition.node_id()).collect::<Vec<_>>(),
        want: vec![first.condition.node_id(), alternate.condition.node_id()]
    );
}
