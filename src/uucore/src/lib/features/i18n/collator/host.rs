// This file is part of the uutils coreutils package.
//
// For the full copyright and license information, please view the LICENSE
// file that was distributed with this source code.

//! Collation through the host C library, on Linux.
//!
//! GNU `sort` and `ls` compare with the platform's `strcoll`, so the order of
//! lines that differ only in punctuation is the host's. This module wraps a
//! private `locale_t` from `newlocale(LC_COLLATE_MASK, <locale name>, 0)`; the
//! process locale is never modified.
//!
//! One key shape, shared by [`HostCollator::append_key`] and
//! [`HostCollator::compare`], is the whole order:
//!
//! * Embedded NUL bytes split the input into segments transformed one at a time
//!   with `strxfrm_l`. A successful result never contains a NUL, so the segment
//!   keys are joined with a single NUL byte and the bytewise order of the joined
//!   key is the lexicographic order of the segment keys.
//! * A segment the host refuses to transform (`strxfrm_l` signals failure only
//!   through `errno`) contributes its own bytes, so both paths order it by the
//!   same rule and the order stays total.
//!
//! Linux is the platform where the `strxfrm_l`/`strcoll_l` contract over
//! arbitrary byte input was verified; `mod host` is only compiled there.

use libc::{LC_COLLATE_MASK, c_int, freelocale, locale_t, newlocale, size_t};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::ffi::{CString, c_char};
use std::ptr;

// `strxfrm_l` is POSIX.1-2008 and present in glibc and musl, but the `libc`
// crate does not expose it; `__errno_location` is their errno accessor.
unsafe extern "C" {
    fn strxfrm_l(dest: *mut c_char, src: *const c_char, n: size_t, loc: locale_t) -> size_t;
    fn __errno_location() -> *mut c_int;
}

/// Reusable per-thread buffers: the NUL-terminated segment handed to the C
/// library (`src`) and the two keys a comparison builds (`lhs`, `rhs`).
/// Capacity survives between lines and comparisons.
#[derive(Default)]
struct Scratch {
    src: Vec<u8>,
    lhs: Vec<u8>,
    rhs: Vec<u8>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

fn set_c_string(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.clear();
    buf.reserve(bytes.len() + 1);
    buf.extend_from_slice(bytes);
    buf.push(0);
}

/// A private `locale_t` for the `LC_COLLATE` category.
#[derive(Debug)]
pub struct HostCollator {
    locale: locale_t,
}

// SAFETY: `newlocale` returns a locale object that `strxfrm_l` only reads; it
// is created once, never mutated, and kept alive for the whole process by the
// `OnceLock` that owns it.
unsafe impl Send for HostCollator {}
unsafe impl Sync for HostCollator {}

impl Drop for HostCollator {
    fn drop(&mut self) {
        unsafe { freelocale(self.locale) };
    }
}

impl HostCollator {
    /// `None` when the host has no collation data for `locale_name`.
    pub fn new(locale_name: &str) -> Option<Self> {
        let name = CString::new(locale_name).ok()?;
        let locale = unsafe { newlocale(LC_COLLATE_MASK, name.as_ptr(), ptr::null_mut()) };
        if locale.is_null() {
            // Must not build `Self` here: dropping it would `freelocale(NULL)`.
            None
        } else {
            Some(Self { locale })
        }
    }

    /// Append the key of the NUL-free `segment` to `out`.
    ///
    /// `strxfrm_l` reports failure only through `errno` (POSIX reserves no
    /// return value for it) and leaves `errno` unchanged on success, so it is
    /// cleared before the call. A failing segment contributes its own bytes:
    /// that keeps the line ordered instead of dropping or truncating it, and
    /// [`Self::compare`] uses the same builder, so the fallback cannot split
    /// the order into two incomparable encodings.
    fn append_segment_key(&self, segment: &[u8], src: &mut Vec<u8>, out: &mut Vec<u8>) {
        set_c_string(src, segment);
        let source = src.as_ptr().cast::<c_char>();

        let errno = unsafe { __errno_location() };
        unsafe { *errno = 0 };
        let need = unsafe { strxfrm_l(ptr::null_mut(), source, 0, self.locale) };
        let Some(capacity) = need.checked_add(1) else {
            out.extend_from_slice(segment);
            return;
        };
        if unsafe { *errno } != 0 {
            out.extend_from_slice(segment);
            return;
        }

        let start = out.len();
        let Some(end) = start.checked_add(capacity) else {
            out.extend_from_slice(segment);
            return;
        };
        out.resize(end, 0);

        unsafe { *errno = 0 };
        let written = unsafe {
            strxfrm_l(
                out[start..].as_mut_ptr().cast::<c_char>(),
                source,
                capacity,
                self.locale,
            )
        };
        if unsafe { *errno } != 0 {
            out.truncate(start);
            out.extend_from_slice(segment);
        } else {
            // The query and the fill may disagree; leave no stale zero bytes.
            out.truncate(start + written.min(need));
        }
    }

    fn build_key(&self, input: &[u8], src: &mut Vec<u8>, out: &mut Vec<u8>) {
        for (i, segment) in input.split(|&byte| byte == 0).enumerate() {
            if i != 0 {
                out.push(0);
            }
            self.append_segment_key(segment, src, out);
        }
    }

    /// Append the host sort key of `input` to `out`.
    pub fn append_key(&self, input: &[u8], out: &mut Vec<u8>) {
        SCRATCH.with(|scratch| {
            let mut guard = scratch.borrow_mut();
            let scratch = &mut *guard;
            self.build_key(input, &mut scratch.src, out);
        });
    }

    /// Compare `a` and `b` by exactly the keys [`Self::append_key`] produces.
    pub fn compare(&self, a: &[u8], b: &[u8]) -> Ordering {
        SCRATCH.with(|scratch| {
            let mut guard = scratch.borrow_mut();
            let scratch = &mut *guard;
            scratch.lhs.clear();
            scratch.rhs.clear();
            self.build_key(a, &mut scratch.src, &mut scratch.lhs);
            self.build_key(b, &mut scratch.src, &mut scratch.rhs);
            scratch.lhs.cmp(&scratch.rhs)
        })
    }
}
