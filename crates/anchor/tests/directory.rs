//! The directory of heads, without a database.

mod scratch;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use geekofio_anchor::{AnchorStore, Directory, StorageError};
use geekofio_audit::Head;
use scratch::Scratch;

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
    assert_eq!(store.list().await.unwrap(), []);
    let heads = [head(9, 1), head(10, 2), head(100, 3), head(u64::MAX, 4)];
    for added in [2, 0, 3, 1] {
        store.add(&heads[added]).await.unwrap();
    }
    assert_eq!(store.list().await.unwrap(), heads);
    assert_eq!(
        scratch.names(),
        [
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
        let refused = store.add(&head(9, 1)).await;
        assert!(
            matches!(refused, Err(StorageError::Conflict { .. })),
            "{content:?}: {refused:?}"
        );
        assert_eq!(scratch.read(NINE), content.as_bytes());
        assert_eq!(scratch.names(), [NINE]);
    }
    // The same head again is no change.
    scratch.write(NINE, &head(9, 1).to_line());
    store.add(&head(9, 1)).await.unwrap();
    assert_eq!(store.list().await.unwrap(), [head(9, 1)]);
    assert_eq!(scratch.names(), [NINE]);
}

#[tokio::test]
async fn one_bad_file_fails_the_whole_list() {
    let scratch = Scratch::new();
    let store = Directory::new(scratch.path());
    store.add(&head(9, 1)).await.unwrap();
    store.add(&head(10, 2)).await.unwrap();
    let good = head(10, 2).to_line();
    let sound = [head(9, 1), head(10, 2)];

    for content in ["", "junk\n", &good[..good.len() - 1], &good[..40]] {
        scratch.write(TEN, content);
        let refused = store.list().await;
        assert!(
            matches!(refused, Err(StorageError::Content { .. })),
            "{content:?}: {refused:?}"
        );
        scratch.write(TEN, &good);
        assert_eq!(store.list().await.unwrap(), sound);
    }
    fs::write(scratch.path().join(TEN), [0xff, 0xfe]).unwrap();
    let refused = store.list().await;
    assert!(
        matches!(refused, Err(StorageError::Io { .. })),
        "{refused:?}"
    );
    scratch.write(TEN, &good);

    // The count inside disagrees with the name.
    scratch.write(TEN, &head(11, 2).to_line());
    let refused = store.list().await;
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
        ".pending-1-0",
        "notes.txt",
    ] {
        // A copy under another name, then the file renamed to it.
        scratch.write(other, &good);
        let refused = store.list().await;
        assert!(
            matches!(refused, Err(StorageError::Misnamed { count: 10, .. })),
            "{other}: {refused:?}"
        );
        fs::remove_file(scratch.path().join(TEN)).unwrap();
        let refused = store.list().await;
        assert!(
            matches!(refused, Err(StorageError::Misnamed { .. })),
            "{other}: {refused:?}"
        );
        fs::rename(scratch.path().join(other), scratch.path().join(TEN)).unwrap();
        assert_eq!(store.list().await.unwrap(), sound);
    }
}

#[tokio::test]
async fn only_regular_files_are_read() {
    let scratch = Scratch::new();
    let elsewhere = Scratch::new();
    let store = Directory::new(scratch.path());
    store.add(&head(9, 1)).await.unwrap();
    elsewhere.write(TEN, &head(10, 2).to_line());

    symlink(elsewhere.path().join(TEN), scratch.path().join(TEN)).unwrap();
    let refused = store.list().await;
    assert!(
        matches!(refused, Err(StorageError::NotAFile { .. })),
        "{refused:?}"
    );
    fs::remove_file(scratch.path().join(TEN)).unwrap();

    fs::create_dir(scratch.path().join(TEN)).unwrap();
    let refused = store.list().await;
    assert!(
        matches!(refused, Err(StorageError::NotAFile { .. })),
        "{refused:?}"
    );
    fs::remove_dir(scratch.path().join(TEN)).unwrap();
    assert_eq!(store.list().await.unwrap(), [head(9, 1)]);
}

#[tokio::test]
async fn a_directory_that_cannot_be_read_is_not_an_empty_one() {
    let scratch = Scratch::new();
    let store = Directory::new(scratch.path());
    store.add(&head(9, 1)).await.unwrap();
    scratch.write("file", "");

    for path in [scratch.path().join("missing"), scratch.path().join("file")] {
        let broken = Directory::new(&path);
        let refused = broken.list().await;
        assert!(
            matches!(refused, Err(StorageError::Io { .. })),
            "{refused:?}"
        );
        let refused = broken.add(&head(9, 1)).await;
        assert!(
            matches!(refused, Err(StorageError::Io { .. })),
            "{refused:?}"
        );
    }
    assert!(!scratch.path().join("missing").exists());
    fs::remove_file(scratch.path().join("file")).unwrap();

    for locked in [scratch.path().to_owned(), scratch.path().join(NINE)] {
        let mode = fs::metadata(&locked).unwrap().permissions();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let refused = store.list().await;
        fs::set_permissions(&locked, mode).unwrap();
        assert!(
            matches!(refused, Err(StorageError::Io { .. })),
            "{locked:?}: {refused:?}"
        );
    }
    assert_eq!(store.list().await.unwrap(), [head(9, 1)]);
}
