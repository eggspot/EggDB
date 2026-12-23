//! Named restore points (#360): `pg_create_restore_point` writes the name into the database, so
//! the change archive holds the commit it stands for and `eggdb restore --at <name>` stops
//! there.

use crate::error::SqlResult;
use crate::store::KeyValueWrite;

const RESTORE_POINT_PREFIX: &[u8] = b"\xffCOL\x00\x7frestore-point\x00";
pub(crate) const MOST_NAME_BYTES: usize = 63;

/// The key the restore point `name` is written under.
pub fn restore_point_key(name: &str) -> Vec<u8> {
    let mut key = RESTORE_POINT_PREFIX.to_vec();
    key.extend_from_slice(name.as_bytes());
    key
}

pub(crate) fn write(writer: &mut dyn KeyValueWrite, name: &str, at: i64) -> SqlResult<()> {
    writer.put(&restore_point_key(name), &at.to_le_bytes())
}
