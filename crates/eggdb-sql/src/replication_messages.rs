//! Messages a statement puts into the change stream (#360), `pg_logical_emit_message`: kept
//! under keys that capture records with a transaction's row changes, so logical decoding sends
//! them to every consumer. A few keys take turns, so old messages don't pile up.

use crate::error::SqlResult;
use crate::store::KeyValueWrite;

const MESSAGE_SPACE: u8 = 0x2A;
const PLACES: u64 = 256;
const TRANSACTIONAL: u8 = 1;

/// One message a transaction emitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedMessage {
    /// Whether it belongs to the transaction, or was sent whatever became of it.
    pub transactional: bool,
    /// What kind of message it is, for its consumers.
    pub prefix: String,
    /// The message itself.
    pub content: Vec<u8>,
}

fn message_key(place: u64) -> Vec<u8> {
    let mut key = crate::encoding::NAMESPACE.to_vec();
    key.push(MESSAGE_SPACE);
    key.extend_from_slice(&place.to_be_bytes());
    key
}

/// Whether `key` holds emitted messages.
pub(crate) fn is_message_key(key: &[u8]) -> bool {
    key.strip_prefix(crate::encoding::NAMESPACE)
        .is_some_and(|rest| rest.first() == Some(&MESSAGE_SPACE) && rest.len() == 9)
}

fn push_bytes(record: &mut Vec<u8>, bytes: &[u8]) {
    record.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    record.extend_from_slice(bytes);
}

/// Emits a message with the changes `writer` commits.
pub(crate) fn write(writer: &mut dyn KeyValueWrite, transactional: bool, prefix: &str, content: &[u8]) -> SqlResult<()> {
    let transaction = crate::pg_catalog::statement_settings().transaction.id()?;
    let key = message_key(transaction % PLACES);
    let mut record = writer
        .get(&key)?
        .filter(|record| record.get(..8) == Some(&transaction.to_le_bytes()[..]))
        .unwrap_or_else(|| transaction.to_le_bytes().to_vec());
    record.push(if transactional { TRANSACTIONAL } else { 0 });
    push_bytes(&mut record, prefix.as_bytes());
    push_bytes(&mut record, content);
    writer.put(&key, &record)
}

fn taken<'r>(rest: &mut &'r [u8]) -> Option<&'r [u8]> {
    let (length, after) = rest.split_first_chunk::<8>()?;
    let length = usize::try_from(u64::from_le_bytes(*length)).ok()?;
    let bytes = after.get(..length)?;
    *rest = after.get(length..)?;
    Some(bytes)
}

/// The messages a captured change of a message key added.
pub(crate) fn decode(before: Option<&[u8]>, after: Option<&[u8]>) -> Option<Vec<DecodedMessage>> {
    let after = after?;
    let same_transaction = before.is_some_and(|before| before.get(..8) == after.get(..8) && after.starts_with(before));
    let from = if same_transaction { before.map_or(8, <[u8]>::len) } else { 8 };
    let mut rest = after.get(from..)?;
    let mut messages = Vec::new();
    while let Some((flags, after_flags)) = rest.split_first() {
        rest = after_flags;
        let prefix = String::from_utf8_lossy(taken(&mut rest)?).into_owned();
        let content = taken(&mut rest)?.to_vec();
        messages.push(DecodedMessage {
            transactional: flags & TRANSACTIONAL != 0,
            prefix,
            content,
        });
    }
    Some(messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_messages_a_commit_added_are_decoded() {
        let mut first = 7u64.to_le_bytes().to_vec();
        first.push(TRANSACTIONAL);
        push_bytes(&mut first, b"audit");
        push_bytes(&mut first, b"one");
        let mut second = first.clone();
        second.push(0);
        push_bytes(&mut second, b"audit");
        push_bytes(&mut second, b"two");
        let decoded = decode(Some(&first), Some(&second)).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!((decoded[0].transactional, decoded[0].content.as_slice()), (false, &b"two"[..]));
        assert_eq!(decode(None, Some(&second)).unwrap().len(), 2);
        assert!(decode(None, Some(&second[..second.len() - 1])).is_none());
        assert!(is_message_key(&message_key(3)));
        assert!(!is_message_key(&crate::cdc::truncate_mark_key(3)));
    }
}
