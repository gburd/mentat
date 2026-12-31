//! The budget for work done outside `eval`.
//!
//! `eval` counts steps, but one step can start a native operation of any
//! length: a multiplication of big integers, a comparison of two values that
//! share structure and are exponentially large when written out, a print.
//! Code that does such work calls [`spend`] or [`afford`] as it goes. The
//! running interpreter hands out the budget and bills what was used to its
//! step and heap limits (`Interp::settle`).
//!
//! It is thread-local because hashing, comparing and printing are infallible
//! and are called from places that have no interpreter at hand, such as a map
//! lookup. When the budget runs out they stop and return whatever they have. The
//! answer is wrong then, so the interpreter settles before it uses, stores or
//! catches anything that came out of a native call.

use crate::error::Throw;
use std::cell::Cell;

/// The nanoseconds of native work billed as one eval step, which takes about as
/// long.
pub const NS_PER_STEP: u64 = 128;

/// The most native work one operation may take, by estimate: half a second. The
/// host's check hook (a timeout, a cancel) can't run in the middle of one.
pub const ONE_OPERATION: u64 = 1 << 29;

/// Which limit native work ran into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    Steps,
    Heap,
    /// Data nested deeper than `crate::depth::MAX_DATA_DEPTH`.
    Nesting,
}

impl Limit {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Limit::Steps => "steps",
            Limit::Heap => "heap",
            Limit::Nesting => "nesting",
        }
    }
}

/// What is left of the allowance, and what has been used of it.
#[derive(Clone, Copy)]
struct Budget {
    /// Whether a [`Scope`] is active. Outside one nothing is limited.
    scoped: bool,
    ns: u64,
    bytes: u64,
    used_ns: u64,
    used_bytes: u64,
    over: Option<Limit>,
}

const UNLIMITED: Budget = Budget {
    scoped: false,
    ns: u64::MAX,
    bytes: u64::MAX,
    used_ns: 0,
    used_bytes: 0,
    over: None,
};

thread_local! {
    static BUDGET: Cell<Budget> = const { Cell::new(UNLIMITED) };
    // Whether BUDGET has anything to bill: the one thing every eval frame reads.
    static PENDING: Cell<bool> = const { Cell::new(false) };
}

/// Use `ns` nanoseconds and `bytes` bytes, ahead of the work itself. False if
/// that is more than is left, and from then on.
#[inline]
pub fn spend(ns: u64, bytes: u64) -> bool {
    BUDGET.with(|cell| {
        let mut b = cell.get();
        if !b.scoped {
            return true;
        }
        if b.over.is_some() {
            return false;
        }
        if ns > b.ns {
            b.over = Some(Limit::Steps);
        } else if bytes > b.bytes {
            b.over = Some(Limit::Heap);
        } else {
            b.ns -= ns;
            b.bytes -= bytes;
            b.used_ns = b.used_ns.saturating_add(ns);
            b.used_bytes = b.used_bytes.saturating_add(bytes);
        }
        cell.set(b);
        // Small amounts can wait for the next bill.
        if b.over.is_some() || b.used_ns >= 4096 || b.used_bytes >= 4096 {
            PENDING.with(|p| p.set(true));
        }
        b.over.is_none()
    })
}

/// Whether `ns` nanoseconds are left.
pub fn left(ns: u64) -> bool {
    BUDGET.with(|cell| {
        let b = cell.get();
        !b.scoped || (b.over.is_none() && ns <= b.ns)
    })
}

/// Fail unless one value of `bytes` bytes fits in what is left of the heap. It
/// isn't used up: for values that the garbage collector counts and frees.
pub fn fits(bytes: u64) -> Result<(), Throw> {
    let fits = BUDGET.with(|cell| {
        let b = cell.get();
        !b.scoped || bytes <= b.bytes
    });
    if fits {
        Ok(())
    } else {
        afford(0, bytes)
    }
}

/// [`spend`] for code that can fail.
pub fn afford(ns: u64, bytes: u64) -> Result<(), Throw> {
    if spend(ns, bytes) {
        Ok(())
    } else {
        Err(exhausted())
    }
}

/// What long native work calls between its parts, after it has spent for one.
/// The interpreter bills the part then and runs the host's hook when it is due,
/// so that the work as a whole may take longer than [`ONE_OPERATION`].
pub type Pause<'a> = &'a mut dyn FnMut() -> Result<(), Throw>;

/// The [`Pause`] for work that no interpreter is at hand for: it goes on while
/// the budget lasts.
pub fn go_on() -> Result<(), Throw> {
    afford(0, 0)
}

/// The error for a budget that has run out.
#[cold]
pub fn exhausted() -> Throw {
    let which = BUDGET.with(Cell::get).over.unwrap_or(Limit::Steps);
    Throw(crate::error::limit_exceeded(which.name(), 0))
}

/// Run `f` outside the budget: for building the error that reports it is gone.
pub(crate) fn unlimited<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(Budget);
    impl Drop for Restore {
        fn drop(&mut self) {
            BUDGET.with(|b| b.set(self.0));
        }
    }
    let _restore = Restore(BUDGET.with(|b| b.replace(UNLIMITED)));
    f()
}

/// Fail the script because data is nested too deeply to work on.
#[cold]
pub fn too_deep() {
    BUDGET.with(|cell| {
        let mut b = cell.get();
        if b.scoped {
            b.over = b.over.or(Some(Limit::Nesting));
            cell.set(b);
            PENDING.with(|p| p.set(true));
        }
    });
}

/// Whether there is anything for [`take`] to report.
#[inline]
pub(crate) fn pending() -> bool {
    PENDING.with(Cell::get)
}

/// The nanoseconds and bytes used since the last call, and the limit hit.
pub(crate) fn take() -> (u64, u64, Option<Limit>) {
    PENDING.with(|p| p.set(false));
    BUDGET.with(|cell| {
        let b = cell.get();
        cell.set(Budget {
            used_ns: 0,
            used_bytes: 0,
            ..b
        });
        (b.used_ns, b.used_bytes, b.over)
    })
}

/// Set what may be used from now on.
pub(crate) fn allow(ns: u64, bytes: u64) {
    BUDGET.with(|cell| {
        cell.set(Budget {
            ns,
            bytes,
            ..cell.get()
        });
    });
}

/// A budget of its own for one top-level eval. Dropping it, also while
/// unwinding, brings back the one before: a script's native call can run
/// another interpreter.
pub(crate) struct Scope {
    outer: Budget,
    outer_pending: bool,
    outer_alarm: usize,
}

impl Scope {
    /// Start with `ns` and `bytes` to use, and the garbage collector's alarm at
    /// `alarm` bytes.
    pub(crate) fn new(ns: u64, bytes: u64, alarm: usize) -> Scope {
        Scope {
            outer: BUDGET.with(|b| {
                b.replace(Budget {
                    scoped: true,
                    ns,
                    bytes,
                    ..UNLIMITED
                })
            }),
            outer_pending: PENDING.with(|p| p.replace(false)),
            outer_alarm: gc::set_alarm(alarm),
        }
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        BUDGET.with(|b| b.set(self.outer));
        PENDING.with(|p| p.set(self.outer_pending));
        gc::set_alarm(self.outer_alarm);
    }
}
