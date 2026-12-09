//! Environments owned by Rust callbacks that can escape the registering call.
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, LazyLock, Mutex};

use super::{ScopedCallback, ntsc_string_clone, ntsc_string_drop};

#[derive(Clone, Copy)]
enum Capture {
    Int(i64),
    Float(f64),
    Bool(u8),
    Text(i64),
}

impl Capture {
    fn slot(&mut self) -> *mut c_void {
        match self {
            Self::Int(n) | Self::Text(n) => std::ptr::from_mut(n).cast(),
            Self::Float(n) => std::ptr::from_mut(n).cast(),
            Self::Bool(b) => std::ptr::from_mut(b).cast(),
        }
    }

    fn bits(self) -> u64 {
        match self {
            Self::Int(n) | Self::Text(n) => n as u64,
            Self::Float(n) => n.to_bits(),
            Self::Bool(b) => u64::from(b),
        }
    }
}

struct Environment {
    function: ScopedCallback,
    captures: Mutex<Vec<Capture>>,
}

impl Environment {
    fn invoke(&self, input: i64) -> i64 {
        let before = self
            .captures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut frame = before.clone();
        let mut slots: Vec<_> = frame.iter_mut().map(Capture::slot).collect();
        let answer = (self.function)(input, slots.as_mut_ptr().cast());

        // Reentry and other threads may have updated independent captures.
        // Commit only changed scalar slots. Text captures are read-only.
        let mut stored = self.captures.lock().unwrap_or_else(|e| e.into_inner());
        for ((dst, old), new) in stored.iter_mut().zip(before).zip(frame) {
            if !matches!(new, Capture::Text(_)) && old.bits() != new.bits() {
                *dst = new;
            }
        }
        answer
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        for field in self.captures.get_mut().unwrap_or_else(|e| e.into_inner()) {
            if let Capture::Text(handle) = field {
                ntsc_string_drop(*handle);
            }
        }
    }
}

struct Entry {
    references: usize,
    environment: Arc<Environment>,
}
static ENTRIES: LazyLock<Mutex<HashMap<i64, Entry>>> = LazyLock::new(Default::default);

/// Copy the compiler-described stack environment into a retained callback.
///
/// # Safety
///
/// `slots` must have `length` readable, aligned slot pointers matching the
/// bytes in `kinds`. The callback must accept that same capture layout.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ntsc_callback_i64_own(
    function: ScopedCallback,
    slots: *const *const c_void,
    kinds: *const u8,
    length: i64,
) -> i64 {
    let Ok(length) = usize::try_from(length) else {
        return 0;
    };
    if length == 0 || slots.is_null() || kinds.is_null() {
        return 0;
    }
    let slots = unsafe { std::slice::from_raw_parts(slots, length) };
    let kinds = unsafe { std::slice::from_raw_parts(kinds, length) };
    if slots.iter().any(|s| s.is_null())
        || kinds
            .iter()
            .any(|k| !matches!(k, b'i' | b'b' | b'f' | b's'))
    {
        return 0;
    }
    let captures = slots
        .iter()
        .zip(kinds)
        .map(|(&slot, kind)| unsafe {
            match kind {
                b'i' => Capture::Int(*slot.cast::<i64>()),
                b'b' => Capture::Bool(*slot.cast::<u8>()),
                b'f' => Capture::Float(*slot.cast::<f64>()),
                _ => Capture::Text(ntsc_string_clone(*slot.cast::<i64>())),
            }
        })
        .collect();
    let key = super::next_callback_key();
    let environment = Arc::new(Environment {
        function,
        captures: Mutex::new(captures),
    });
    ENTRIES.lock().unwrap_or_else(|e| e.into_inner()).insert(
        key,
        Entry {
            references: 1,
            environment,
        },
    );
    key
}

#[unsafe(no_mangle)]
pub extern "C" fn ntsc_callback_i64_retain(key: i64) {
    if key >= 0 {
        return;
    }
    if let Some(entry) = ENTRIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(&key)
    {
        entry.references += 1;
    }
}

pub(super) fn release(key: i64) {
    let removed = {
        let mut entries = ENTRIES.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = entries.get_mut(&key) else {
            return;
        };
        entry.references -= 1;
        if entry.references != 0 {
            return;
        }
        entries.remove(&key)
    };
    drop(removed);
}

pub(super) fn invoke(key: i64, input: i64) -> Option<i64> {
    let environment = ENTRIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)?
        .environment
        .clone();
    Some(environment.invoke(input))
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn accumulate(value: i64, env: *mut c_void) -> i64 {
        // The first slot is the registered i64 accumulator.
        let counter = unsafe { &mut **env.cast::<*mut i64>() };
        *counter += value;
        *counter
    }

    #[test]
    fn retained_capture_outlives_source_and_releases_its_string() {
        let key = {
            let count = 5_i64;
            let text = crate::registry::put_string("captured".into());
            let slots = [
                std::ptr::from_ref(&count).cast(),
                std::ptr::from_ref(&text).cast(),
            ];
            let key =
                unsafe { ntsc_callback_i64_own(accumulate, slots.as_ptr(), b"is".as_ptr(), 2) };
            ntsc_string_drop(text);
            key
        };
        let text = {
            let entries = ENTRIES.lock().unwrap();
            let fields = entries[&key].environment.captures.lock().unwrap();
            let Capture::Text(text) = fields[1] else {
                panic!("expected text")
            };
            text
        };
        ntsc_callback_i64_retain(key);
        super::super::ntsc_callback_i64_end(key);
        assert_eq!(
            std::thread::spawn(move || invoke(key, 2)).join().unwrap(),
            Some(7)
        );
        assert_eq!(invoke(key, 3), Some(10));
        assert!(crate::registry::is_registered(text));
        super::super::ntsc_callback_i64_end(key);
        assert!(!crate::registry::is_registered(text));
        assert_eq!(invoke(key, 1), None);
    }

    #[test]
    fn dropping_an_unpolled_job_releases_its_callback_lease() {
        extern "C" fn unused(_: i64) -> i64 {
            0
        }
        extern "C" fn cleanup(key: i64) {
            release(key);
        }
        let count = 1_i64;
        let slot = std::ptr::from_ref(&count).cast();
        let key = unsafe { ntsc_callback_i64_own(accumulate, &slot, b"i".as_ptr(), 1) };
        let job = crate::ntsc_async_op_new_owned(unused, key, cleanup);
        crate::ntsc_async_op_drop(job);
        assert_eq!(invoke(key, 0), None);
    }
}
