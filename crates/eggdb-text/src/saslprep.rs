//! SASLprep (RFC 4013): the form of a password that SCRAM derives its keys from.

use crate::stringprep_tables::{
    LEFT_TO_RIGHT, MAPPED_TO_NOTHING, OTHER_SPACES, PROHIBITED, RIGHT_TO_LEFT, UNASSIGNED,
};
use crate::{Form, normalize};
use std::borrow::Cow;

fn is_in(table: &[(u32, u32)], character: char) -> bool {
    let code = u32::from(character);
    let after = table.partition_point(|&(first, _)| first <= code);
    after
        .checked_sub(1)
        .and_then(|at| table.get(at))
        .is_some_and(|&(_, last)| code <= last)
}

fn keeps_one_direction(text: &str) -> bool {
    let right_to_left = |character: char| is_in(&RIGHT_TO_LEFT, character);
    if !text.chars().any(right_to_left) {
        return true;
    }
    !text.chars().any(|character| is_in(&LEFT_TO_RIGHT, character))
        && text.chars().next().is_some_and(right_to_left)
        && text.chars().next_back().is_some_and(right_to_left)
}

/// `password` with SASLprep applied, or as it is when SASLprep refuses it, as PostgreSQL's
/// server and libpq do: both ends then derive the same keys from it.
pub fn saslprep(password: &str) -> Cow<'_, str> {
    if password.bytes().all(|byte| (0x20..0x7F).contains(&byte)) {
        return Cow::Borrowed(password);
    }
    let mapped: String = password
        .chars()
        .filter(|&character| !is_in(&MAPPED_TO_NOTHING, character))
        .map(|character| if is_in(&OTHER_SPACES, character) { ' ' } else { character })
        .collect();
    let prepared = normalize(&mapped, Form::Nfkc);
    let refused = prepared.is_empty()
        || prepared
            .chars()
            .any(|character| is_in(&PROHIBITED, character) || is_in(&UNASSIGNED, character))
        || !keeps_one_direction(&prepared);
    if refused { Cow::Borrowed(password) } else { Cow::Owned(prepared) }
}
