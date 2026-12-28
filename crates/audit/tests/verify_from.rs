mod common;

use common::{chain, head};
use geekofio_audit::{
    Anchor, AuditError, ContextValue, Entry, Head, Outcome, ReasonCode, Verifier, verify,
    verify_from, verify_from_all,
};

const ZERO: [u8; 32] = [0; 32];
const EMPTY: Head = Head {
    count: 0,
    hash: ZERO,
};

/// The head the log had when it was `count` entries long.
fn at(entries: &[Entry], count: usize) -> Head {
    head(&entries[..count])
}

/// The empty head has to be asked for by name.
fn anchor(head: Head) -> Anchor {
    if head == EMPTY {
        Anchor::never_anchored()
    } else {
        Anchor::new(head).unwrap()
    }
}

fn stream(mut verifier: Verifier, entries: &[Entry]) -> Result<Head, AuditError> {
    // Errors are ignored here so that `finish` has to remember them.
    for entry in entries {
        let _ = verifier.push(entry);
    }
    verifier.finish()
}

/// All three forms give one answer.
fn check(entries: &[Entry], anchored: &Head) -> Result<Head, AuditError> {
    let anchored = anchor(*anchored);
    let answer = verify_from(entries, &anchored);
    assert_eq!(verify_from_all(entries, &[anchored]), answer);
    assert_eq!(
        Verifier::new(&anchored).and_then(|v| Ok(stream(v, entries))?),
        answer
    );
    answer
}

/// Numbers and links a chain afresh from `from` on, as a writer who rewrites it would.
fn relink(entries: &mut [Entry], from: usize) {
    for index in from..entries.len() {
        entries[index].previous_hash = if index == 0 {
            ZERO
        } else {
            entries[index - 1].hash
        };
        entries[index].sequence = index as u64;
        entries[index].hash = entries[index].computed_hash();
    }
}

#[test]
fn every_older_head_accepts_the_longer_log() {
    let entries = chain(6);
    for count in 0..=6 {
        let anchored = at(&entries, count);
        assert_eq!(check(&entries, &anchored), Ok(head(&entries)), "{count}");
    }
    assert_eq!(check(&[], &EMPTY), Ok(EMPTY));
}

type Alter = fn(&mut Vec<Entry>);

fn wrong(sequence: u64, found: u64) -> AuditError {
    AuditError::WrongSequence { sequence, found }
}

/// Every anchor, from the empty one to the whole log, sees what the chain itself shows.
#[test]
fn an_unsound_chain_is_rejected_whatever_the_anchor() {
    let altered = |sequence| AuditError::AlteredEntry { sequence };
    let broken = |sequence| AuditError::BrokenLink { sequence };
    let cases: [(Alter, AuditError); 18] = [
        (|e| e[2].time_micros += 1, altered(2)),
        (|e| e[2].chain.reverse(), altered(2)),
        (|e| e[2].action.push('x'), altered(2)),
        (|e| e[2].resource.push('x'), altered(2)),
        (
            |e| {
                e[2].context.insert("more".into(), ContextValue::Long(1));
            },
            altered(2),
        ),
        (|e| e[2].outcome = Outcome::NeedsApproval, altered(2)),
        (
            |e| {
                e[2].outcome = Outcome::Deny {
                    reason: ReasonCode::EmptyChain,
                    detail: String::new(),
                }
            },
            altered(2),
        ),
        (|e| e[2].hash[31] ^= 1, altered(2)),
        (|e| e[2].previous_hash[0] ^= 1, broken(2)),
        (
            |e| {
                e[2].action.push('x');
                e[2].hash = e[2].computed_hash();
            },
            broken(3),
        ),
        (
            |e| {
                e.remove(0);
            },
            wrong(0, 1),
        ),
        (
            |e| {
                e.remove(2);
            },
            wrong(2, 3),
        ),
        (|e| e.swap(2, 3), wrong(2, 3)),
        (|e| e.insert(3, e[2].clone()), wrong(3, 2)),
        (|e| e.push(e[4].clone()), wrong(5, 4)),
        (|e| e[4].sequence = u64::MAX, wrong(4, u64::MAX)),
        (
            |e| {
                e[0].previous_hash = [1; 32];
                e[0].hash = e[0].computed_hash();
            },
            broken(0),
        ),
        (
            |e| {
                for entry in e.iter_mut() {
                    entry.sequence += 1;
                    entry.hash = entry.computed_hash();
                }
            },
            wrong(0, 1),
        ),
    ];
    for (number, (alter, expected)) in cases.into_iter().enumerate() {
        let original = chain(5);
        let mut entries = original.clone();
        alter(&mut entries);
        for count in 0..=5 {
            let anchored = at(&original, count);
            assert_eq!(check(&original, &anchored), Ok(head(&original)));
            // A mismatch at the anchor can come before the broken link it causes.
            let expected = match expected {
                AuditError::BrokenLink { sequence: 3 } if count == 3 => {
                    AuditError::Rewritten { sequence: 2 }
                }
                _ => expected.clone(),
            };
            assert_eq!(
                check(&entries, &anchored),
                Err(expected),
                "case {number}, anchor {count}"
            );
        }
    }
}

#[test]
fn a_removed_tail_is_truncation_only_below_the_anchor() {
    let entries = chain(5);
    let anchored = at(&entries, 4);
    assert_eq!(check(&entries, &anchored), Ok(head(&entries)));
    assert_eq!(check(&entries[..4], &anchored), Ok(anchored));
    for found in 0..4 {
        assert_eq!(
            check(&entries[..found], &anchored),
            Err(AuditError::Truncated {
                sequence: found as u64,
                anchored: 4
            })
        );
    }
}

#[test]
fn a_head_longer_than_the_log_is_truncation() {
    let entries = chain(3);
    assert_eq!(check(&entries, &head(&entries)), Ok(head(&entries)));
    for count in [4, u64::MAX] {
        for hash in [head(&entries).hash, ZERO] {
            assert_eq!(
                check(&entries, &Head { count, hash }),
                Err(AuditError::Truncated {
                    sequence: 3,
                    anchored: count
                })
            );
        }
    }
}

#[test]
fn a_hash_that_is_wrong_for_its_position_is_rejected() {
    let entries = chain(5);
    let anchored = at(&entries, 3);
    assert_eq!(check(&entries, &anchored), Ok(head(&entries)));
    let rewritten = Err(AuditError::Rewritten { sequence: 2 });
    for byte in [0, 31] {
        let mut wrong = anchored;
        wrong.hash[byte] ^= 1;
        assert_eq!(check(&entries, &wrong), rewritten);
    }
    // The hashes of the log's own entries, at other positions, and the empty log's.
    for hash in [at(&entries, 2).hash, at(&entries, 4).hash, ZERO] {
        assert_eq!(check(&entries, &Head { count: 3, hash }), rewritten);
    }
}

#[test]
fn a_rewritten_history_does_not_match_an_older_head() {
    let original = chain(5);
    let anchored = at(&original, 3);
    let mut entries = original.clone();
    entries[1].action.push('x');
    relink(&mut entries, 1);
    let own = head(&entries);
    assert_eq!(verify(&entries, &own), Ok(()));
    assert_eq!(check(&original, &anchored), Ok(head(&original)));
    assert_eq!(
        check(&entries, &anchored),
        Err(AuditError::Rewritten { sequence: 2 })
    );
}

#[test]
fn a_log_cut_back_and_extended_does_not_match() {
    let original = chain(10);
    let anchored = at(&original, 8);
    let mut entries = original[..5].to_vec();
    let mut extension = chain(12).split_off(5);
    for entry in &mut extension {
        entry.action.push('x');
    }
    entries.append(&mut extension);
    relink(&mut entries, 5);
    assert_eq!(verify(&entries, &head(&entries)), Ok(()));
    assert_eq!(check(&entries, &at(&original, 5)), Ok(head(&entries)));
    assert_eq!(
        check(&entries, &anchored),
        Err(AuditError::Rewritten { sequence: 7 })
    );
}

#[test]
fn an_anchor_at_every_length_is_compared() {
    let entries = chain(5);
    for count in 1..=entries.len() {
        let anchored = at(&entries, count);
        assert_eq!(check(&entries, &anchored), Ok(head(&entries)));
        for byte in [0, 31] {
            let mut wrong = anchored;
            wrong.hash[byte] ^= 1;
            assert_eq!(
                check(&entries, &wrong),
                Err(AuditError::Rewritten {
                    sequence: count as u64 - 1
                })
            );
        }
        assert_eq!(
            check(&entries[..count - 1], &anchored),
            Err(AuditError::Truncated {
                sequence: count as u64 - 1,
                anchored: count as u64
            })
        );
    }
}

#[test]
fn a_head_of_no_entries_is_not_an_anchor() {
    for hash in [ZERO, [1; 32]] {
        let empty = Head { count: 0, hash };
        assert_eq!(Anchor::new(empty), Err(AuditError::EmptyAnchor));
    }
    assert_eq!(
        Anchor::new(Head::of(None).unwrap()),
        Err(AuditError::EmptyAnchor)
    );
}

#[test]
fn several_heads_are_checked_in_one_pass() {
    let entries = chain(15);
    let [three, seven, twelve] = [3, 7, 12].map(|count| at(&entries, count));
    let all = [EMPTY, three, three, seven, twelve].map(anchor);
    assert_eq!(verify_from_all(&entries, &all), Ok(head(&entries)));
    let verifier = Verifier::with_anchors(&all).unwrap();
    assert_eq!(stream(verifier, &entries), Ok(head(&entries)));

    // Each anchor counts, wherever it stands, the ones before it notwithstanding.
    for (position, sequence) in [(0, 2), (1, 6), (2, 11)] {
        let mut anchored = [three, seven, twelve];
        anchored[position].hash[0] ^= 1;
        assert_eq!(
            verify_from_all(&entries, &anchored.map(anchor)),
            Err(AuditError::Rewritten { sequence })
        );
    }
    assert_eq!(
        verify_from_all(&entries[..11], &[three, seven, twelve].map(anchor)),
        Err(AuditError::Truncated {
            sequence: 11,
            anchored: 12
        })
    );
    assert_eq!(
        verify_from_all(&entries[..5], &[three, seven, twelve].map(anchor)),
        Err(AuditError::Truncated {
            sequence: 5,
            anchored: 7
        })
    );
}

#[test]
fn a_bad_list_of_heads_is_rejected() {
    let entries = chain(5);
    let [two, four] = [2, 4].map(|count| at(&entries, count));
    for good in [vec![two, four], vec![EMPTY, two, four]] {
        let good: Vec<Anchor> = good.into_iter().map(anchor).collect();
        assert_eq!(verify_from_all(&entries, &good), Ok(head(&entries)));
    }
    let out_of_order = |count, after| AuditError::AnchorOutOfOrder { count, after };
    let other = Head {
        hash: [7; 32],
        ..two
    };
    for (anchored, expected) in [
        (vec![], AuditError::NoAnchor),
        (vec![four, two], out_of_order(2, 4)),
        (vec![two, EMPTY], out_of_order(0, 2)),
        (vec![two, four, two], out_of_order(2, 4)),
        (
            vec![two, other],
            AuditError::ConflictingAnchors { count: 2 },
        ),
        (
            vec![other, two],
            AuditError::ConflictingAnchors { count: 2 },
        ),
        (vec![EMPTY, EMPTY], out_of_order(0, 0)),
        (vec![EMPTY, two, EMPTY], out_of_order(0, 2)),
    ] {
        let anchored: Vec<Anchor> = anchored.into_iter().map(anchor).collect();
        assert_eq!(verify_from_all(&entries, &anchored), Err(expected.clone()));
        assert_eq!(Verifier::with_anchors(&anchored).err(), Some(expected));
    }
}

#[test]
fn a_verifier_that_has_failed_stays_failed() {
    let entries = chain(3);
    let anchored = at(&entries, 2);
    let mut verifier = Verifier::new(&anchor(anchored)).unwrap();
    verifier.push(&entries[0]).unwrap();
    let refused = Err(wrong(1, 2));
    assert_eq!(verifier.push(&entries[2]), refused);
    // The entry that belongs here does not repair it.
    assert_eq!(verifier.push(&entries[1]), refused);
    assert_eq!(verifier.finish(), Err(wrong(1, 2)));
}
