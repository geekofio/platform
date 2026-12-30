mod common;

use std::collections::BTreeSet;

use common::{chain, head};
use geekofio_audit::{AuditError, ContextValue, Entry, Head, Outcome, ReasonCode, verify};

const LENGTH: usize = 3;

/// Applies `alter` to each entry in turn, with and without the hash recomputed.
fn each_position(
    base: impl Fn() -> Vec<Entry>,
    alter: impl Fn(&mut Entry),
    stale: impl Fn(u64) -> AuditError,
    rehashed: impl Fn(u64) -> AuditError,
) {
    for position in 0..LENGTH {
        let original = base();
        let kept = head(&original);
        assert_eq!(verify(&original, &kept), Ok(()));

        let mut entries = original.clone();
        alter(&mut entries[position]);
        assert_ne!(entries[position], original[position], "nothing was altered");
        assert_eq!(verify(&entries, &kept), Err(stale(position as u64)));

        entries[position].hash = entries[position].computed_hash();
        assert_eq!(verify(&entries, &kept), Err(rehashed(position as u64)));
    }
}

fn altered(sequence: u64) -> AuditError {
    AuditError::AlteredEntry { sequence }
}

/// A rehashed entry is caught by the next entry's link, or by the head if it is last.
fn caught_downstream(position: u64) -> AuditError {
    if position + 1 < LENGTH as u64 {
        AuditError::BrokenLink {
            sequence: position + 1,
        }
    } else {
        AuditError::HeadMismatch { sequence: position }
    }
}

fn content(alter: impl Fn(&mut Entry)) {
    each_position(|| chain(3), alter, altered, caught_downstream);
}

#[test]
fn an_altered_sequence_is_rejected() {
    for offset in [1, u64::MAX] {
        for position in 0..LENGTH {
            let mut entries = chain(3);
            let kept = head(&entries);
            assert_eq!(verify(&entries, &kept), Ok(()));
            let sequence = position as u64;
            let found = sequence.wrapping_add(offset);
            entries[position].sequence = found;
            let expected = Err(AuditError::WrongSequence { sequence, found });
            assert_eq!(verify(&entries, &kept), expected);
            entries[position].hash = entries[position].computed_hash();
            assert_eq!(verify(&entries, &kept), expected);
        }
    }
}

#[test]
fn an_altered_time_is_rejected() {
    content(|entry| entry.time_micros += 1);
}

#[test]
fn an_altered_chain_is_rejected() {
    content(|entry| entry.chain[0] = r#"Agent::"other""#.to_owned());
    content(|entry| entry.chain.reverse());
    content(|entry| {
        entry.chain.pop();
    });
}

#[test]
fn an_altered_action_is_rejected() {
    content(|entry| entry.action = r#"Action::"merge""#.to_owned());
}

#[test]
fn an_altered_resource_is_rejected() {
    content(|entry| entry.resource = r#"Repo::"octo-org/other""#.to_owned());
}

#[test]
fn an_altered_context_is_rejected() {
    content(|entry| {
        entry
            .context
            .insert("size".to_owned(), ContextValue::Long(2));
    });
    content(|entry| entry.context.clear());
    content(|entry| {
        entry
            .context
            .insert("more".to_owned(), ContextValue::Set(BTreeSet::new()));
    });
}

#[test]
fn an_altered_outcome_is_rejected() {
    content(|entry| entry.outcome = Outcome::NeedsApproval);
}

#[test]
fn an_altered_reason_or_detail_is_rejected() {
    let denied = || {
        let mut entries: Vec<Entry> = Vec::new();
        for mut entry in chain(3) {
            entry.outcome = Outcome::Deny {
                reason: ReasonCode::MissingEntity,
                detail: "a".to_owned(),
            };
            entry.previous_hash = entries.last().map_or([0; 32], |previous| previous.hash);
            entry.hash = entry.computed_hash();
            entries.push(entry);
        }
        entries
    };
    for (reason, detail) in [
        (ReasonCode::NotPermitted, "a"),
        (ReasonCode::MissingEntity, "b"),
    ] {
        each_position(
            denied,
            |entry| {
                entry.outcome = Outcome::Deny {
                    reason,
                    detail: detail.to_owned(),
                };
            },
            altered,
            caught_downstream,
        );
    }
}

/// One entry of each outcome, linked.
fn mixed() -> Vec<Entry> {
    let words = || (ReasonCode::EffectUnknown, "a".to_owned());
    let (reason, detail) = words();
    let denied = Outcome::Deny { reason, detail };
    let (reason, detail) = words();
    let failed = Outcome::Failed { reason, detail };
    let mut entries: Vec<Entry> = Vec::new();
    for outcome in [
        Outcome::Allow,
        Outcome::Done,
        failed,
        Outcome::NeedsApproval,
        denied,
    ] {
        let mut entry = chain(1).remove(0);
        entry.sequence = entries.len() as u64;
        entry.previous_hash = entries.last().map_or([0; 32], |previous| previous.hash);
        entry.outcome = outcome;
        entry.hash = entry.computed_hash();
        entries.push(entry);
    }
    entries
}

#[test]
fn a_log_of_every_outcome_verifies() {
    let entries = mixed();
    assert_eq!(verify(&entries, &head(&entries)), Ok(()));
}

#[test]
fn an_altered_done_or_failed_entry_is_rejected() {
    let failed = |reason, detail: &str| Outcome::Failed {
        reason,
        detail: detail.to_owned(),
    };
    for (position, outcome) in [
        (1, Outcome::Allow),
        (1, failed(ReasonCode::EffectFailed, "a")),
        (2, Outcome::Done),
        (2, failed(ReasonCode::EffectFailed, "a")),
        (2, failed(ReasonCode::EffectUnknown, "b")),
        (
            2,
            Outcome::Deny {
                reason: ReasonCode::EffectUnknown,
                detail: "a".to_owned(),
            },
        ),
    ] {
        let mut entries = mixed();
        let kept = head(&entries);
        assert_ne!(entries[position].outcome, outcome, "nothing was altered");
        entries[position].outcome = outcome;
        let sequence = position as u64;
        assert_eq!(verify(&entries, &kept), Err(altered(sequence)));
        entries[position].hash = entries[position].computed_hash();
        let broken = AuditError::BrokenLink {
            sequence: sequence + 1,
        };
        assert_eq!(verify(&entries, &kept), Err(broken));
    }
}

#[test]
fn an_altered_previous_hash_is_rejected() {
    let broken = |sequence| AuditError::BrokenLink { sequence };
    for byte in [0, 31] {
        each_position(
            || chain(3),
            |entry| entry.previous_hash[byte] ^= 1,
            broken,
            broken,
        );
    }
}

#[test]
fn an_altered_hash_is_rejected() {
    for byte in [0, 31] {
        for position in 0..LENGTH {
            let mut entries = chain(3);
            let kept = head(&entries);
            assert_eq!(verify(&entries, &kept), Ok(()));
            entries[position].hash[byte] ^= 1;
            assert_eq!(verify(&entries, &kept), Err(altered(position as u64)));
        }
    }
}

/// Checks that the chain verifies, alters it, and checks that it then fails.
fn rejects(alter: impl Fn(&mut Vec<Entry>), expected: AuditError) {
    let mut entries = chain(4);
    let kept = head(&entries);
    assert_eq!(verify(&entries, &kept), Ok(()));
    alter(&mut entries);
    assert_eq!(verify(&entries, &kept), Err(expected));
}

fn wrong(sequence: u64, found: u64) -> AuditError {
    AuditError::WrongSequence { sequence, found }
}

fn count(sequence: u64, found: u64) -> AuditError {
    AuditError::CountMismatch {
        sequence,
        expected: 4,
        found,
    }
}

#[test]
fn a_removed_entry_is_rejected() {
    rejects(
        |entries| {
            entries.remove(0);
        },
        wrong(0, 1),
    );
    rejects(
        |entries| {
            entries.remove(1);
        },
        wrong(1, 2),
    );
    rejects(
        |entries| {
            entries.pop();
        },
        count(3, 3),
    );
    rejects(|entries| entries.clear(), count(0, 0));
}

#[test]
fn a_reordered_pair_is_rejected() {
    rejects(|entries| entries.swap(1, 2), wrong(1, 2));
}

#[test]
fn a_duplicated_entry_is_rejected() {
    rejects(|entries| entries.insert(2, entries[1].clone()), wrong(2, 1));
    rejects(|entries| entries.push(entries[3].clone()), wrong(4, 3));
}

#[test]
fn an_inserted_entry_is_rejected() {
    let forged = |previous: &Entry| {
        let mut entry = previous.clone();
        entry.sequence += 1;
        entry.previous_hash = previous.hash;
        entry.action = r#"Action::"merge""#.to_owned();
        entry.hash = entry.computed_hash();
        entry
    };
    rejects(
        |entries| entries.insert(2, forged(&entries[1])),
        wrong(3, 2),
    );
    rejects(|entries| entries.push(forged(&entries[3])), count(4, 5));
}

/// Numbers and links a chain afresh, as a writer who rewrites the whole log would.
fn relink(entries: &mut [Entry], first_sequence: u64, mut previous_hash: [u8; 32]) {
    for (sequence, entry) in (first_sequence..).zip(entries) {
        entry.sequence = sequence;
        entry.previous_hash = previous_hash;
        entry.hash = entry.computed_hash();
        previous_hash = entry.hash;
    }
}

#[test]
fn a_consistent_chain_with_a_wrong_start_is_rejected() {
    for (first_sequence, previous_hash, expected) in [
        (1, [0; 32], wrong(0, 1)),
        (0, [1; 32], AuditError::BrokenLink { sequence: 0 }),
    ] {
        let mut entries = chain(3);
        assert_eq!(verify(&entries, &head(&entries)), Ok(()));
        relink(&mut entries, first_sequence, previous_hash);
        let kept = Head {
            count: 3,
            hash: entries[2].hash,
        };
        assert_eq!(verify(&entries, &kept), Err(expected));
    }
}

#[test]
fn a_rewritten_log_does_not_match_the_head() {
    let mut entries = chain(3);
    let kept = head(&entries);
    assert_eq!(verify(&entries, &kept), Ok(()));
    entries[0].action = r#"Action::"merge""#.to_owned();
    relink(&mut entries, 0, [0; 32]);
    assert_eq!(verify(&entries, &head(&entries)), Ok(()));
    assert_eq!(
        verify(&entries, &kept),
        Err(AuditError::HeadMismatch { sequence: 2 })
    );
}

#[test]
fn a_head_with_the_wrong_count_is_rejected() {
    let entries = chain(3);
    let kept = head(&entries);
    assert_eq!(verify(&entries, &kept), Ok(()));
    for (expected, sequence) in [(0, 0), (2, 2), (4, 3), (u64::MAX, 3)] {
        let wrong_head = Head {
            count: expected,
            ..kept
        };
        assert_eq!(
            verify(&entries, &wrong_head),
            Err(AuditError::CountMismatch {
                sequence,
                expected,
                found: 3
            })
        );
    }
}

#[test]
fn a_head_with_the_wrong_hash_is_rejected() {
    let entries = chain(3);
    let kept = head(&entries);
    assert_eq!(verify(&entries, &kept), Ok(()));
    for byte in [0, 31] {
        let mut wrong_head = kept;
        wrong_head.hash[byte] ^= 1;
        assert_eq!(
            verify(&entries, &wrong_head),
            Err(AuditError::HeadMismatch { sequence: 2 })
        );
    }
}

#[test]
fn an_empty_log_needs_the_empty_head() {
    let empty = Head::of(None).unwrap();
    assert_eq!(
        empty,
        Head {
            count: 0,
            hash: [0; 32]
        }
    );
    assert_eq!(verify(&[], &empty), Ok(()));
    let counted = Head { count: 1, ..empty };
    assert_eq!(
        verify(&[], &counted),
        Err(AuditError::CountMismatch {
            sequence: 0,
            expected: 1,
            found: 0
        })
    );
    let hashed = Head {
        hash: [1; 32],
        ..empty
    };
    assert_eq!(
        verify(&[], &hashed),
        Err(AuditError::HeadMismatch { sequence: 0 })
    );
}

#[test]
fn the_head_follows_the_last_entry() {
    let mut entries = chain(3);
    assert_eq!(
        head(&entries),
        Head {
            count: 3,
            hash: entries[2].hash
        }
    );
    entries[2].sequence = u64::MAX;
    assert_eq!(
        Head::of(entries.last()),
        Err(AuditError::SequenceOverflow { sequence: u64::MAX })
    );
}
