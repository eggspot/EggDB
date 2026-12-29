//! The named keys SQL functions use while a statement runs, read from the database's key store
//! before the statement starts, because a function has no way to the store itself.

use crate::error::SqlResult;
use crate::key_vault;
use crate::sqlserver_keys::{KeyUse, Keys, OpenKey};
use crate::store::{KeyValueRead, KeyValueWrite};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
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
    sqlserver: Keys,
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
            sqlserver: Keys::default(),
        };
        if change != 0 {
            ring.sqlserver = Keys::read(reader, ring.open)?;
        }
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

/// What a statement may use of the named keys.
#[derive(Debug, Clone)]
pub(crate) struct Entered {
    pub(crate) ring: Arc<KeyRing>,
    /// The roles the session has the rights of; `None` for one that may do anything.
    pub(crate) held: Option<Arc<BTreeSet<String>>>,
    /// The symmetric keys the session has open.
    pub(crate) open_keys: Arc<Vec<OpenKey>>,
}

thread_local! {
    static CURRENT: RefCell<Option<Entered>> = const { RefCell::new(None) };
}

pub(crate) struct EnteredRing(Option<Entered>);

impl Drop for EnteredRing {
    fn drop(&mut self) {
        CURRENT.set(self.0.take());
    }
}

/// Changes what the running statement's functions may use, until the guard its [`enter`] gave puts
/// back what was there before.
pub(crate) fn change(entered: Entered) {
    CURRENT.set(Some(entered));
}

/// Lets the functions of the statement that runs next use the named keys.
pub(crate) fn enter(entered: Entered) -> EnteredRing {
    EnteredRing(CURRENT.replace(Some(entered)))
}

/// Whether the statement's role may use the keyring functions.
pub(crate) fn may_use() -> bool {
    CURRENT.with_borrow(|current| {
        current.as_ref().is_some_and(|entered| {
            entered
                .held
                .as_ref()
                .is_none_or(|held| held.contains(USERS_ROLE))
        })
    })
}

/// Runs `call` with SQL Server's keys as the statement may use them.
pub(crate) fn with_keys<T>(call: impl FnOnce(&KeyUse<'_>) -> T) -> T {
    let current = CURRENT.with_borrow(Clone::clone);
    let none = Keys::default();
    let nobody = BTreeSet::new();
    call(&match &current {
        Some(entered) => KeyUse {
            keys: &entered.ring.sqlserver,
            open_keys: &entered.open_keys,
            held: entered.held.as_deref(),
        },
        None => KeyUse {
            keys: &none,
            open_keys: &[],
            held: Some(&nobody),
        },
    })
}

/// The symmetric keys the statement's session has open.
pub(crate) fn open_keys() -> Arc<Vec<OpenKey>> {
    CURRENT.with_borrow(|current| {
        current
            .as_ref()
            .map(|entered| Arc::clone(&entered.open_keys))
            .unwrap_or_default()
    })
}

/// The users whose rights the module `name` has because it is signed.
pub(crate) fn users_of_signed(name: &str, definition: &str) -> Vec<String> {
    CURRENT.with_borrow(|current| match current {
        Some(entered) if entered.ring.sqlserver.has_signatures() => {
            entered.ring.sqlserver.users_of_signed(name, definition)
        }
        _ => Vec::new(),
    })
}

/// The type and bytes of the keyring's key `id`.
pub(crate) fn keyring_key(id: &str) -> SqlResult<Option<(String, Vec<u8>)>> {
    CURRENT.with_borrow(|current| match current {
        Some(entered) if !entered.ring.open => Err(key_vault::closed()),
        Some(entered) => Ok(entered.ring.keyring.get(id).cloned()),
        None => Ok(None),
    })
}
