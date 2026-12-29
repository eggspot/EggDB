use crate::btree::BTree;
use crate::error::StorageError;
use crate::format::{
    Access, Features, FileId, HEADER_SLOT_SIZE, NO_PAGE, PAGE_ENCRYPTED, PageChecksum, PageHeader,
    PageSize, PageType,
};
use crate::page_cache::{CacheSize, PageCache};
use crate::page_cipher::PageKey;
use crate::page_file::{CreateOptions, PageFile};
use crate::snapshot_copy::{CopyDestination, CopyKey};
use crate::store::Store;
use eggdb_platform::{File, FileSystem, OpenMode, SimClock, SimFile, SimFileSystem, SimMemory};
use std::path::Path;
use std::sync::Arc;

const KEY: [u8; 32] = [0x5a; 32];
const SECRET: &[u8] = b"the launch code is 0000";
const FRAMES: usize = 256;

fn store_of(file: PageFile<SimFile>) -> Store<SimFile> {
    let cache = PageCache::new(file, &SimMemory::new(), CacheSize::Pages(FRAMES)).unwrap();
    Store::new(cache, Arc::new(SimClock::new(1)))
}

fn encrypted_database(fs: &SimFileSystem) {
    let options = CreateOptions {
        page_size: PageSize::DEFAULT,
        file_id: FileId(*b"encrypted-file!!"),
    };
    let mut file = PageFile::create(fs, Path::new("db"), options).unwrap();
    file.use_page_key(&KEY).unwrap();
    let store = store_of(file);
    let mut write = store.begin_write().unwrap();
    let tree = write.create_tree().unwrap();
    write.set_catalog_root(tree.root());
    for index in 0..200u32 {
        let mut value = SECRET.to_vec();
        value.extend_from_slice(&index.to_le_bytes());
        write.put(&tree, &index.to_be_bytes(), &value).unwrap();
    }
    write.put(&tree, b"large", &SECRET.repeat(2000)).unwrap();
    write.commit().unwrap();
    store.checkpoint().unwrap();
    store.sync().unwrap();
}

fn raw_contents(fs: &SimFileSystem, path: &str) -> Vec<u8> {
    let file = fs.open(Path::new(path), OpenMode::Read).unwrap();
    let mut bytes = vec![0u8; file.size().unwrap() as usize];
    file.read_exact_at(&mut bytes, 0).unwrap();
    bytes
}

fn holds(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn reopened(
    fs: &SimFileSystem,
    path: &str,
    key: Option<&[u8]>,
) -> Result<Store<SimFile>, StorageError> {
    let mut file = PageFile::open(fs, Path::new(path), Access::ReadWrite)?;
    if let Some(key) = key {
        file.use_page_key(key)?;
    }
    Ok(store_of(file))
}

fn read_secret(store: &Store<SimFile>) -> Result<Vec<u8>, StorageError> {
    let read = store.begin_read()?;
    let tree: BTree = read.open_tree(read.catalog_root())?;
    Ok(read.get(&tree, &7u32.to_be_bytes())?.unwrap_or_default())
}

#[test]
fn an_encrypted_file_holds_no_plaintext_and_reads_back_with_its_key() {
    let fs = SimFileSystem::new();
    encrypted_database(&fs);
    let raw = raw_contents(&fs, "db");
    assert!(!holds(&raw, SECRET), "a value is readable in the file");
    let store = reopened(&fs, "db", Some(&KEY)).unwrap();
    assert!(store.superblock().unwrap().features.incompatible & Features::ENCRYPTED_PAGES != 0);
    assert!(read_secret(&store).unwrap().starts_with(SECRET));
    let read = store.begin_read().unwrap();
    let tree = read.open_tree(read.catalog_root()).unwrap();
    assert_eq!(
        read.get(&tree, b"large").unwrap().unwrap(),
        SECRET.repeat(2000)
    );
}

#[test]
fn a_missing_or_wrong_key_is_refused() {
    let fs = SimFileSystem::new();
    encrypted_database(&fs);
    let without = reopened(&fs, "db", None).unwrap();
    assert!(matches!(read_secret(&without), Err(StorageError::NeedsKey)));
    drop(without);
    assert!(matches!(
        reopened(&fs, "db", Some(&[1; 32])),
        Err(StorageError::WrongKey)
    ));
    assert!(matches!(
        reopened(&fs, "db", Some(&[1; 16])),
        Err(StorageError::WrongKey)
    ));
}

#[test]
fn a_file_with_plain_data_cannot_take_a_key() {
    let fs = SimFileSystem::new();
    let options = CreateOptions {
        page_size: PageSize::DEFAULT,
        file_id: FileId(*b"plain-file-here!"),
    };
    let store = store_of(PageFile::create(&fs, Path::new("plain"), options).unwrap());
    let mut write = store.begin_write().unwrap();
    let tree = write.create_tree().unwrap();
    write.set_catalog_root(tree.root());
    write.put(&tree, b"k", SECRET).unwrap();
    write.commit().unwrap();
    store.sync().unwrap();
    drop(store);
    let mut file = PageFile::open(&fs, Path::new("plain"), Access::ReadWrite).unwrap();
    assert!(file.superblock().catalog_root != NO_PAGE);
    assert!(matches!(
        file.use_page_key(&KEY),
        Err(StorageError::NotEncrypted)
    ));
}

#[test]
fn a_copy_of_an_encrypted_file_stays_encrypted_with_the_same_key() {
    let fs = SimFileSystem::new();
    encrypted_database(&fs);
    let store = reopened(&fs, "db", Some(&KEY)).unwrap();
    let read = store.begin_read().unwrap();
    read.copy_to(
        &fs,
        &SimMemory::new(),
        Arc::new(SimClock::new(1)),
        CopyDestination {
            path: Path::new("copy"),
            staging: Path::new("copy.backing-up"),
            replaces: false,
            lsm_roots: None,
            key: CopyKey::Same,
        },
    )
    .unwrap();
    drop(read);
    assert!(!holds(&raw_contents(&fs, "copy"), SECRET));
    let copy = reopened(&fs, "copy", Some(&KEY)).unwrap();
    assert!(read_secret(&copy).unwrap().starts_with(SECRET));
    drop(copy);
    assert!(matches!(
        reopened(&fs, "copy", Some(&[3; 32])),
        Err(StorageError::WrongKey)
    ));
}

const NEW_KEY: [u8; 32] = [0xa5; 32];

fn copied_under(
    store: &Store<SimFile>,
    fs: &SimFileSystem,
    path: &'static str,
    staging: &'static str,
    key: CopyKey,
) {
    let read = store.begin_read().unwrap();
    read.copy_to(
        fs,
        &SimMemory::new(),
        Arc::new(SimClock::new(1)),
        CopyDestination {
            path: Path::new(path),
            staging: Path::new(staging),
            replaces: false,
            lsm_roots: None,
            key,
        },
    )
    .unwrap();
}

#[test]
fn a_copy_under_a_new_key_rotates_the_key_and_encrypts_a_plain_file() {
    let fs = SimFileSystem::new();
    encrypted_database(&fs);
    let store = reopened(&fs, "db", Some(&KEY)).unwrap();
    copied_under(
        &store,
        &fs,
        "rotated",
        "rotated.compacting",
        CopyKey::Use(NEW_KEY),
    );
    drop(store);
    assert!(!holds(&raw_contents(&fs, "rotated"), SECRET));
    let rotated = reopened(&fs, "rotated", Some(&NEW_KEY)).unwrap();
    assert!(read_secret(&rotated).unwrap().starts_with(SECRET));
    drop(rotated);
    assert!(matches!(
        reopened(&fs, "rotated", Some(&KEY)),
        Err(StorageError::WrongKey)
    ));

    let options = CreateOptions {
        page_size: PageSize::DEFAULT,
        file_id: FileId(*b"plain-to-sealed!"),
    };
    let plain = store_of(PageFile::create(&fs, Path::new("plain"), options).unwrap());
    let mut write = plain.begin_write().unwrap();
    let tree = write.create_tree().unwrap();
    write.set_catalog_root(tree.root());
    write.put(&tree, &7u32.to_be_bytes(), SECRET).unwrap();
    write.commit().unwrap();
    plain.sync().unwrap();
    assert!(holds(&raw_contents(&fs, "plain"), SECRET));
    copied_under(
        &plain,
        &fs,
        "sealed",
        "sealed.compacting",
        CopyKey::Use(KEY),
    );
    drop(plain);
    assert!(!holds(&raw_contents(&fs, "sealed"), SECRET));
    let sealed = reopened(&fs, "sealed", Some(&KEY)).unwrap();
    assert!(read_secret(&sealed).unwrap().starts_with(SECRET));
}

fn file_checksums() -> PageChecksum {
    PageChecksum::new(FileId(*b"encrypted-file!!"), PageSize::DEFAULT)
}

fn encrypted_pages(bytes: &[u8]) -> Vec<usize> {
    let checksums = file_checksums();
    bytes
        .chunks_exact(PageSize::DEFAULT.bytes())
        .enumerate()
        .filter(|(page, image)| {
            checksums
                .verify(image, *page as u64)
                .is_ok_and(|header| header.flags & PAGE_ENCRYPTED != 0)
        })
        .map(|(page, _)| page)
        .collect()
}

fn forged(fs: &SimFileSystem, page: usize, mut image: Vec<u8>) {
    let header = PageHeader {
        page_type: PageType::from_byte(image[4]).unwrap(),
        layout: image[5],
        flags: u16::from_le_bytes([image[6], image[7]]),
        lsn: u64::from_le_bytes(image[8..16].try_into().unwrap()),
    };
    file_checksums()
        .write(&mut image, page as u64, &header)
        .unwrap();
    let file = fs.open(Path::new("db"), OpenMode::ReadWrite).unwrap();
    file.write_all_at(&image, (page * image.len()) as u64)
        .unwrap();
    file.sync_all().unwrap();
}

fn everything_read(fs: &SimFileSystem) -> Result<(), StorageError> {
    let store = reopened(fs, "db", Some(&KEY))?;
    let read = store.begin_read()?;
    let tree = read.open_tree(read.catalog_root())?;
    for index in 0..200u32 {
        read.get(&tree, &index.to_be_bytes())?;
    }
    read.get(&tree, b"large").map(|_| ())
}

#[test]
fn a_changed_moved_or_unsealed_page_is_refused_even_with_a_right_checksum() {
    let page_bytes = PageSize::DEFAULT.bytes();
    let whole = SimFileSystem::new();
    encrypted_database(&whole);
    assert!(everything_read(&whole).is_ok());
    let bytes = raw_contents(&whole, "db");
    let sealed = encrypted_pages(&bytes);
    assert!(
        sealed.len() > 4,
        "only {} pages are encrypted",
        sealed.len()
    );
    let image = |page: usize| bytes[page * page_bytes..][..page_bytes].to_vec();
    let mut refused = [0usize; 3];
    for (index, &page) in sealed.iter().enumerate() {
        let mut changed = image(page);
        changed[page_bytes / 2] ^= 1;
        let moved = image(sealed[(index + 1) % sealed.len()]);
        let mut unsealed = image(page);
        unsealed[6..8].fill(0);
        for (count, wrong) in refused.iter_mut().zip([changed, moved, unsealed]) {
            let fs = SimFileSystem::new();
            encrypted_database_from(&fs, &bytes);
            forged(&fs, page, wrong);
            match everything_read(&fs) {
                Err(StorageError::PageNotAuthentic { page: found }) => {
                    assert_eq!(found, page as u64);
                    *count += 1;
                }
                Ok(()) => {}
                Err(error) => panic!("page {page}: {error}"),
            }
        }
    }
    assert!(refused.iter().all(|count| *count > 2), "{refused:?}");
}

fn encrypted_database_from(fs: &SimFileSystem, bytes: &[u8]) {
    let file = fs.open(Path::new("db"), OpenMode::CreateNew).unwrap();
    file.set_size(bytes.len() as u64).unwrap();
    file.write_all_at(bytes, 0).unwrap();
    file.sync_all().unwrap();
}

#[test]
fn a_new_key_opens_the_file_and_no_page_is_written_again() {
    let fs = SimFileSystem::new();
    encrypted_database(&fs);
    let store = reopened(&fs, "db", Some(&KEY)).unwrap();
    let before = raw_contents(&fs, "db");
    store.change_key(PageKey::new(&NEW_KEY).unwrap()).unwrap();
    let after = raw_contents(&fs, "db");
    let headers = 2 * HEADER_SLOT_SIZE;
    assert_ne!(before[..headers], after[..headers]);
    assert_eq!(before[headers..], after[headers..]);
    assert!(read_secret(&store).unwrap().starts_with(SECRET));
    drop(store);
    assert!(matches!(
        reopened(&fs, "db", Some(&KEY)),
        Err(StorageError::WrongKey)
    ));
    let store = reopened(&fs, "db", Some(&NEW_KEY)).unwrap();
    assert!(read_secret(&store).unwrap().starts_with(SECRET));
}

#[test]
fn a_copy_can_leave_the_encryption_behind_and_copies_draw_their_own_page_keys() {
    let fs = SimFileSystem::new();
    encrypted_database(&fs);
    let store = reopened(&fs, "db", Some(&KEY)).unwrap();
    copied_under(&store, &fs, "first", "first.compacting", CopyKey::Same);
    copied_under(&store, &fs, "second", "second.compacting", CopyKey::Same);
    copied_under(&store, &fs, "clear", "clear.compacting", CopyKey::None);
    drop(store);
    let wrapped = |path: &str| {
        let file = PageFile::open(&fs, Path::new(path), Access::ReadOnly).unwrap();
        (file.is_encrypted(), file.superblock().page_key_check)
    };
    assert!(wrapped("first").0 && wrapped("second").0);
    assert_ne!(wrapped("first").1, wrapped("second").1);
    assert_eq!(wrapped("clear"), (false, [0; 16]));
    assert!(holds(&raw_contents(&fs, "clear"), SECRET));
    let clear = reopened(&fs, "clear", None).unwrap();
    assert!(read_secret(&clear).unwrap().starts_with(SECRET));
}
