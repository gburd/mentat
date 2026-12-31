//! Regex primitives. Ports the FOUR C prims in `src/prim/regex.c`
//! (`re-pattern`, `re-find`, `re-matches`, `re-find-from`); `re-seq`,
//! `re-matcher`, `re-groups`, and the matcher-aware `re-find` arity live in
//! `resources/core.clj` on top of these, exactly as in mino. `re-seq` works
//! (its `lazy-seq` is evaluated eagerly). `re-matcher`/`re-groups` LOAD but
//! throw when called: they are `atom`-backed and atoms are Phase 5.3 (not yet
//! ported), so stateful matching is deferred with the atoms task.
//!
//! ENGINE: `fancy-regex` (pure Rust) rather than the `regex` crate, because
//! mino's bundled engine supports BACKREFERENCES (`(a+)\1`, `(\w)\1`) which
//! the `regex` crate's DFA cannot express. fancy-regex is a backtracking
//! engine with backrefs, lazy quantifiers, `{n,m}`, inline flags `(?i)`,
//! `\b`, `\d\w\s`, and positional/named capture groups -- the full surface
//! mino's `tests/regex_test.clj` exercises.
//!
//! DEVIATIONS matched to mino: mino's engine now SUPPORTS lookahead `(?=`/`(?!`
//! (mino 9c65bb50); it still REJECTS lookbehind `(?<=`/`(?<!` and scoped flag
//! groups `(?flags:...)`. `uses_unsupported` below rejects those remaining
//! constructs so `(re-find #"(?<=a)b" "ab")` throws (MCT001), matching mino,
//! while `(re-find #"(?=a)" "a")` works via fancy-regex.

use crate::collections::vector::PVec;
use crate::error::{throw_classified, Throw};
use crate::eval::Interp;
use crate::value::{RegexVal, Value};
use crate::work;
use fancy_regex::{Assertion, Expr, Regex, RegexInput};
use gc::Gc;
use regex_automata::hybrid::{dfa, regex as lazy, LazyStateID};
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Pull the pattern source out of a `Value::Regex` or a bare `Value::Str`
/// (mino's `regex_source_view`: several call sites pass a string pattern).
fn pattern_source(v: &Value) -> Option<&str> {
    match v {
        Value::Str(s) => Some(s.as_str()),
        Value::Regex(r) => Some(&r.source),
        _ => None,
    }
}

/// Detect the constructs mino's engine rejects. Called before compiling so a
/// `#"(?<=a)b"` / `#"(?i:foo)"` throws MCT001 like mino, instead of quietly
/// working via fancy-regex. Scans for the `(?` prefixes; the check is
/// intentionally a substring scan (not a full parse) -- these operators are
/// unambiguous by their two/three-char sigil.
///
/// mino 9c65bb50 ADDED lookahead `(?=` / `(?!` (re_compile.c, zero-width
/// assertions), so those are NO LONGER rejected — fancy-regex implements them
/// natively. Lookbehind `(?<=` / `(?<!` is still rejected (upstream's flag
/// parser rejects it); a scoped flag group `(?flags:...)` is still rejected.
fn uses_unsupported(src: &str) -> bool {
    let b = src.as_bytes();
    let mut i = 0;
    while i + 1 < b.len() {
        if b[i] == b'(' && b[i + 1] == b'?' {
            match b.get(i + 2) {
                // Lookahead (?= (?! are now SUPPORTED (mino 9c65bb50): accept.
                Some(b'=') | Some(b'!') => {}
                // (?<= (?<! lookbehind stays rejected; (?<name> is a named group (kept).
                Some(b'<') => match b.get(i + 3) {
                    Some(b'=') | Some(b'!') => return true,
                    _ => {}
                },
                // Scoped flag group (?flags:...) -- flags then ':'. Distinguish
                // from a bare inline op (?flags) which has no ':' before ')'.
                _ => {
                    let mut j = i + 2;
                    let mut saw_flag = false;
                    while j < b.len() && matches!(b[j], b'i' | b's' | b'm' | b'x' | b'-') {
                        saw_flag = true;
                        j += 1;
                    }
                    if saw_flag && b.get(j) == Some(&b':') {
                        return true;
                    }
                }
            }
        }
        i += 1;
    }
    false
}

/// How large a compiled pattern may get, tried in order: the bytes of each part
/// that the `regex` crate runs (`part`), how many of those a backtracking
/// pattern may have (`parts`), and the bytes of each part's DFA cache.
///
/// The first covers ordinary patterns. A backtracking one may instead have many
/// small parts, and a plain one a single large part. Without a bound on `parts`
/// a pattern of a few bytes that calls its own groups expands until memory runs
/// out.
struct Size {
    part: usize,
    parts: usize,
    cache: usize,
}

const SIZES: &[Size] = &[
    Size {
        part: 256 << 10,
        parts: 64,
        cache: 512 << 10,
    },
    Size {
        part: 64 << 10,
        parts: 1000,
        cache: 64 << 10,
    },
    Size {
        part: 10 << 20,
        parts: 6,
        cache: 2 << 20,
    },
];

/// The most times one match may backtrack, `fancy-regex`'s own default.
const MAX_BACKTRACKS: usize = 1_000_000;

/// How many patterns an interpreter keeps compiled.
const CACHED: usize = 8;

/// The patterns compiled last, the most recent at the end.
#[derive(Default)]
pub struct Cache(Vec<Rc<Compiled>>);

/// A compiled pattern.
pub struct Compiled {
    source: String,
    size: &'static Size,
    regex: Regex,
    shape: Shape,
    /// See [`Scanner`]. Made when first needed; `None` if it can't be.
    scanner: OnceCell<Option<Scanner>>,
}

/// What a pattern says about the time it can take.
#[derive(Clone, Copy)]
struct Shape {
    /// The most characters and assertions that the `regex` crate gets in one
    /// part, with each repeat written out: 9 for `(?:ab{3}|c){2}`, at least.
    positions: u64,
    groups: u64,
    /// Whether the `regex` crate can run all of it.
    plain: bool,
}

impl Shape {
    fn of(expr: &Expr) -> Shape {
        match expr {
            Expr::Empty | Expr::Any { .. } | Expr::Delegate { .. } => Shape::leaf(1, true),
            Expr::Assertion(a) => Shape::leaf(1, !needs_backtracking(a)),
            Expr::Literal { val, .. } => Shape::leaf(val.len() as u64, true),
            Expr::Concat(children) | Expr::Alt(children) => Shape::all(children.iter(), true),
            Expr::Group(child) => {
                let child = Shape::of(child);
                Shape {
                    groups: child.groups + 1,
                    ..child
                }
            }
            Expr::Repeat { child, lo, hi, .. } => {
                let mut shape = Shape::of(child);
                // The backtracking engine loops; the other one gets a copy of
                // the child for each time.
                if shape.plain {
                    let times = if *hi == usize::MAX { *lo } else { *hi };
                    shape.positions = shape.positions.saturating_mul(times.max(1) as u64);
                }
                shape
            }
            _ => Shape::all(expr.children_iter(), false),
        }
    }

    fn leaf(positions: u64, plain: bool) -> Shape {
        Shape {
            positions: positions.max(1),
            groups: 0,
            plain,
        }
    }

    fn all<'a>(children: impl Iterator<Item = &'a Expr>, plain: bool) -> Shape {
        let mut all = Shape::leaf(1, plain);
        let mut largest = 0;
        for child in children.map(Shape::of) {
            // Plain neighbours are one part.
            if child.plain {
                all.positions = all.positions.saturating_add(child.positions);
            } else {
                largest = largest.max(child.positions);
            }
            all.groups += child.groups;
            all.plain &= child.plain;
        }
        all.positions = all.positions.max(largest);
        all
    }

    /// The most time, in nanoseconds, that the `regex` crate can take for one
    /// pass over `bytes` bytes. It has engines that are a thousand times faster
    /// than this, but falls back to one that isn't when the text defeats them.
    /// The factors were measured on that one, on a server from 2023.
    fn worst(&self, bytes: usize, groups: bool) -> u64 {
        let groups = if groups { self.groups } else { 0 };
        (self.positions.saturating_mul(20 + 2 * groups)).saturating_mul(bytes as u64)
    }
}

/// Whether only the backtracking engine has this assertion.
fn needs_backtracking(a: &Assertion) -> bool {
    matches!(
        a,
        Assertion::EndTextIgnoreTrailingNewlines { .. }
            | Assertion::LeftWordHalfBoundary
            | Assertion::RightWordHalfBoundary
    )
}

/// The most time one pass over the text may take when nothing can stop it in
/// the middle.
const LONGEST_PASS: u64 = 2 * work::ONE_OPERATION;

impl Compiled {
    fn build(source: &str, size: &Size) -> Result<Regex, fancy_regex::Error> {
        fancy_regex::RegexBuilder::new(source)
            .delegate_size_limit(size.part)
            .max_prog_size(size.parts)
            .delegate_dfa_size_limit(size.cache)
            .backtrack_limit(MAX_BACKTRACKS)
            .build()
    }

    fn scanner(&self) -> Option<&Scanner> {
        let build = || timed(|| Scanner::new(&self.source));
        self.scanner.get_or_init(build).as_ref()
    }
}

/// Run `f` and charge the time it took. For work whose cost can't be told
/// beforehand; the caller bounds it another way.
fn timed<R>(f: impl FnOnce() -> R) -> R {
    let start = Instant::now();
    let r = f();
    work::spend(start.elapsed().as_nanos() as u64, 0);
    r
}

/// The compiled form of a pattern (a regex or a string). mino compiles at match
/// time and returns MCT001 on failure (as it does for the constructs it
/// rejects); likewise here.
pub fn compile(it: &mut Interp, v: &Value, ctx: &str) -> Result<Rc<Compiled>, Throw> {
    let source = pattern_source(v).ok_or_else(|| bad_pattern(ctx))?;
    if uses_unsupported(source) {
        return Err(invalid(ctx));
    }
    compile_source(it, clamp_repeat_counts(source), ctx)
}

fn compile_source(it: &mut Interp, source: String, ctx: &str) -> Result<Rc<Compiled>, Throw> {
    let cache = &mut it.regexes.0;
    if let Some(i) = cache.iter().position(|c| c.source == source) {
        let hit = cache.remove(i);
        cache.push(hit.clone());
        return Ok(hit);
    }
    // Parsing takes memory in proportion to the source.
    work::afford(1000 * source.len() as u64, 64 * source.len() as u64)?;
    let shape = match timed(|| Expr::parse_tree(&source)) {
        Ok(tree) => Shape::of(&tree.expr),
        Err(_) => return Err(invalid(ctx)),
    };
    for size in SIZES {
        if let Ok(regex) = timed(|| Compiled::build(&source, size)) {
            let compiled = Rc::new(Compiled {
                source,
                size,
                regex,
                shape,
                scanner: OnceCell::new(),
            });
            // Only one that isn't of the ordinary size at a time.
            cache.retain(|c| std::ptr::eq(c.size, &SIZES[0]) || std::ptr::eq(size, &SIZES[0]));
            if cache.len() == CACHED {
                cache.remove(0);
            }
            cache.push(compiled.clone());
            return Ok(compiled);
        }
        work::afford(0, 0)?;
    }
    Err(invalid(ctx))
}

/// A match: where it and its groups are in the text.
pub struct Found<'t> {
    text: &'t str,
    /// The whole match, then each group that took part.
    spans: Vec<Option<(usize, usize)>>,
}

impl<'t> Found<'t> {
    fn new(
        text: &'t str,
        len: usize,
        span: impl FnMut(usize) -> Option<(usize, usize)>,
    ) -> Found<'t> {
        Found {
            text,
            spans: (0..len).map(span).collect(),
        }
    }

    /// The bounds of the whole match.
    pub fn bounds(&self) -> (usize, usize) {
        self.spans[0].expect("a match has bounds")
    }

    /// The number of groups, without the whole match.
    pub fn groups(&self) -> usize {
        self.spans.len() - 1
    }

    /// The text of group `i`, or of the whole match for 0.
    pub fn get(&self, i: usize) -> Option<&'t str> {
        let (start, end) = (*self.spans.get(i)?)?;
        Some(&self.text[start..end])
    }
}

/// The first match of `re` in `text` from byte `from`, with its groups if
/// `groups`.
///
/// Matching is charged by the clock. The host's hook has to be able to run in
/// the meantime, and the `regex` crate can't be interrupted, so it only gets
/// what it finishes in time whatever the text is.
pub fn find<'t>(
    it: &mut Interp,
    re: &Compiled,
    text: &'t str,
    from: usize,
    groups: bool,
    ctx: &str,
) -> Result<Option<Found<'t>>, Throw> {
    let groups = groups && re.shape.groups > 0;
    let limited = it.limits.steps.is_some() || it.check_hook.is_some();
    let worst = re.shape.worst(text.len() - from, groups);
    let all = RegexInput::new(text).from_pos(from);
    if !limited || (re.shape.plain && worst <= work::ONE_OPERATION) {
        return run(it, re, all, groups, ctx);
    }
    if !re.shape.plain {
        // One step of the backtracking engine can be a pass over the text.
        return match worst {
            0..=LONGEST_PASS => backtrack(it, re, text, from, worst, ctx),
            _ => Err(too_long(ctx)),
        };
    }
    let found = match re.scanner() {
        Some(scanner) => scanner.find(it, text, from, re.shape.positions)?,
        None => Err(Unsupported),
    };
    match found {
        Ok(None) => Ok(None),
        Ok(Some(bounds)) if !groups => Ok(Some(Found::new(text, 1, |_| Some(bounds)))),
        // The groups are inside the match.
        Ok(Some((start, end))) if re.shape.worst(end - start, true) <= LONGEST_PASS => {
            let inside = RegexInput::new(text).range(start..end).anchored(true);
            run(it, re, inside, true, ctx)
        }
        Err(Unsupported) if worst <= LONGEST_PASS => run(it, re, all, groups, ctx),
        _ => Err(too_long(ctx)),
    }
}

/// Run one match that can't be interrupted.
fn run<'t>(
    it: &mut Interp,
    re: &Compiled,
    input: RegexInput<'t, str>,
    groups: bool,
    ctx: &str,
) -> Result<Option<Found<'t>>, Throw> {
    let text = input.haystack();
    let start = Instant::now();
    let span = |m: fancy_regex::Match| (m.start(), m.end());
    let found = if groups {
        re.regex
            .captures_input(input)
            .map(|m| m.map(|caps| Found::new(text, caps.len(), |i| caps.get(i).map(span))))
    } else {
        let m = re.regex.find_input(input);
        m.map(|m| m.map(|m| Found::new(text, 1, |_| Some(span(m)))))
    };
    it.charge_time(start.elapsed())?;
    found.map_err(|_| too_much_backtracking(ctx))
}

/// Run one match of a pattern that backtracks. The engine asks its input for
/// the text at every step, and that is where the clock is looked at.
fn backtrack<'t>(
    it: &mut Interp,
    re: &Compiled,
    text: &'t str,
    from: usize,
    worst_step: u64,
    ctx: &str,
) -> Result<Option<Found<'t>>, Throw> {
    let ticking = Ticking {
        text,
        it: RefCell::new(it),
        left: Cell::new(1),
        every: ((1 << 26) / worst_step.max(1)).clamp(1, 1024) as u32,
        billed: Cell::new(Instant::now()),
        stopped: Cell::new(None),
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let input = RegexInput::new(&ticking).from_pos(from);
        let caps = re.regex.captures_input(input);
        caps.map(|m| m.map(|caps| Found::new(text, caps.len(), |i| caps.get(i))))
    }));
    if let Some(stopped) = ticking.stopped.take() {
        return Err(stopped);
    }
    let found = result.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    ticking.bill()?;
    found.map_err(|_| too_much_backtracking(ctx))
}

/// A text that bills the time between two looks at it, and ends the match when
/// a limit is hit or the host's hook says so. The engine has no way to stop
/// early, so it unwinds; a program that aborts on panic can't be stopped here.
struct Ticking<'a> {
    text: &'a str,
    it: RefCell<&'a mut Interp>,
    /// Looks at the text until the next look at the clock, and how many to
    /// allow each time.
    left: Cell<u32>,
    every: u32,
    billed: Cell<Instant>,
    stopped: Cell<Option<Throw>>,
}

impl Ticking<'_> {
    fn bill(&self) -> Result<(), Throw> {
        let now = Instant::now();
        let took = now - self.billed.replace(now);
        self.it.borrow_mut().charge_time(took)
    }

    #[inline]
    fn tick(&self) {
        match self.left.get() {
            1 => self.look_at_clock(),
            n => self.left.set(n - 1),
        }
    }

    #[cold]
    fn look_at_clock(&self) {
        self.left.set(self.every);
        if self.billed.get().elapsed() < Duration::from_millis(1) {
            return;
        }
        if let Err(t) = self.bill() {
            self.stopped.set(Some(t));
            if cfg!(panic = "unwind") {
                // Doesn't call the panic hook.
                std::panic::resume_unwind(Box::new("stopped"));
            }
        }
    }
}

impl fancy_regex::Input for Ticking<'_> {
    type Match<'t>
        = (usize, usize)
    where
        Self: 't;

    fn len(&self) -> usize {
        self.text.len()
    }
    fn as_bytes(&self) -> &[u8] {
        self.tick();
        self.text.as_bytes()
    }
    fn is_char_boundary(&self, ix: usize) -> bool {
        self.text.is_char_boundary(ix)
    }
    fn is_ascii(&self) -> bool {
        self.text.is_ascii()
    }
    fn prev_codepoint_ix(&self, i: usize) -> usize {
        fancy_regex::Input::prev_codepoint_ix(self.text, i)
    }
    fn make_match(&self, start: usize, end: usize) -> (usize, usize) {
        (start, end)
    }
    fn advance_position(&self, i: usize) -> usize {
        fancy_regex::Input::advance_position(self.text, i)
    }
}

/// A plain pattern as a pair of lazy DFAs, driven from here so that the host's
/// hook can run between two pieces of the text. One finds the end of the
/// leftmost match, the other, going back from there, its start.
struct Scanner {
    regex: lazy::Regex,
    cache: RefCell<lazy::Cache>,
}

/// The text has something that a DFA can't handle: a non-ASCII character, when
/// the pattern has a word boundary.
struct Unsupported;

/// The bytes that the states of each DFA of a [`Scanner`] may take.
const SCANNER_CACHE: usize = 1 << 20;

impl Scanner {
    fn new(source: &str) -> Option<Scanner> {
        let mut plain = String::new();
        // In the syntax of the `regex` crate.
        Expr::parse_tree(source).ok()?.expr.to_str(&mut plain, 0);
        let config = dfa::DFA::config()
            .cache_capacity(SCANNER_CACHE)
            .skip_cache_capacity_check(true)
            .unicode_word_boundary(true);
        let limit = regex_automata::nfa::thompson::Config::new()
            .nfa_size_limit(Some(SIZES[SIZES.len() - 1].part));
        let regex = lazy::Regex::builder()
            .dfa(config)
            .thompson(limit)
            .build(&plain)
            .ok()?;
        Some(Scanner {
            cache: RefCell::new(regex.create_cache()),
            regex,
        })
    }

    /// The bounds of the first match in `text` from byte `from`.
    fn find(
        &self,
        it: &mut Interp,
        text: &str,
        from: usize,
        positions: u64,
    ) -> Result<Result<Option<(usize, usize)>, Unsupported>, Throw> {
        let mut cache = self.cache.borrow_mut();
        let (forward, reverse) = cache.as_parts_mut();
        // A byte that needs a new state takes about as long as in the slowest
        // engine.
        let piece = ((1 << 25) / positions.saturating_mul(20)).clamp(1, 1 << 16) as usize;
        let mut from = from;
        loop {
            let ends = Walk {
                dfa: self.regex.forward(),
                cache: &mut *forward,
                text: text.as_bytes(),
                piece,
            }
            .last_match(it, from, text.len(), false)?;
            let end = match ends {
                Ok(Some(end)) => end,
                Ok(None) => return Ok(Ok(None)),
                Err(Unsupported) => return Ok(Err(Unsupported)),
            };
            let starts = Walk {
                dfa: self.regex.reverse(),
                cache: &mut *reverse,
                text: text.as_bytes(),
                piece,
            }
            .last_match(it, from, end, true)?;
            let start = match starts {
                Ok(start) => start.unwrap_or(end),
                Err(Unsupported) => return Ok(Err(Unsupported)),
            };
            // A match of nothing isn't one in the middle of a character.
            if text.is_char_boundary(start) && text.is_char_boundary(end) {
                return Ok(Ok(Some((start, end))));
            }
            from = end + 1;
            while !text.is_char_boundary(from) {
                from += 1;
            }
        }
    }
}

/// One DFA of a [`Scanner`] going over a text.
struct Walk<'a> {
    dfa: &'a dfa::DFA,
    cache: &'a mut dfa::Cache,
    text: &'a [u8],
    /// How many bytes to do between two bills.
    piece: usize,
}

impl Walk<'_> {
    /// Where the last match ends that the DFA reports on its way through
    /// `text[start..end]`, or, for the reverse one, back through it.
    fn last_match(
        mut self,
        it: &mut Interp,
        start: usize,
        end: usize,
        back: bool,
    ) -> Result<Result<Option<usize>, Unsupported>, Throw> {
        let mut found = None;
        let input = regex_automata::Input::new(self.text).range(start..end);
        let state = if back {
            let input = input.anchored(regex_automata::Anchored::Yes);
            self.dfa.start_state_reverse(self.cache, &input)
        } else {
            self.dfa.start_state_forward(self.cache, &input)
        };
        let Ok(mut state) = state else {
            return Ok(Err(Unsupported));
        };
        let mut done = 0;
        while done < end - start {
            let clock = Instant::now();
            let piece = self.piece.min(end - start - done);
            let more = if back {
                let bytes = (end - done - piece..end - done).rev();
                self.bytes(&mut state, bytes, 1, &mut found)
            } else {
                let bytes = start + done..start + done + piece;
                self.bytes(&mut state, bytes, 0, &mut found)
            };
            it.charge_time(clock.elapsed())?;
            match more {
                Ok(true) => done += piece,
                Ok(false) => return Ok(Ok(found)),
                Err(Unsupported) => return Ok(Err(Unsupported)),
            }
        }
        // A DFA reports a match one byte late, and looks past the end of its
        // range for assertions.
        let (edge, next) = if back {
            (start, start.checked_sub(1))
        } else {
            (end, Some(end))
        };
        let state = match next.and_then(|at| self.text.get(at)) {
            Some(byte) => self.dfa.next_state(self.cache, state, *byte),
            None => self.dfa.next_eoi_state(self.cache, state),
        };
        Ok(match state {
            Ok(state) if state.is_match() => Ok(Some(edge)),
            Ok(state) if state.is_quit() => Err(Unsupported),
            Ok(_) => Ok(found),
            Err(_) => Err(Unsupported),
        })
    }

    /// Go over the bytes at `at`. A match seen on one of them is `offset` past
    /// it. False if no longer match is possible.
    #[inline(always)]
    fn bytes(
        &mut self,
        state: &mut LazyStateID,
        at: impl Iterator<Item = usize>,
        offset: usize,
        found: &mut Option<usize>,
    ) -> Result<bool, Unsupported> {
        for i in at {
            let next = self.dfa.next_state(self.cache, *state, self.text[i]);
            *state = next.map_err(|_| Unsupported)?;
            if state.is_tagged() {
                if state.is_match() {
                    *found = Some(i + offset);
                } else if state.is_dead() {
                    return Ok(false);
                } else if state.is_quit() {
                    return Err(Unsupported);
                }
            }
        }
        Ok(true)
    }
}

fn too_long(ctx: &str) -> Throw {
    throw_classified(
        "eval/contract",
        "MCT001",
        &format!(
            "{ctx}: this pattern could take too long on a text of this size; \
             match shorter pieces of the text, or make the pattern simpler"
        ),
    )
}

fn too_much_backtracking(ctx: &str) -> Throw {
    throw_classified(
        "eval/contract",
        "MCT001",
        &format!("{ctx}: the pattern needs too much backtracking on this text"),
    )
}

/// Clamp `{n}` / `{n,}` / `{n,m}` repeat counts to 255, matching mino's engine
/// (which saturates the count at its 255 clamp). fancy-regex would otherwise
/// reject a count past its own limit and throw, whereas mino treats a huge
/// count as 255. Only rewrites a run of digits immediately inside a `{...}`
/// quantifier; a literal `{abc}` (no digits) is left untouched, staying a
/// literal brace.
fn clamp_repeat_counts(src: &str) -> String {
    let b = src.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'{' {
            // Try to parse `{digits}` or `{digits,}` or `{digits,digits}`.
            if let Some((rewritten, next)) = parse_and_clamp_brace(b, i) {
                out.extend_from_slice(rewritten.as_bytes());
                i = next;
                continue;
            }
        }
        // Copy one raw byte -- multibyte UTF-8 (e.g. `é`) is preserved because
        // only ASCII `{`/digits/`,`/`}` are rewritten.
        out.push(b[i]);
        i += 1;
    }
    // Safe: we only ever splice ASCII into an otherwise-unchanged UTF-8 stream.
    String::from_utf8(out).unwrap_or_else(|_| src.to_string())
}

/// If `b[i..]` opens a numeric `{...}` quantifier, return its clamped text and
/// the index just past the closing `}`; else None (leave the `{` as-is).
fn parse_and_clamp_brace(b: &[u8], i: usize) -> Option<(String, usize)> {
    let mut j = i + 1;
    let lo = read_clamped_uint(b, &mut j)?; // at least one digit required
    let mut result = format!("{{{lo}");
    if b.get(j) == Some(&b',') {
        result.push(',');
        j += 1;
        // Optional upper bound.
        if b.get(j).is_some_and(|c| c.is_ascii_digit()) {
            let hi = read_clamped_uint(b, &mut j)?;
            result.push_str(&hi.to_string());
        }
    }
    if b.get(j) == Some(&b'}') {
        result.push('}');
        Some((result, j + 1))
    } else {
        None
    }
}

/// Read a run of ASCII digits, returning the value clamped to 255. Advances
/// `*j` past the digits. None if no digit is present.
fn read_clamped_uint(b: &[u8], j: &mut usize) -> Option<u32> {
    let start = *j;
    let mut val: u32 = 0;
    while b.get(*j).is_some_and(|c| c.is_ascii_digit()) {
        val = val
            .saturating_mul(10)
            .saturating_add((b[*j] - b'0') as u32)
            .min(255);
        *j += 1;
    }
    if *j == start {
        None
    } else {
        Some(val)
    }
}

fn invalid(ctx: &str) -> Throw {
    throw_classified(
        "eval/contract",
        "MCT001",
        &format!("{ctx}: invalid regex pattern"),
    )
}

fn bad_pattern(ctx: &str) -> Throw {
    throw_classified(
        "eval/type",
        "MTY001",
        &format!("{ctx}: first argument must be a pattern (regex or string)"),
    )
}

/// The value of a match: a plain string when the pattern has NO groups, or
/// `[whole g1 g2 ...]` (nil for unmatched groups) when it does. Ports
/// `match_vector` + the groupless branch.
pub fn match_result(found: &Found) -> Value {
    let text = |i| match found.get(i) {
        Some(s) => Value::Str(Gc::new(s.to_string())),
        None => Value::Nil,
    };
    match found.groups() {
        0 => text(0),
        n => Value::Vector(Gc::new(PVec::from_vec((0..=n).map(text).collect()))),
    }
}

/// `(re-pattern s)` -- compile a regex from a string (no-op on an existing
/// regex). Storage only; the actual regex compile happens at match time, so
/// even a pattern mino would reject is stored here without error.
pub fn re_pattern(_it: &mut Interp, args: &[Value]) -> Result<Value, Throw> {
    match args {
        [v @ Value::Regex(_)] => Ok(v.clone()),
        [Value::Str(s)] => {
            work::afford(s.len() as u64, 0)?;
            Ok(Value::Regex(Gc::new(RegexVal::new((**s).clone()))))
        }
        [_] => Err(throw_classified(
            "eval/type",
            "MTY001",
            "re-pattern: argument must be a string or regex",
        )),
        _ => Err(throw_classified(
            "eval/arity",
            "MAR001",
            "re-pattern requires one argument",
        )),
    }
}

/// `(re-find pattern text)` -- first match. Returns the matched string (no
/// groups), `[whole g1 g2 ...]` (groups), or nil. `(re-find re nil)` is nil.
pub fn re_find(it: &mut Interp, args: &[Value]) -> Result<Value, Throw> {
    let (pat, text) = two_args(args, "re-find")?;
    if pattern_source(pat).is_none() {
        return Err(bad_pattern("re-find"));
    }
    let text = match text {
        Value::Nil => return Ok(Value::Nil),
        Value::Str(s) => s.as_str(),
        _ => return Err(second_arg_string("re-find")),
    };
    let re = compile(it, pat, "re-find")?;
    match find(it, &re, text, 0, true, "re-find")? {
        Some(caps) => Ok(match_result(&caps)),
        None => Ok(Value::Nil),
    }
}

/// `(re-matches pattern text)` -- like re-find but the WHOLE string must
/// match. Returns the whole-match string (no groups), `[whole g1 ...]`
/// (groups), or nil.
pub fn re_matches(it: &mut Interp, args: &[Value]) -> Result<Value, Throw> {
    let (pat, text) = two_args(args, "re-matches")?;
    let src = match pattern_source(pat) {
        Some(s) => s,
        None => return Err(bad_pattern("re-matches")),
    };
    let text = match text {
        Value::Nil => return Ok(Value::Nil),
        Value::Str(s) => s.as_str(),
        _ => return Err(second_arg_string("re-matches")),
    };
    // Anchor to the whole string with \A...\z so the backtracker satisfies the
    // end anchor (fancy-regex is leftmost, not longest). `(?:...)` keeps group
    // numbering. Reject the unsupported constructs first (they'd be masked by
    // the wrapping otherwise).
    if uses_unsupported(src) {
        return Err(invalid("re-matches"));
    }
    let anchored = format!(r"\A(?:{})\z", clamp_repeat_counts(src));
    let re = compile_source(it, anchored, "re-matches")?;
    match find(it, &re, text, 0, true, "re-matches")? {
        Some(caps) => Ok(match_result(&caps)),
        None => Ok(Value::Nil),
    }
}

/// `(re-find-from pattern text byte-start)` -- like re-find but starting the
/// scan at byte index `byte-start`; reports `[match abs-start abs-end]` (byte
/// offsets into the full text) or nil. Backs `re-seq` and `re-matcher` in
/// core.clj so they advance by real match position (and can represent a
/// zero-width match). Ports `prim_re_find_from`.
pub fn re_find_from(it: &mut Interp, args: &[Value]) -> Result<Value, Throw> {
    if args.len() != 3 {
        return Err(throw_classified(
            "eval/arity",
            "MAR001",
            "re-find-from requires three arguments",
        ));
    }
    let pat = &args[0];
    if pattern_source(pat).is_none() {
        return Err(bad_pattern("re-find-from"));
    }
    let text = match &args[1] {
        Value::Nil => return Ok(Value::Nil),
        Value::Str(s) => s.as_str(),
        _ => return Err(second_arg_string("re-find-from")),
    };
    let byte_start = match &args[2] {
        Value::Int(n) => *n,
        _ => {
            return Err(throw_classified(
                "eval/type",
                "MTY001",
                "re-find-from: start must be an integer",
            ))
        }
    };
    if byte_start < 0 || byte_start as usize > text.len() {
        return Ok(Value::Nil);
    }
    let mut start = byte_start as usize;
    // `re-seq` goes on one byte after a match of nothing, and that can be in the
    // middle of a character.
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let re = compile(it, pat, "re-find-from")?;
    match find(it, &re, text, start, true, "re-find-from")? {
        None => Ok(Value::Nil),
        Some(caps) => {
            let (start, end) = caps.bounds();
            let matched = match_result(&caps);
            let items = vec![matched, Value::Int(start as i64), Value::Int(end as i64)];
            Ok(Value::Vector(Gc::new(PVec::from_vec(items))))
        }
    }
}

fn two_args<'a>(args: &'a [Value], name: &str) -> Result<(&'a Value, &'a Value), Throw> {
    match args {
        [a, b] => Ok((a, b)),
        _ => Err(throw_classified(
            "eval/arity",
            "MAR001",
            &format!("{name} requires two arguments"),
        )),
    }
}

fn second_arg_string(name: &str) -> Throw {
    throw_classified(
        "eval/type",
        "MTY001",
        &format!("{name}: second argument must be a string"),
    )
}

#[cfg(test)]
mod tests {
    use crate::eval::Interp;
    use crate::printer::print_str;

    fn ev(src: &str) -> String {
        let mut it = Interp::new();
        print_str(&it.eval_str(src).unwrap())
    }

    /// All the ways to run a pattern find the same first match, with the same
    /// groups, as the regex crate does on its own.
    #[test]
    fn every_engine_finds_the_same_match() {
        let atoms = [
            "a",
            "b",
            "é",
            "ab",
            ".",
            "\\w",
            "\\W",
            "[^a]",
            "\\b",
            "\\B",
            "^",
            "$",
            "(?m)^",
            "(?m)$",
            "(a|ab)",
            "(b*)",
            "(?:a|bé)",
            "(.)(.)?",
            "a?",
            "(?i)B",
            "(a)\\1",
            "(?=b)",
            "(?!a)",
            "x{2}",
        ];
        let repeats = ["", "", "", "*", "+", "?", "*?", "{2}", "{1,3}", "{2,}"];
        let pieces = ["a", "b", "é", "B", "x", " ", "\n", "漢"];
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut pick = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let mut it = Interp::new();
        // With a limit set, or it wouldn't scan or tick.
        it.limits.steps = Some(u64::MAX);
        let (mut scanned, mut ticked) = (0, 0);
        for _ in 0..3000 {
            let source: String = (0..=pick(4))
                .map(|_| match pick(5) {
                    0 => format!("|{}", atoms[pick(atoms.len())]),
                    _ => format!(
                        "(?:{}){}",
                        atoms[pick(atoms.len())],
                        repeats[pick(repeats.len())]
                    ),
                })
                .collect();
            let text: String = (0..pick(12)).map(|_| pieces[pick(pieces.len())]).collect();
            let mut from = pick(text.len() + 1);
            while !text.is_char_boundary(from) {
                from -= 1;
            }
            let Ok(re) = super::compile_source(&mut it, source.clone(), "test") else {
                continue;
            };
            let right = re.regex.captures_from_pos(&text, from).unwrap();
            let right: Option<Vec<_>> = right.map(|c| {
                (0..c.len())
                    .map(|i| c.get(i).map(|m| (m.start(), m.end())))
                    .collect()
            });
            let context = || format!("{source:?} on {text:?} from {from}");
            if re.shape.plain {
                let scanner = re.scanner().unwrap();
                let found = scanner.find(&mut it, &text, from, re.shape.positions);
                if let Ok(Ok(found)) = found {
                    scanned += 1;
                    assert_eq!(found, right.as_ref().and_then(|r| r[0]), "{}", context());
                    let Some((start, end)) = found else { continue };
                    let inside = fancy_regex::RegexInput::new(text.as_str());
                    let inside = inside.range(start..end).anchored(true);
                    let found = super::run(&mut it, &re, inside, true, "test");
                    let found = found.ok().flatten().map(|f| f.spans);
                    assert_eq!(found, right, "{}", context());
                }
            } else {
                ticked += 1;
                let found = super::backtrack(&mut it, &re, &text, from, 1, "test");
                let found = found.ok().unwrap().map(|f| f.spans);
                assert_eq!(found, right, "{}", context());
            }
        }
        assert!(scanned > 1000 && ticked > 200, "{scanned} {ticked}");
    }

    #[test]
    fn re_find_no_group_returns_string() {
        // Verified: mino `(re-find #"\d+" "a12b")` => "12".
        assert_eq!(ev(r#"(re-find #"\d+" "a12b")"#), "\"12\"");
    }

    #[test]
    fn re_find_with_groups_returns_vector() {
        // Verified: mino => ["12-34" "12" "34"].
        assert_eq!(
            ev(r#"(re-find #"(\d+)-(\d+)" "12-34")"#),
            "[\"12-34\" \"12\" \"34\"]"
        );
    }

    #[test]
    fn re_matches_nil_on_partial() {
        // Verified: mino `(re-matches #"\d+" "abc")` => nil; partial => nil.
        assert_eq!(ev(r#"(re-matches #"\d+" "abc")"#), "nil");
        assert_eq!(ev(r#"(re-matches #"\d+" "123abc")"#), "nil");
        assert_eq!(ev(r#"(re-matches #"\d+" "12345")"#), "\"12345\"");
    }

    #[test]
    fn re_matches_groups_vector() {
        // Verified: mino => ["a/b" "a" "b"].
        assert_eq!(
            ev(r#"(re-matches #"(.+)/(.+)" "a/b")"#),
            "[\"a/b\" \"a\" \"b\"]"
        );
    }

    #[test]
    fn re_seq_multiple_matches() {
        // Verified: mino `(count (re-seq #"\d+" "1 2 33 444"))` => 4.
        assert_eq!(ev(r#"(count (re-seq #"\d+" "1 2 33 444"))"#), "4");
    }

    #[test]
    fn re_seq_steps_over_whole_characters() {
        assert_eq!(ev(r#"(vec (re-seq #"(?! )" "aé漢"))"#), r#"["" "" "" ""]"#);
        assert_eq!(ev(r#"(vec (re-seq #"b*" "éb"))"#), r#"["" "b" ""]"#);
    }

    #[test]
    fn backreference_supported() {
        // fancy-regex backrefs; verified mino => ["aaaa" "aa"].
        assert_eq!(ev(r#"(re-find #"(a+)\1" "aaaa")"#), "[\"aaaa\" \"aa\"]");
    }

    #[test]
    fn lookahead_supported_lookbehind_and_scoped_flags_rejected() {
        let mut it = Interp::new();
        // Lookahead now works (mino 9c65bb50): a zero-width positive lookahead.
        assert_eq!(ev(r#"(re-find #"a(?=b)" "ab")"#), "\"a\"");
        // Lookbehind and scoped flag groups still throw MCT001.
        for e in [
            r#"(re-find #"(?<=a)b" "ab")"#,
            r#"(re-find #"(?i:foo)" "FOO")"#,
        ] {
            assert!(it.eval_str(e).is_err(), "expected throw: {e}");
        }
    }

    #[test]
    fn regex_split_and_replace_match_binary() {
        // Verified against the mino binary.
        assert_eq!(
            ev("(clojure.string/split \"a1b2c\" #\"\\d\")"),
            "[\"a\" \"b\" \"c\"]"
        );
        assert_eq!(
            ev("(clojure.string/split \"abc\" #\"\")"),
            "[\"a\" \"b\" \"c\"]"
        );
        assert_eq!(
            ev("(clojure.string/split \"abc\" #\"\" 2)"),
            "[\"a\" \"bc\"]"
        );
        assert_eq!(
            ev("(clojure.string/split \"abc\" #\"x*y?\")"),
            "[\"a\" \"b\" \"c\"]"
        );
        assert_eq!(
            ev("(clojure.string/split \",,a,,\" #\",\")"),
            "[\"\" \"\" \"a\"]"
        );
        assert_eq!(
            ev("(clojure.string/split \",,a,,\" #\",\" -1)"),
            "[\"\" \"\" \"a\" \"\" \"\"]"
        );
        // replace: all matches; $N template; fn replacement; zero-width.
        assert_eq!(
            ev("(clojure.string/replace \"a1b2\" #\"\\d\" \"X\")"),
            "\"aXbX\""
        );
        assert_eq!(
            ev("(clojure.string/replace \"Hello\" #\"(\\w)\" \"[$1]\")"),
            "\"[H][e][l][l][o]\""
        );
        assert_eq!(
            ev("(clojure.string/replace \"a1b2\" #\"(\\w)(\\d)\" \"$2$1\")"),
            "\"1a2b\""
        );
        assert_eq!(
            ev("(clojure.string/replace \"abc\" #\"x*\" \"-\")"),
            "\"-a-b-c-\""
        );
        assert_eq!(
            ev("(clojure.string/replace \"a-bb\" #\"\\w+\" (fn [m] (str \"<\" m \">\")))"),
            "\"<a>-<bb>\""
        );
        assert_eq!(
            ev("(clojure.string/replace-first \"hello\" #\"l\" \"L\")"),
            "\"heLlo\""
        );
        assert_eq!(
            ev("(clojure.string/replace-first \"hello\" #\"(l)\" \"[$1]\")"),
            "\"he[l]lo\""
        );
    }

    #[test]
    fn regex_split_missing_group_throws() {
        // $N past the group count throws MCT001 (verified: mino).
        let mut it = Interp::new();
        assert!(it
            .eval_str("(clojure.string/replace \"Ax\" #\"A\" \"$1x\")")
            .is_err());
    }

    #[test]
    fn regex_literal_roundtrips() {
        // `ev` prints the pr-str/str RESULT string, so quotes/backslashes are
        // escaped once more. Verified against mino:
        //   mino -e '(pr-str #"a\d+")' => "#\"a\\d+\""
        //   mino -e '(str #"a\d+")'    => "a\\d+"
        // Regex source is the 4 chars: a \ d +.
        let mut it = Interp::new();
        let pr = it.eval_str("(pr-str #\"a\\d+\")").unwrap();
        assert_eq!(print_str(&pr), "\"#\\\"a\\\\d+\\\"\"");
        let s = it.eval_str("(str #\"a\\d+\")").unwrap();
        assert_eq!(print_str(&s), "\"a\\\\d+\"");
    }
}
