//! Calls of injected code that may panic.

use core::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Call injected code that may panic, and return nothing if it did.
pub fn without_unwinding<T>(call: impl FnOnce() -> T) -> Option<T> {
    catch_unwind(AssertUnwindSafe(call)).map_err(drop_payload).ok()
}

/// Dropping what a panic carries may panic as well. Only then something is leaked.
fn drop_payload(payload: Box<dyn Any + Send>) {
    if let Err(second) = catch_unwind(AssertUnwindSafe(move || drop(payload))) {
        core::mem::forget(second);
    }
}

#[cfg(test)]
#[path = "../tests/property/unwinding.rs"]
mod proptests;
