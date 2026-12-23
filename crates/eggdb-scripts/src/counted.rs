//! Texts whose bytes are counted while they live, for the interpreters that free by reference
//! counts.

use std::borrow::Borrow;
use std::cell::Cell;
use std::cmp::Ordering;
use std::fmt;
use std::ops::Deref;
use std::rc::Rc;

thread_local! {
    static LIVE_BYTES: Cell<usize> = const { Cell::new(0) };
}

/// The bytes counted on this thread now.
pub(crate) fn live_bytes() -> usize {
    LIVE_BYTES.get()
}

pub(crate) fn add(bytes: usize) {
    LIVE_BYTES.set(LIVE_BYTES.get().saturating_add(bytes));
}

pub(crate) fn subtract(bytes: usize) {
    LIVE_BYTES.set(LIVE_BYTES.get().saturating_sub(bytes));
}

struct Body(String);

impl Drop for Body {
    fn drop(&mut self) {
        subtract(self.0.capacity());
    }
}

/// A shared text.
#[derive(Clone)]
pub(crate) struct Text(Rc<Body>);

impl Text {
    pub(crate) fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        add(text.capacity());
        Self(Rc::new(Body(text)))
    }

    /// Adds `more` at the end, in place when nothing else holds the text.
    pub(crate) fn push_str(&mut self, more: &str) {
        match Rc::get_mut(&mut self.0) {
            Some(body) => {
                let before = body.0.capacity();
                body.0.push_str(more);
                add(body.0.capacity() - before);
            }
            None => {
                let mut text = String::with_capacity(self.len() + more.len());
                text.push_str(self);
                text.push_str(more);
                *self = Self::new(text);
            }
        }
    }
}

impl Deref for Text {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0.0
    }
}

impl Borrow<str> for Text {
    fn borrow(&self) -> &str {
        self
    }
}

impl PartialEq for Text {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for Text {}

impl PartialOrd for Text {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Text {
    fn cmp(&self, other: &Self) -> Ordering {
        (**self).cmp(&**other)
    }
}

impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        Self::new(text)
    }
}

impl fmt::Debug for Text {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, formatter)
    }
}

#[cfg(test)]
mod tests {
    use super::{Text, live_bytes};

    #[test]
    fn a_text_is_counted_once_and_until_its_last_copy_goes() {
        let before = live_bytes();
        let text = Text::from("twelve bytes");
        let copy = text.clone();
        assert_eq!(live_bytes(), before + 12);
        drop(text);
        assert_eq!(&*copy, "twelve bytes");
        drop(copy);
        assert_eq!(live_bytes(), before);
    }

    #[test]
    fn a_text_grows_in_place_and_leaves_its_copies_alone() {
        let mut text = Text::from("egg");
        let copy = text.clone();
        text.push_str("s");
        text.push_str(" and hens");
        assert_eq!((&*text, &*copy), ("eggs and hens", "egg"));
    }
}
