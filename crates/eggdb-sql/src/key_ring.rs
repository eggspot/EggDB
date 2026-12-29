//! The named keys SQL functions use while a statement runs, read from the database's key store
//! before the statement starts, because a function has no way to the store itself.

use crate::error::SqlResult;
use crate::key_vault;
use crate::store::{KeyValueRead, KeyValueWrite};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Members of this role may use the keyring functions.
pub(crate) const USERS_ROLE: &str = "eggdb_keyring_user";
const KEYRING_KEYS: u8 = 2;

/// Whether some database of this process has held named keys, so that its sessions look for them
/// before every statement.
static USED: AtomicBool = AtomicBool::new(false);

/// What the store held for functions when it was read.
#[derive(Debug, Default)]
pub(crate) struct KeyRing {
    /// The value of the store's change mark then; 0 when it held no named keys.
    pub(crate) change: u64,
    /// Whether the store was open. A closed one gives an error for every key.
    open: bool,
    keyring: BTreeMap<String, (String, Vec<u8>)>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum KeyringChange {
    Store {
        id: String,
        kind: String,
        key: Vec<u8>,
    },
    Remove {
        id: String,
    },
}

impl KeyringChange {
    pub(crate) fn apply(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        match self {
            Self::Store { id, kind, key } => {
                let mut secret = kind.clone().into_bytes();
                secret.push(0);
                secret.extend_from_slice(key);
                key_vault::put_secret(writer, KEYRING_KEYS, id, &secret)?;
            }
            Self::Remove { id } => {
                key_vault::forget_secret(writer, KEYRING_KEYS, id)?;
            }
        }
        mark_changed(writer)
    }
}

/// Records that the named keys changed, so every session reads them again.
pub(crate) fn mark_changed(writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
    USED.store(true, Ordering::Release);
    key_vault::mark_secrets_changed(writer)
}

impl KeyRing {
    fn read(reader: &dyn KeyValueRead, change: u64) -> SqlResult<Self> {
        let mut ring = Self {
            change,
            open: key_vault::status(reader)?.is_none_or(|status| status.open),
            keyring: BTreeMap::new(),
        };
        if !ring.open {
            return Ok(ring);
        }
        for id in key_vault::secret_names(reader, KEYRING_KEYS)? {
            let secret = key_vault::secret(reader, KEYRING_KEYS, &id)?.unwrap_or_default();
            let at = secret
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(secret.len());
            let kind = String::from_utf8_lossy(&secret[..at]).into_owned();
            let key = secret.get(at + 1..).unwrap_or_default().to_vec();
            ring.keyring.insert(id, (kind, key));
        }
        Ok(ring)
    }

    /// The keys in `reader`, or `known` when they are still those.
    pub(crate) fn current(
        reader: &dyn KeyValueRead,
        known: Option<&Arc<Self>>,
    ) -> SqlResult<Arc<Self>> {
        let change = key_vault::secrets_change(reader)?;
        let open = change == 0 || key_vault::status(reader)?.is_none_or(|status| status.open);
        if let Some(known) = known.filter(|known| known.change == change && known.open == open) {
            return Ok(Arc::clone(known));
        }
        if change != 0 {
            USED.store(true, Ordering::Release);
        }
        Self::read(reader, change).map(Arc::new)
    }
}

/// Whether sessions must look at the store's named keys before each statement.
pub(crate) fn is_used() -> bool {
    USED.load(Ordering::Acquire)
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<KeyRing>>> = const { RefCell::new(None) };
    static MAY_USE: Cell<bool> = const { Cell::new(false) };
}

pub(crate) struct EnteredRing {
    before: Option<Arc<KeyRing>>,
    might: bool,
}

impl Drop for EnteredRing {
    fn drop(&mut self) {
        CURRENT.set(self.before.take());
        MAY_USE.set(self.might);
    }
}

/// Lets functions of the statement that runs next use `ring`, and its session's role use the
/// keyring functions when `may_use`.
pub(crate) fn enter(ring: Arc<KeyRing>, may_use: bool) -> EnteredRing {
    EnteredRing {
        before: CURRENT.replace(Some(ring)),
        might: MAY_USE.replace(may_use),
    }
}

pub(crate) fn may_use() -> bool {
    MAY_USE.get()
}

/// The type and bytes of the keyring's key `id`.
pub(crate) fn keyring_key(id: &str) -> SqlResult<Option<(String, Vec<u8>)>> {
    CURRENT.with_borrow(|ring| match ring {
        Some(ring) if !ring.open => Err(key_vault::closed()),
        Some(ring) => Ok(ring.keyring.get(id).cloned()),
        None => Ok(None),
    })
}
