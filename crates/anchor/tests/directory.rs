//! The directory of heads, without a database.

mod scratch;
mod store;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use geekofio_anchor::{AnchorStore, Directory, StorageError};
use geekofio_audit::Head;
use scratch::Scratch;
use store::{add, list};

const NINE: &str = "00000000000000000009.head";
const TEN: &str = "00000000000000000010.head";

fn head(count: u64, byte: u8) -> Head {
    Head {
        count,
        hash: [byte; 32],
    }
}

#[tokio::test]
async fn heads_are_named_by_count_and_listed_oldest_first() {
    let scratch = Scratch::new();
    let store = Directory::new(scratch.path());
    assert_eq!(list(&store).await.unwrap(), []);
    let heads = [head(9, 1), head(10, 2), head(100, 3), head(u64::MAX, 4)];
    for added in [2, 0, 3, 1] {
        add(&store, &heads[added]).await.unwrap();
    }
    assert_eq!(list(&store).await.unwrap(), heads);
    assert_eq!(
        scratch.names(),
        [
            ".lock",
            NINE,
            TEN,
            "00000000000000000100.head",
            "18446744073709551615.head"
        ]
    );
    assert_eq!(scratch.read(NINE), heads[0].to_line().into_bytes());
}

#[tokio::test]
async fn a_stored_head_is_never_replaced() {
    let scratch = Scratch::new();
    let store = Directory::new(scratch.path());
    let other = head(9, 2).to_line();
    for content in [other.as_str(), "", "junk"] {
        scratch.write(NINE, content);
        let refused = add(&store, &head(9, 1)).await;
        assert!(
            matches!(refused, Err(StorageError::Conflict { .. })),
            "{content:?}: {refused:?}"
        );
        assert_eq!(scratch.read(NINE), content.as_bytes());
        assert_eq!(scratch.names(), [".lock", NINE]);
    }
    // The same head again is no change.
    scratch.write(NINE, &head(9, 1).to_line());
    add(&store, &head(9, 1)).await.unwrap();
    assert_eq!(list(&store).await.unwrap(), [head(9, 1)]);
    assert_eq!(scratch.names(), [".lock", NINE]);
}

#[tokio::test]
async fn one_bad_file_fails_the_whole_list() {
    let scratch = Scratch::new();
    let store = Directory::new(scratch.path());
    add(&store, &head(9, 1)).await.unwrap();
    add(&store, &head(10, 2)).await.unwrap();
    let good = head(10, 2).to_line();
    let sound = [head(9, 1), head(10, 2)];

    for content in ["", "junk\n", &good[..good.len() - 1], &good[..40]] {
        scratch.write(TEN, content);
        let refused = list(&store).await;
        assert!(
            matches!(refused, Err(StorageError::Content { .. })),
            "{content:?}: {refused:?}"
        );
        scratch.write(TEN, &good);
        assert_eq!(list(&store).await.unwrap(), sound);
    }
    fs::write(scratch.path().join(TEN), [0xff, 0xfe]).unwrap();
    let refused = list(&store).await;
    assert!(
        matches!(refused, Err(StorageError::Io { .. })),
        "{refused:?}"
    );
    scratch.write(TEN, &good);

    // The count inside disagrees with the name.
    scratch.write(TEN, &head(11, 2).to_line());
    let refused = list(&store).await;
    assert!(
        matches!(refused, Err(StorageError::Misnamed { count: 11, .. })),
        "{refused:?}"
    );
    scratch.write(TEN, &good);

    for other in [
        "00000000000000000011.head",
        "10.head",
        "000000000000000000010.head",
        "00000000000000000010.head.bak",
        ".00000000000000000010.head",
        ".lock.bak",
        "notes.txt",
    ] {
        // A copy under another name, then the file renamed to it.
        scratch.write(other, &good);
        let refused = list(&store).await;
        assert!(
            matches!(refused, Err(StorageError::Misnamed { count: 10, .. })),
            "{other}: {refused:?}"
        );
        fs::remove_file(scratch.path().join(TEN)).unwrap();
        let refused = list(&store).await;
        assert!(
            matches!(refused, Err(StorageError::Misnamed { .. })),
            "{other}: {refused:?}"
        );
        fs::rename(scratch.path().join(other), scratch.path().join(TEN)).unwrap();
        assert_eq!(list(&store).await.unwrap(), sound);
    }
}

#[tokio::test]
async fn only_regular_files_are_read() {
    let scratch = Scratch::new();
    let elsewhere = Scratch::new();
    let store = Directory::new(scratch.path());
    add(&store, &head(9, 1)).await.unwrap();
    elsewhere.write(TEN, &head(10, 2).to_line());

    symlink(elsewhere.path().join(TEN), scratch.path().join(TEN)).unwrap();
    let refused = list(&store).await;
    assert!(
        matches!(refused, Err(StorageError::NotAFile { .. })),
        "{refused:?}"
    );
    fs::remove_file(scratch.path().join(TEN)).unwrap();

    fs::create_dir(scratch.path().join(TEN)).unwrap();
    let refused = list(&store).await;
    assert!(
        matches!(refused, Err(StorageError::NotAFile { .. })),
        "{refused:?}"
    );
    fs::remove_dir(scratch.path().join(TEN)).unwrap();

    // Recovery must not read through a link either.
    let pending = scratch.path().join(".pending-1-5");
    symlink(elsewhere.path().join(TEN), &pending).unwrap();
    let refused = list(&store).await;
    assert!(
        matches!(refused, Err(StorageError::NotAFile { .. })),
        "{refused:?}"
    );
    assert_eq!(scratch.names(), [".lock", ".pending-1-5", NINE]);
    fs::remove_file(pending).unwrap();
    assert_eq!(list(&store).await.unwrap(), [head(9, 1)]);
}

#[tokio::test]
async fn a_directory_that_cannot_be_read_is_not_an_empty_one() {
    let scratch = Scratch::new();
    let store = Directory::new(scratch.path());
    add(&store, &head(9, 1)).await.unwrap();
    scratch.write("file", "");

    for path in [scratch.path().join("missing"), scratch.path().join("file")] {
        let broken = Directory::new(&path);
        let refused = list(&broken).await;
        assert!(
            matches!(refused, Err(StorageError::Io { .. })),
            "{refused:?}"
        );
        let refused = add(&broken, &head(9, 1)).await;
        assert!(
            matches!(refused, Err(StorageError::Io { .. })),
            "{refused:?}"
        );
    }
    assert!(!scratch.path().join("missing").exists());
    fs::remove_file(scratch.path().join("file")).unwrap();

    for locked in [scratch.path().to_owned(), scratch.path().join(NINE)] {
        // Locked first, so that it is the listing that meets the mode.
        let held = store.lock().await.unwrap();
        let mode = fs::metadata(&locked).unwrap().permissions();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads whatever the mode says.
        let ignored = fs::File::open(&locked).is_ok();
        let refused = store.list(&held).await;
        fs::set_permissions(&locked, mode).unwrap();
        if ignored {
            eprintln!("skipped: file modes do not stop this user, as when run by root");
            continue;
        }
        assert!(
            matches!(refused, Err(StorageError::Io { .. })),
            "{locked:?}: {refused:?}"
        );
    }
    assert_eq!(list(&store).await.unwrap(), [head(9, 1)]);
}

#[tokio::test]
async fn one_run_holds_the_directory_at_a_time() {
    let scratch = Scratch::new();
    let store = Directory::new(scratch.path());
    let held = store.lock().await.unwrap();
    let other = Directory::new(scratch.path());
    let refused = other.lock().await;
    assert!(
        matches!(refused, Err(StorageError::Busy { .. })),
        "{refused:?}"
    );
    drop(held);
    other.lock().await.unwrap();
}

#[tokio::test]
async fn a_head_renamed_to_the_lock_is_not_passed_over() {
    let scratch = Scratch::new();
    let store = Directory::new(scratch.path());
    scratch.write(".lock", &head(9, 1).to_line());
    let refused = list(&store).await;
    assert!(
        matches!(refused, Err(StorageError::Misnamed { count: 9, .. })),
        "{refused:?}"
    );
    // Taking the lock did not empty it.
    assert_eq!(scratch.read(".lock"), head(9, 1).to_line().into_bytes());
    scratch.write(".lock", "");
    assert_eq!(list(&store).await.unwrap(), []);
}

#[tokio::test]
async fn what_a_dead_run_left_is_dealt_with_by_the_next() {
    let scratch = Scratch::new();
    let store = Directory::new(scratch.path());
    add(&store, &head(9, 1)).await.unwrap();
    let path = |name: &str| scratch.path().join(name);

    // Died between the link and the removal.
    fs::hard_link(path(NINE), path(".pending-1-0")).unwrap();
    // Died while writing.
    scratch.write(".pending-1-1", "geekofio-audit-head v1 1");
    fs::write(path(".pending-1-2"), [0xff]).unwrap();
    scratch.write(".pending-1-3", "");
    let held = store.lock().await.unwrap();
    assert_eq!(store.recovered(&held), []);
    assert_eq!(store.list(&held).await.unwrap(), [head(9, 1)]);
    drop(held);
    assert_eq!(scratch.names(), [".lock", NINE]);
    assert_eq!(scratch.read(NINE), head(9, 1).to_line().into_bytes());

    // Died before the link.
    scratch.write(".pending-1-4", &head(10, 2).to_line());
    let held = store.lock().await.unwrap();
    assert_eq!(store.recovered(&held), [head(10, 2)]);
    assert_eq!(store.list(&held).await.unwrap(), [head(9, 1), head(10, 2)]);
    assert_eq!(scratch.names(), [".lock", NINE, TEN]);
}

#[tokio::test]
async fn a_leftover_that_disagrees_with_a_stored_head_stays() {
    let scratch = Scratch::new();
    let store = Directory::new(scratch.path());
    add(&store, &head(9, 1)).await.unwrap();
    scratch.write(".pending-1-0", &head(9, 2).to_line());

    let refused = list(&store).await.unwrap_err();
    assert!(refused.to_string().contains(".pending-1-0"), "{refused}");
    let StorageError::Leftover {
        pending,
        recovered,
        source,
    } = refused
    else {
        panic!("{refused:?}");
    };
    assert_eq!(pending, scratch.path().join(".pending-1-0"));
    assert_eq!(recovered, []);
    assert!(matches!(*source, StorageError::Conflict { .. }), "{source}");
    assert_eq!(scratch.names(), [".lock", ".pending-1-0", NINE]);
    assert_eq!(scratch.read(NINE), head(9, 1).to_line().into_bytes());

    // A leftover recovered before the failing one is still named.
    scratch.write(".pending-1-1", &head(10, 3).to_line());
    let refused = list(&store).await.unwrap_err();
    let StorageError::Leftover { recovered, .. } = refused else {
        panic!("{refused:?}");
    };
    let stored = scratch.names().contains(&TEN.to_owned());
    assert_eq!(recovered.contains(&head(10, 3)), stored);
}

#[tokio::test]
async fn a_file_the_writer_would_not_name_is_left_and_refused() {
    let scratch = Scratch::new();
    let store = Directory::new(scratch.path());
    add(&store, &head(9, 1)).await.unwrap();
    for stray in [".pending-notes", ".pending-x", ".pending-1-0.bak"] {
        for content in ["junk".to_owned(), head(10, 2).to_line()] {
            scratch.write(stray, &content);
            let refused = list(&store).await;
            assert!(
                matches!(
                    refused,
                    Err(StorageError::Content { .. } | StorageError::Misnamed { .. })
                ),
                "{stray}: {refused:?}"
            );
            assert_eq!(scratch.read(stray), content.as_bytes());
            assert_eq!(scratch.names(), [".lock", stray, NINE]);
            fs::remove_file(scratch.path().join(stray)).unwrap();
        }
    }
    assert_eq!(list(&store).await.unwrap(), [head(9, 1)]);
}

#[tokio::test]
async fn a_lock_on_another_directory_is_refused() {
    let scratch = Scratch::new();
    let elsewhere = Scratch::new();
    let store = Directory::new(scratch.path());
    let held = Directory::new(elsewhere.path()).lock().await.unwrap();

    let refused = store.list(&held).await;
    assert!(
        matches!(refused, Err(StorageError::ForeignLock { .. })),
        "{refused:?}"
    );
    let refused = store.add(&held, &head(9, 1)).await;
    assert!(
        matches!(refused, Err(StorageError::ForeignLock { .. })),
        "{refused:?}"
    );
    assert_eq!(scratch.names(), [""; 0]);
    drop(held);

    let held = store.lock().await.unwrap();
    store.add(&held, &head(9, 1)).await.unwrap();
    assert_eq!(store.list(&held).await.unwrap(), [head(9, 1)]);
}

#[tokio::test]
async fn a_new_file_is_never_written_over_an_old_one() {
    let scratch = Scratch::new();
    let store = Directory::new(scratch.path());
    add(&store, &head(9, 1)).await.unwrap();
    let held = store.lock().await.unwrap();
    // Every name the next write might take, each another link to the stored head.
    for number in 0..512 {
        let name = format!(".pending-{}-{number}", std::process::id());
        fs::hard_link(scratch.path().join(NINE), scratch.path().join(name)).unwrap();
    }

    let refused = store.add(&held, &head(10, 2)).await;
    assert!(
        matches!(refused, Err(StorageError::Io { .. })),
        "{refused:?}"
    );
    assert_eq!(scratch.read(NINE), head(9, 1).to_line().into_bytes());
}
