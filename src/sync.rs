//! Lock helpers shared by the engine, the store and both frontends.
//!
//! A lock is poisoned when a previous holder panicked. The data behind every
//! lock in Bonolith is our own and stays usable after such a panic, so the
//! guard is taken back with `into_inner()` instead of propagating the poison:
//! one panicking key event must not turn every later call into a panic that
//! takes the whole IME down (and for the FFI, a panic that reaches C is UB).

use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// `Mutex::lock` that recovers the guard from a poisoned lock.
pub trait MutexRecover<T: ?Sized> {
    fn lock_recover(&self) -> MutexGuard<'_, T>;
}

impl<T: ?Sized> MutexRecover<T> for Mutex<T> {
    fn lock_recover(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// `RwLock::read` / `RwLock::write` that recover the guard from a poisoned lock.
pub trait RwLockRecover<T: ?Sized> {
    fn read_recover(&self) -> RwLockReadGuard<'_, T>;
    fn write_recover(&self) -> RwLockWriteGuard<'_, T>;
}

impl<T: ?Sized> RwLockRecover<T> for RwLock<T> {
    fn read_recover(&self) -> RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_recover(&self) -> RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(|e| e.into_inner())
    }
}
