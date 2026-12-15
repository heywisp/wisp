use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Instant;

use super::*;
use crate::secrets::keyring::tests::{private_folder, until};
use crate::secrets::keyring::{
    GuardedBackend, KeyringError, KeyringStore, MemoryKeyring, MemoryMode, TERMINAL_DEADLINE,
};
use wisp_protocol::Secret;

const FIRST: &str = "0123456789abcdef/direct";
const SECOND: &str = "oauth/0123456789abcdef0123456789abcdef";
const OLD: &str = "{\"v\":1,\"key\":\"CANARY-old-key\"}";
const NEW: &str = "{\"v\":1,\"key\":\"CANARY-new-key\"}";

type Backend = Box<dyn KeyringBackend>;

fn process(memory: &MemoryKeyring, root: &Path) -> Backend {
    sharing(memory, root, KeyCell::default())
}

fn sharing(memory: &MemoryKeyring, root: &Path, cell: KeyCell) -> Backend {
    memory.sealed_opener(root.to_owned(), cell, TERMINAL_DEADLINE)().unwrap()
}

fn guarded(memory: &MemoryKeyring, root: &Path, held: &Arc<AtomicBool>, reject: bool) -> Backend {
    let inner = GuardedBackend {
        inner: memory.opener()().unwrap(),
        folder: root.to_owned(),
        held: held.clone(),
        reject_delete: reject,
    };
    Box::new(Sealed::new(
        Box::new(inner),
        root.to_owned(),
        KeyCell::default(),
        TERMINAL_DEADLINE,
    ))
}

fn file(root: &Path, account: &str) -> PathBuf {
    root.join(session::sha256_hex(account))
}

fn items(memory: &MemoryKeyring) -> Vec<String> {
    memory.items().into_keys().collect()
}

#[test]
fn the_keychain_holds_one_item_and_each_value_is_a_private_sealed_file() {
    let memory = MemoryKeyring::new();
    let (_dir, root) = private_folder();
    let mut backend = process(&memory, &root);
    backend.set(FIRST, OLD).unwrap();
    backend.set(SECOND, NEW).unwrap();
    assert_eq!(items(&memory), [MASTER]);
    let master: Value = serde_json::from_str(&memory.items()[MASTER]).unwrap();
    assert_eq!(master["v"], 1);
    for (account, text) in [(FIRST, OLD), (SECOND, NEW)] {
        let bytes = std::fs::read(file(&root, account)).unwrap();
        assert_eq!(bytes.len(), NONCE + text.len() + 16);
        assert!(!String::from_utf8_lossy(&bytes).contains("CANARY"));
        assert_eq!(backend.get(account).unwrap(), text);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(file(&root, account))
                .unwrap()
                .permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&root).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o700);
    }
    let names: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names
            .iter()
            .filter(|name| session::valid_sha256(name))
            .count(),
        2
    );
    assert_eq!(names.len(), 3, "{names:?}");
    let too_long = "x".repeat(MAX_RESPONSE);
    assert_eq!(backend.set(FIRST, &too_long), Err(BackendError::TooLong));
    assert_eq!(backend.get(FIRST).unwrap(), OLD);
}

#[test]
fn the_key_is_read_once_and_a_rewrite_never_calls_the_keychain() {
    let memory = MemoryKeyring::new();
    let (_dir, root) = private_folder();
    let cell = KeyCell::default();
    let mut first = sharing(&memory, &root, cell.clone());
    first.set(FIRST, OLD).unwrap();
    assert_eq!(memory.state().calls, 3, "read, create, read back");
    let mut second = sharing(&memory, &root, cell);
    assert_eq!(second.get(FIRST).unwrap(), OLD);
    second.set(FIRST, NEW).unwrap();
    assert_eq!(first.get(FIRST).unwrap(), NEW);
    assert_eq!(memory.state().calls, 3);
    let mut other = process(&memory, &root);
    assert_eq!(other.get(FIRST).unwrap(), NEW);
    assert_eq!(memory.state().calls, 4, "one read of the key");
    other.set(FIRST, OLD).unwrap();
    assert_eq!(other.get(FIRST).unwrap(), OLD);
    assert_eq!(memory.state().calls, 4);
}

#[test]
fn two_processes_that_need_a_key_at_once_create_one_under_the_folder_lock() {
    let memory = MemoryKeyring::new();
    let (_dir, root) = private_folder();
    let held = Arc::new(AtomicBool::new(false));
    let barrier = Barrier::new(2);
    std::thread::scope(|scope| {
        for (account, text) in [(FIRST, OLD), (SECOND, NEW)] {
            let mut backend = guarded(&memory, &root, &held, false);
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                backend.set(account, text).unwrap();
            });
        }
    });
    assert!(
        held.load(Ordering::SeqCst),
        "the key was created under the lock"
    );
    assert_eq!(items(&memory), [MASTER]);
    let mut third = process(&memory, &root);
    assert_eq!(third.get(FIRST).unwrap(), OLD);
    assert_eq!(third.get(SECOND).unwrap(), NEW);
}

#[test]
fn an_old_item_is_sealed_and_checked_before_it_is_deleted() {
    let memory = MemoryKeyring::new();
    let (_dir, root) = private_folder();
    memory.insert(FIRST, OLD);
    let mut backend = process(&memory, &root);
    assert_eq!(backend.get(FIRST).unwrap(), OLD);
    assert_eq!(items(&memory), [MASTER]);
    assert!(file(&root, FIRST).is_file());
    assert_eq!(
        memory.state().calls,
        5,
        "old, key read, create, read back, delete"
    );
    assert_eq!(backend.get(FIRST).unwrap(), OLD);
    let mut other = process(&memory, &root);
    assert_eq!(other.get(FIRST).unwrap(), OLD);
    assert_eq!(memory.state().calls, 6, "only the key");
}

#[test]
fn a_refused_old_item_stays_and_the_next_read_moves_it() {
    let memory = MemoryKeyring::new();
    let (_dir, root) = private_folder();
    memory.insert(FIRST, OLD);
    memory.set_mode(MemoryMode::ReadsFail(BackendError::NoStorageAccess));
    let mut backend = process(&memory, &root);
    assert_eq!(backend.get(FIRST), Err(BackendError::NoStorageAccess));
    assert_eq!(items(&memory), [FIRST]);
    assert!(!file(&root, FIRST).exists());
    memory.set_mode(MemoryMode::Working);
    assert_eq!(backend.get(FIRST).unwrap(), OLD);
    assert_eq!(items(&memory), [MASTER]);
}

#[test]
fn an_old_item_that_wont_delete_is_left_and_never_read_again() {
    let memory = MemoryKeyring::new();
    let (_dir, root) = private_folder();
    memory.insert(FIRST, OLD);
    let mut backend = guarded(&memory, &root, &Arc::default(), true);
    assert_eq!(backend.get(FIRST).unwrap(), OLD);
    assert_eq!(items(&memory), [FIRST, MASTER]);
    memory.insert(FIRST, NEW);
    let calls = memory.state().calls;
    assert_eq!(backend.get(FIRST).unwrap(), OLD);
    backend.set(FIRST, OLD).unwrap();
    assert_eq!(memory.state().calls, calls);
    assert_eq!(memory.items()[FIRST], NEW);
}

#[test]
fn two_processes_moving_one_item_read_the_old_item_once() {
    let memory = MemoryKeyring::new();
    let (_dir, root) = private_folder();
    memory.insert(FIRST, OLD);
    let barrier = Barrier::new(2);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            let mut backend = process(&memory, &root);
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                assert_eq!(backend.get(FIRST).unwrap(), OLD);
            });
        }
    });
    assert_eq!(items(&memory), [MASTER]);
    assert_eq!(
        memory.state().calls,
        6,
        "one old read, one create, one more key read"
    );
}

#[test]
fn a_sealed_file_opens_only_under_its_own_name() {
    let memory = MemoryKeyring::new();
    let (_dir, root) = private_folder();
    let mut backend = process(&memory, &root);
    backend.set(FIRST, OLD).unwrap();
    std::fs::copy(file(&root, FIRST), file(&root, SECOND)).unwrap();
    assert_eq!(backend.get(SECOND), Err(BackendError::NoEntry));
    let mut bytes = std::fs::read(file(&root, FIRST)).unwrap();
    for at in [0, NONCE + 1, bytes.len() - 1] {
        bytes[at] ^= 1;
        std::fs::write(file(&root, FIRST), &bytes).unwrap();
        assert_eq!(backend.get(FIRST), Err(BackendError::NoEntry), "{at}");
        bytes[at] ^= 1;
    }
    std::fs::write(file(&root, FIRST), &bytes[..NONCE - 1]).unwrap();
    assert_eq!(backend.get(FIRST), Err(BackendError::NoEntry));
    backend.set(FIRST, NEW).unwrap();
    assert_eq!(backend.get(FIRST).unwrap(), NEW);
}

#[cfg(unix)]
#[test]
fn a_sealed_file_others_can_read_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let memory = MemoryKeyring::new();
    let (_dir, root) = private_folder();
    let mut backend = process(&memory, &root);
    backend.set(FIRST, OLD).unwrap();
    let chmod = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    chmod(&file(&root, FIRST), 0o644);
    assert_eq!(backend.get(FIRST), Err(BackendError::PlatformFailure));
    assert_eq!(backend.set(FIRST, NEW), Err(BackendError::PlatformFailure));
    chmod(&file(&root, FIRST), 0o600);
    assert_eq!(backend.get(FIRST).unwrap(), OLD);
    chmod(&root, 0o755);
    assert_eq!(backend.get(FIRST), Err(BackendError::PlatformFailure));
    assert_eq!(backend.set(SECOND, NEW), Err(BackendError::PlatformFailure));
    chmod(&root, 0o700);
}

#[test]
fn deleting_a_sealed_item_never_calls_the_keychain() {
    let memory = MemoryKeyring::new();
    let (_dir, root) = private_folder();
    let mut backend = process(&memory, &root);
    backend.set(FIRST, OLD).unwrap();
    assert_eq!(backend.delete(FIRST), Ok(()));
    assert!(!file(&root, FIRST).exists());
    assert_eq!(memory.state().calls, 3);
    assert_eq!(backend.get(FIRST), Err(BackendError::NoEntry));
    assert_eq!(backend.delete(FIRST), Err(BackendError::NoEntry));
    memory.insert(SECOND, OLD);
    assert_eq!(backend.delete(SECOND), Ok(()));
    assert_eq!(items(&memory), [MASTER]);
    assert!(!file(&root, SECOND).exists());
}

#[test]
fn a_locked_or_missing_key_fails_the_call_and_no_key_is_made_beside_sealed_files() {
    let memory = MemoryKeyring::new();
    let (_dir, root) = private_folder();
    process(&memory, &root).set(FIRST, OLD).unwrap();
    let mut backend = process(&memory, &root);
    memory.set_mode(MemoryMode::ReadsFail(BackendError::NoStorageAccess));
    assert_eq!(backend.get(FIRST), Err(BackendError::NoStorageAccess));
    assert_eq!(backend.set(FIRST, NEW), Err(BackendError::NoStorageAccess));
    memory.set_mode(MemoryMode::Working);
    assert_eq!(backend.get(FIRST).unwrap(), OLD);
    let master = memory.state().items.remove(MASTER);
    assert!(master.is_some());
    let mut lost = process(&memory, &root);
    assert_eq!(lost.get(FIRST), Err(BackendError::PlatformFailure));
    assert_eq!(lost.set(FIRST, NEW), Err(BackendError::PlatformFailure));
    assert_eq!(lost.set(SECOND, NEW), Err(BackendError::PlatformFailure));
    assert!(items(&memory).is_empty());
}

#[test]
fn a_key_from_a_newer_wisp_is_refused_and_kept() {
    let (_dir, root) = private_folder();
    let key = STANDARD.encode([7u8; 32]);
    let short = STANDARD.encode([7u8; 31]);
    for item in [
        format!("{{\"v\":2,\"key\":\"{key}\"}}"),
        format!("{{\"v\":1,\"key\":\"{short}\"}}"),
        "{\"v\":1}".to_owned(),
        "not json".to_owned(),
    ] {
        let memory = MemoryKeyring::new();
        memory.insert(MASTER, &item);
        memory.insert(FIRST, OLD);
        let mut backend = process(&memory, &root);
        assert_eq!(
            backend.get(FIRST),
            Err(BackendError::PlatformFailure),
            "{item}"
        );
        assert_eq!(backend.set(SECOND, NEW), Err(BackendError::PlatformFailure));
        assert_eq!(memory.items()[MASTER], item);
        assert_eq!(memory.items()[FIRST], OLD);
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            1,
            "only the lock file"
        );
    }
}

fn during_a_move(
    cell_filled: bool,
    act: impl FnOnce(&mut Backend) + Send,
) -> (tempfile::TempDir, Backend) {
    let memory = MemoryKeyring::new();
    let (dir, root) = private_folder();
    let cell = KeyCell::default();
    let seeded = if cell_filled {
        cell.clone()
    } else {
        KeyCell::default()
    };
    sharing(&memory, &root, seeded).set(SECOND, NEW).unwrap();
    memory.insert(FIRST, OLD);
    let before = memory.state().calls;
    let mut mover = sharing(&memory, &root, cell.clone());
    let mut other = sharing(&memory, &root, cell);
    memory.set_mode(MemoryMode::Locked);
    let started = Instant::now();
    std::thread::scope(|scope| {
        let moving = scope.spawn(move || mover.get(FIRST));
        until(|| memory.state().calls == before + 1);
        let acting = scope.spawn(move || act(&mut other));
        std::thread::sleep(Duration::from_millis(200));
        memory.set_mode(MemoryMode::Working);
        assert_eq!(moving.join().unwrap().unwrap(), OLD);
        acting.join().unwrap();
    });
    assert!(
        started.elapsed() < TERMINAL_DEADLINE / 3,
        "{:?}",
        started.elapsed()
    );
    let key_read = usize::from(!cell_filled);
    assert_eq!(memory.state().calls, before + 2 + key_read);
    assert_eq!(items(&memory), [MASTER]);
    (dir, process(&memory, &root))
}

#[test]
fn one_store_moves_an_item_while_the_other_reads_a_sealed_file() {
    let (_dir, mut after) = during_a_move(false, |reader| {
        assert_eq!(reader.get(SECOND).unwrap(), NEW);
    });
    assert_eq!(after.get(FIRST).unwrap(), OLD);
}

#[test]
fn a_write_waits_for_a_move_of_the_same_item_and_wins() {
    let (_dir, mut after) = during_a_move(true, |writer| writer.set(FIRST, NEW).unwrap());
    assert_eq!(after.get(FIRST).unwrap(), NEW);
}

#[test]
fn a_delete_waits_for_a_move_of_the_same_item_and_removes_it() {
    let (_dir, mut after) = during_a_move(true, |deleter| {
        assert_eq!(deleter.delete(FIRST), Ok(()));
    });
    assert_eq!(after.get(FIRST), Err(BackendError::NoEntry));
}

#[test]
fn a_folder_lock_held_past_the_wait_fails_only_that_call_as_locked() {
    let memory = MemoryKeyring::new();
    let (_dir, root) = private_folder();
    process(&memory, &root).set(SECOND, NEW).unwrap();
    let wait = Duration::from_millis(100);
    let open = |cell| memory.sealed_opener(root.clone(), cell, wait);
    let mut backend = open(KeyCell::default())().unwrap();
    let store = KeyringStore::new(open(KeyCell::default()), TERMINAL_DEADLINE);
    let held = secrets::lock(
        &[(&root, LockKind::Credentials)],
        PathShown::Default,
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(backend.get(SECOND), Err(BackendError::NoStorageAccess));
    assert_eq!(backend.set(FIRST, OLD), Err(BackendError::NoStorageAccess));
    let write = store.write_oauth_profile(FIRST, &Secret::new(OLD));
    assert_eq!(write, Err(KeyringError::Locked));
    assert_eq!(store.down(), None);
    drop(held);
    assert_eq!(backend.get(SECOND).unwrap(), NEW);
    backend.set(FIRST, OLD).unwrap();
    assert_eq!(store.write_oauth_profile(FIRST, &Secret::new(NEW)), Ok(()));
    assert_eq!(
        store.read_oauth_profile(FIRST).unwrap().unwrap().expose(),
        NEW
    );
}
