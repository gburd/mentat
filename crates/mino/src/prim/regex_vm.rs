//! A search for a plain pattern that can stop anywhere, for the texts that would
//! take the `regex` crate too long in one piece.
//!
//! This is the algorithm that the crate itself falls back to, a "Pike VM". It
//! goes over the text once. For each state of the pattern's NFA that the text so
//! far leads to, it keeps a thread: the state, and where the groups are on the
//! way there. The threads are in the order in which backtracking would try them,
//! and only the first to reach a state stays. So when one matches, those after it
//! are dropped, and those before it go on, since each of them would be preferred.

use crate::error::Throw;
use crate::eval::Interp;
use crate::prim::regex::Spans;
use regex_automata::nfa::thompson::{State, NFA};
use regex_automata::util::prefilter::Prefilter;
use regex_automata::util::primitives::StateID;
use regex_automata::util::syntax;
use regex_automata::MatchKind;
use std::cell::RefCell;
use std::ops::Range;
use std::time::Instant;

pub struct Vm {
    nfa: NFA,
    /// Finds where a match can start, if the pattern starts with certain texts.
    prefilter: Option<Prefilter>,
    /// Kept for the next search.
    threads: RefCell<Threads>,
}

#[derive(Default)]
struct Threads {
    now: List,
    next: List,
    /// The number of the step in which each state was last reached.
    reached: Vec<u64>,
    step: u64,
    todo: Vec<Todo>,
    /// The slots of the thread that `follow` is working on.
    slots: Vec<usize>,
    /// The states looked at since the last bill, and the slots copied, 16 as one.
    work: usize,
}

/// Threads, the preferred ones first.
#[derive(Default)]
struct List {
    states: Vec<StateID>,
    /// Where each group starts and ends, or `NONE`, for one thread after the other.
    slots: Vec<usize>,
}

const NONE: usize = usize::MAX;

/// What is left to do for one thread.
enum Todo {
    Follow(StateID),
    Restore { slot: usize, old: usize },
}

/// The work between two bills. It takes about a millisecond.
const PIECE: usize = 1 << 17;

impl Vm {
    /// `None` if the `regex` crate doesn't take the pattern.
    pub fn new(plain: &str) -> Option<Vm> {
        let hir = syntax::parse(plain).ok()?;
        let nfa = NFA::compiler().build_from_hir(&hir).ok()?;
        Some(Vm {
            prefilter: Prefilter::from_hir_prefix(MatchKind::LeftmostFirst, &hir),
            threads: RefCell::new(Threads {
                reached: vec![0; nfa.states().len()],
                ..Threads::default()
            }),
            nfa,
        })
    }

    /// Where the first match in `text[range]` is, with its groups if `groups`. If
    /// `anchored`, it has to begin where the range does.
    pub fn find(
        &self,
        it: &mut Interp,
        text: &str,
        range: Range<usize>,
        anchored: bool,
        groups: bool,
    ) -> Result<Spans, Throw> {
        let anchored = anchored || self.nfa.is_always_start_anchored();
        let threads = &mut *self.threads.borrow_mut();
        let width = match groups {
            true => self.nfa.group_info().slot_len(),
            false => 2,
        };
        threads.start(width);
        let prefilter = self.prefilter.as_ref().filter(|_| !anchored);
        let bytes = text.as_bytes();
        let mut found = None;
        let mut clock = Instant::now();
        let mut at = range.start;
        loop {
            if threads.now.states.is_empty() {
                if found.is_some() || anchored && at > range.start {
                    break;
                }
                if let Some(prefilter) = prefilter {
                    let Some(next) = prefilter.find(bytes, (at..range.end).into()) else {
                        break;
                    };
                    at = next.start;
                    threads.step += 1;
                }
            }
            // A match can begin here if none began before. It is less preferred
            // than any that did, so its thread comes last.
            let begins = at == range.start || !anchored && text.is_char_boundary(at);
            if found.is_none() && begins {
                threads.slots.fill(NONE);
                self.follow(threads, bytes, at, self.nfa.start_anchored());
                // `follow` is for the next position everywhere else.
                threads.now.append(&mut threads.next);
            }
            threads.step += 1;
            for i in 0..threads.now.states.len() {
                let state = self.nfa.state(threads.now.states[i]);
                let slots = &threads.now.slots[i * width..][..width];
                if let State::Match { .. } = state {
                    let found = found.get_or_insert_with(|| vec![NONE; width]);
                    found.copy_from_slice(slots);
                    break;
                }
                let byte = (at < range.end).then(|| bytes[at]);
                if let Some(next) = byte.and_then(|byte| after(state, byte)) {
                    threads.slots.copy_from_slice(slots);
                    self.follow(threads, bytes, at + 1, next);
                }
            }
            if at >= range.end {
                break;
            }
            threads.work += 1 + threads.now.states.len();
            if threads.work >= PIECE {
                threads.work = 0;
                it.charge_time(clock.elapsed())?;
                clock = Instant::now();
            }
            std::mem::swap(&mut threads.now, &mut threads.next);
            threads.next.clear();
            at += 1;
        }
        it.charge_time(clock.elapsed())?;
        Ok(found.map(|slots| {
            let span = |s: &[usize]| (s[0] != NONE && s[1] != NONE).then_some((s[0], s[1]));
            slots.chunks(2).map(span).collect()
        }))
    }

    /// Add a thread to `threads.next` for each state that takes a byte, or that
    /// matches, and that can be reached from `state` at `at` without taking one.
    fn follow(&self, threads: &mut Threads, bytes: &[u8], at: usize, state: StateID) {
        let Threads {
            next: list,
            reached,
            step,
            todo,
            slots,
            work,
            ..
        } = threads;
        todo.push(Todo::Follow(state));
        while let Some(first) = todo.pop() {
            let mut state = match first {
                Todo::Follow(state) => state,
                Todo::Restore { slot, old } => {
                    slots[slot] = old;
                    continue;
                }
            };
            loop {
                *work += 1;
                if std::mem::replace(&mut reached[state], *step) == *step {
                    break;
                }
                state = match self.nfa.state(state) {
                    State::Fail => break,
                    State::Look { look, next } => {
                        if !self.nfa.look_matcher().matches(*look, bytes, at) {
                            break;
                        }
                        *next
                    }
                    State::Union { alternates } => {
                        let Some((first, others)) = alternates.split_first() else {
                            break;
                        };
                        todo.extend(others.iter().rev().map(|state| Todo::Follow(*state)));
                        *first
                    }
                    State::BinaryUnion { alt1, alt2 } => {
                        todo.push(Todo::Follow(*alt2));
                        *alt1
                    }
                    State::Capture { next, slot, .. } => {
                        if let Some(slot_now) = slots.get_mut(slot.as_usize()) {
                            let old = std::mem::replace(slot_now, at);
                            let slot = slot.as_usize();
                            todo.push(Todo::Restore { slot, old });
                        }
                        *next
                    }
                    _ => {
                        list.states.push(state);
                        list.slots.extend_from_slice(slots);
                        *work += slots.len() / 16;
                        break;
                    }
                };
            }
        }
    }
}

/// The state after `state` takes `byte`.
fn after(state: &State, byte: u8) -> Option<StateID> {
    match state {
        State::ByteRange { trans } => trans.matches_byte(byte).then_some(trans.next),
        State::Sparse(sparse) => sparse.matches_byte(byte),
        State::Dense(dense) => dense.matches_byte(byte),
        _ => None,
    }
}

impl Threads {
    /// Forget the last search, which can have ended anywhere.
    fn start(&mut self, width: usize) {
        self.now.clear();
        self.next.clear();
        self.todo.clear();
        self.slots.clear();
        self.slots.resize(width, NONE);
        self.step += 1;
        self.work = 0;
    }
}

impl List {
    fn clear(&mut self) {
        self.states.clear();
        self.slots.clear();
    }

    fn append(&mut self, other: &mut List) {
        self.states.append(&mut other.states);
        self.slots.append(&mut other.slots);
    }
}
