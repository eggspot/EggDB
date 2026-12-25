//! SQLite's mutexes: one thread at a time holds one, as many times over as it likes.

use crate::abi::{c_api, c_api_safe, live};
use std::ffi::c_int;
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::ThreadId;

const RECURSIVE: c_int = 1;
const FIRST_STATIC: c_int = 2;
const STATICS: usize = 12;

#[derive(Debug, Default)]
struct Holder {
    thread: Option<ThreadId>,
    times: usize,
}

/// A mutex, `sqlite3_mutex`.
#[derive(Debug, Default)]
pub struct Sqlite3Mutex {
    holder: Mutex<Holder>,
    freed: Condvar,
}

impl Sqlite3Mutex {
    fn holder(&self) -> MutexGuard<'_, Holder> {
        self.holder.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(holder: &mut Holder) -> bool {
        let this = std::thread::current().id();
        if holder.thread.is_some_and(|thread| thread != this) {
            return false;
        }
        holder.thread = Some(this);
        holder.times += 1;
        true
    }

    pub(crate) fn enter(&self) {
        let mut holder = self.holder();
        while !Self::take(&mut holder) {
            holder = self
                .freed
                .wait(holder)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn try_enter(&self) -> bool {
        Self::take(&mut self.holder())
    }

    pub(crate) fn leave(&self) {
        let mut holder = self.holder();
        holder.times = holder.times.saturating_sub(1);
        if holder.times == 0 {
            holder.thread = None;
            self.freed.notify_one();
        }
    }

    fn is_held_here(&self) -> bool {
        self.holder().thread == Some(std::thread::current().id())
    }
}

fn shared(kind: usize) -> Option<*mut Sqlite3Mutex> {
    static MUTEXES: OnceLock<[Sqlite3Mutex; STATICS]> = OnceLock::new();
    MUTEXES
        .get_or_init(Default::default)
        .get(kind)
        .map(|mutex| std::ptr::from_ref(mutex).cast_mut())
}

c_api_safe! {
    /// A mutex of a kind: 0 and 1 make a new one, 2 to 13 are the library's shared ones.
    fn sqlite3_mutex_alloc(kind: c_int) -> *mut Sqlite3Mutex {
        if (0..=RECURSIVE).contains(&kind) {
            return Box::into_raw(Box::default());
        }
        usize::try_from(kind - FIRST_STATIC)
            .ok()
            .and_then(shared)
            .unwrap_or(std::ptr::null_mut())
    }
}

c_api! {
    /// Frees a mutex [`sqlite3_mutex_alloc`] made; a shared one stays.
    fn sqlite3_mutex_free(mutex: *mut Sqlite3Mutex) {
        let is_shared = (0..STATICS).any(|kind| shared(kind) == Some(mutex));
        if !mutex.is_null() && !is_shared {
            // SAFETY: the caller hands back a mutex sqlite3_mutex_alloc made, used no more.
            drop(unsafe { Box::from_raw(mutex) });
        }
    }

    /// Waits until this thread holds the mutex.
    fn sqlite3_mutex_enter(mutex: *mut Sqlite3Mutex) {
        if let Some(mutex) = live!(mutex) {
            mutex.enter();
        }
    }

    /// Takes the mutex when no other thread holds it (`SQLITE_OK`), else answers `SQLITE_BUSY`.
    fn sqlite3_mutex_try(mutex: *mut Sqlite3Mutex) -> c_int {
        match live!(mutex) {
            Some(mutex) if !mutex.try_enter() => crate::codes::SQLITE_BUSY,
            _ => crate::codes::SQLITE_OK,
        }
    }

    /// Lets go of the mutex once.
    fn sqlite3_mutex_leave(mutex: *mut Sqlite3Mutex) {
        if let Some(mutex) = live!(mutex) {
            mutex.leave();
        }
    }

    /// Whether this thread holds the mutex, for assertions; 1 for NULL.
    fn sqlite3_mutex_held(mutex: *mut Sqlite3Mutex) -> c_int {
        c_int::from(live!(mutex).is_none_or(Sqlite3Mutex::is_held_here))
    }

    /// Whether this thread does not hold the mutex, for assertions; 1 for NULL.
    fn sqlite3_mutex_notheld(mutex: *mut Sqlite3Mutex) -> c_int {
        c_int::from(live!(mutex).is_none_or(|mutex| !mutex.is_held_here()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_thread_holds_a_mutex_as_often_as_it_likes_and_another_waits() {
        let mutex = Sqlite3Mutex::default();
        mutex.enter();
        mutex.enter();
        std::thread::scope(|scope| {
            let refused = scope.spawn(|| mutex.try_enter()).join().unwrap();
            assert!(!refused);
            let waiting = scope.spawn(|| {
                mutex.enter();
                mutex.leave();
            });
            mutex.leave();
            assert!(mutex.is_held_here());
            mutex.leave();
            waiting.join().unwrap();
        });
        assert!(!mutex.is_held_here());
    }
}
