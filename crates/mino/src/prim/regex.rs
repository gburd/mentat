//! Regex primitives. Ports the FOUR C prims in `src/prim/regex.c`
//! (`re-pattern`, `re-find`, `re-matches`, `re-find-from`); `re-seq`,
//! `re-matcher`, `re-groups`, and the matcher-aware `re-find` arity live in
//! `resources/core.clj` on top of these, exactly as in mino. `re-seq` works
//! (its `lazy-seq` is evaluated eagerly).
//!
//! ENGINE: the `regex` crate's `meta::Regex` for the patterns that it can run,
//! and `fancy-regex` for the others, because mino's bundled engine supports
//! BACKREFERENCES (`(a+)\1`, `(\w)\1`), which the first cannot express. Both
//! read a pattern as `fancy-regex` parses it. That is a backtracking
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
use crate::prim::regex_cost::{define_once, levels, recurs_in_place, Cost};
use crate::prim::regex_vm::Vm;
use crate::value::{RegexVal, Value};
use crate::work;
use fancy_regex::{CompileError, Expr, LookAround, Regex, RegexInput};
use gc::Gc;
use regex_automata::hybrid::{dfa, regex as lazy, LazyStateID};
use regex_automata::meta;
use std::cell::{Cell, OnceCell, RefCell};
use std::ops::Range;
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

/// How many times the heap limit backtracking may keep: as much as the values of a script.
const KEPT: u64 = 4;

/// How many patterns an interpreter keeps compiled, if they fit in the heap
/// limit.
const CACHED: usize = 8;

/// The patterns compiled last, the most recent at the end. Nothing else keeps one while a
/// script's function runs, or a function that `replace` calls for a match could use
/// `replace` with the next pattern, and so on, until the memory is gone.
#[derive(Default)]
pub struct Cache(Vec<Rc<Compiled>>);

impl Cache {
    /// Drop patterns, the oldest first, until there is room in `heap` for what is left and
    /// for `used`, which stays.
    fn trim(&mut self, used: &Compiled, heap: u64) {
        let over = |cache: &[Rc<Compiled>]| {
            let sizes = cache.iter().map(|c| c.size());
            cache.len() > CACHED || sizes.fold(0, u64::saturating_add) > heap
        };
        while over(&self.0) {
            let Some(oldest) = self.0.iter().position(|c| !std::ptr::eq(&**c, used)) else {
                break;
            };
            self.0.remove(oldest);
        }
    }
}

/// A compiled pattern.
pub struct Compiled {
    source: String,
    /// See [`levels`].
    levels: usize,
    cost: Cost,
    engine: Engine,
    /// The most bytes that a match with it can have kept for the next one.
    kept: Cell<u64>,
    /// See [`long_pass`]. Each is made when first needed; `None` if it can't be.
    scanner: OnceCell<Option<Scanner>>,
    vm: OnceCell<Option<Vm>>,
}

impl Compiled {
    /// Its share of the heap limit: as much of it as [`compile_new`] and [`find`] allow.
    fn size(&self) -> u64 {
        self.cost.memory.saturating_add(self.kept.get() / KEPT)
    }
}

enum Engine {
    Plain(meta::Regex),
    Backtracking(Regex),
}

/// The most time a match may go on when nothing can stop it in the meantime.
const LONGEST_PASS: u64 = 6 * work::ONE_OPERATION;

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
    let heap = it.limits.heap_bytes.unwrap_or(u64::MAX);
    let cache = &mut it.regexes.0;
    let compiled = match cache.iter().position(|c| c.source == source) {
        Some(i) => cache.remove(i),
        None => Rc::new(compile_new(it, source, heap, ctx)?),
    };
    it.regexes.0.push(compiled.clone());
    it.regexes.trim(&compiled, heap);
    Ok(compiled)
}

/// The most stack that one level of a script's calls takes, and that compiling takes for
/// each of the [`levels`] of a pattern.
const STACK: (usize, usize) = match cfg!(debug_assertions) {
    true => (3200, 14 << 10),
    false => (750, 2 << 10),
};

/// The levels that a pattern may have here. The script and the pattern share the stack,
/// and so the `depth` limit, which is 1000 for an interpreter without one.
fn levels_left(it: &Interp) -> usize {
    let calls = it.limits.depth.unwrap_or(1000).saturating_sub(it.depth);
    calls as usize * STACK.0 / STACK.1
}

/// An error if the stack doesn't have room to compile a pattern of `levels` levels.
fn check_levels(it: &mut Interp, levels: usize, ctx: &str) -> Result<(), Throw> {
    if levels > levels_left(it) {
        return Err(too_deep(ctx));
    }
    it.check_stack(levels * STACK.1)
}

fn compile_new(it: &mut Interp, source: String, heap: u64, ctx: &str) -> Result<Compiled, Throw> {
    // Parsing takes memory in proportion to the source.
    if 200 * source.len() as u64 > heap {
        return Err(too_large(ctx));
    }
    // The parser takes about as much stack for each parenthesis, and allows 63 of them
    // inside each other. That isn't part of the limit.
    it.check_stack(source.matches('(').count().min(63) * STACK.1)?;
    let most = levels_left(it);
    let start = Instant::now();
    let tree = Expr::parse_tree(&source).map(|mut tree| {
        define_once(&mut tree.expr);
        (levels(&tree.expr, most), tree)
    });
    it.charge_time(start.elapsed())?;
    let (levels, tree) = tree.map_err(|_| invalid(ctx))?;
    check_levels(it, levels, ctx)?;
    // `uses_unsupported` doesn't see one with a space in it, as in `(?x)( ?<=a)`. Going
    // back in the text fails at its start without a look at it, and can take long.
    let behind = |expr: &Expr| {
        use LookAround::{LookBehind, LookBehindNeg};
        matches!(expr, Expr::LookAround(_, LookBehind | LookBehindNeg))
    };
    let start = Instant::now();
    let refused = tree.expr.has_descendant_or_self(behind)
        || tree.contains_subroutines && recurs_in_place(&tree.expr);
    it.charge_time(start.elapsed())?;
    if refused {
        return Err(invalid(ctx));
    }
    let start = Instant::now();
    let cost = Cost::new(&source, &tree.expr);
    drop(tree);
    it.charge_time(start.elapsed())?;
    if cost.memory > heap {
        return Err(too_large(ctx));
    }
    let start = Instant::now();
    let engine = build(&source, &cost, ctx);
    it.charge_time(start.elapsed())?;
    Ok(Compiled {
        engine: engine?,
        source,
        levels,
        cost,
        kept: Cell::new(0),
        scanner: OnceCell::new(),
        vm: OnceCell::new(),
    })
}

fn build(source: &str, cost: &Cost, ctx: &str) -> Result<Engine, Throw> {
    if let Some(plain) = &cost.plain {
        return match meta::Regex::new(plain) {
            Ok(regex) => Ok(Engine::Plain(regex)),
            Err(e) if e.size_limit().is_some() => Err(too_large(ctx)),
            Err(_) => Err(invalid(ctx)),
        };
    }
    if cost.comparing() > LONGEST_PASS {
        return Err(too_slow(ctx));
    }
    let regex = fancy_regex::RegexBuilder::new(source)
        .optimize(cost.optimize)
        // Calls are compiled in place, and that can double the size again and again.
        .max_prog_size(10_000)
        // Its default, 2 MB, if that isn't too much for all of them.
        .delegate_dfa_size_limit((2 << 20).min((32 << 20) / cost.parts.max(1) as usize))
        // Its default, a million, if that isn't too many.
        .backtrack_limit(cost.branches(LONGEST_PASS).min(1_000_000))
        .build();
    match regex {
        Ok(regex) => Ok(Engine::Backtracking(regex)),
        Err(fancy_regex::Error::CompileError(e)) => match *e {
            CompileError::PatternTooComplex => Err(too_large(ctx)),
            CompileError::InnerError(e) if e.size_limit().is_some() => Err(too_large(ctx)),
            _ => Err(invalid(ctx)),
        },
        Err(_) => Err(invalid(ctx)),
    }
}

/// Where a match or a group is.
type Span = (usize, usize);

/// A match: where it and its groups are in the text.
pub struct Found<'t> {
    text: &'t str,
    /// The whole match, then each group that took part.
    spans: Vec<Option<Span>>,
}

impl<'t> Found<'t> {
    /// The bounds of the whole match.
    pub fn bounds(&self) -> Span {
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
/// the meantime, and the engines can't be interrupted, so each gets only what it
/// finishes in time whatever the text is.
pub fn find<'t>(
    it: &mut Interp,
    re: &Compiled,
    text: &'t str,
    from: usize,
    groups: bool,
    ctx: &str,
) -> Result<Option<Found<'t>>, Throw> {
    let range = from..text.len();
    let spans = match &re.engine {
        Engine::Plain(regex) => {
            let groups = groups && re.cost.groups() > 0 || re.cost.hoisted;
            if re.cost.pass(range.len()) <= work::ONE_OPERATION {
                pass(it, re, regex, text, range, groups)?
            } else {
                long_pass(it, re, regex, text, from, groups, ctx)?
            }
        }
        Engine::Backtracking(regex) => {
            let limited = it.limits.steps.is_some() || it.check_hook.is_some();
            let step = re.cost.step(range.len());
            if limited && step > LONGEST_PASS {
                return Err(too_slow(ctx));
            }
            let stack = re.cost.stack(range.len());
            re.kept.set(re.kept.get().max(stack));
            if let Some(heap) = it.limits.heap_bytes {
                if stack / KEPT > heap {
                    return Err(too_large(ctx));
                }
                it.regexes.trim(re, heap);
            }
            backtrack(it, regex, text, from, step, ctx)?
        }
    };
    Ok(spans.map(|mut spans| {
        if re.cost.hoisted {
            spans.remove(0);
        }
        Found { text, spans }
    }))
}

/// The parts of [`Found::spans`], if there is a match.
pub(super) type Spans = Option<Vec<Option<Span>>>;

/// Run one match of a plain pattern. It can't be interrupted.
fn pass(
    it: &mut Interp,
    re: &Compiled,
    regex: &meta::Regex,
    text: &str,
    range: Range<usize>,
    groups: bool,
) -> Result<Spans, Throw> {
    let start = Instant::now();
    let input = regex_automata::Input::new(text).range(range);
    let spans = if groups {
        let mut found = regex.create_captures();
        regex.search_captures(&input, &mut found);
        // This crate leaves out the last group of `a(b){0}`.
        let span = |i| found.get_group(i).map(|span| (span.start, span.end));
        let spans = || (0..=re.cost.groups()).map(span).collect();
        found.is_match().then(spans)
    } else {
        regex
            .search(&input)
            .map(|m| vec![Some((m.start(), m.end()))])
    };
    it.charge_time(start.elapsed())?;
    Ok(spans)
}

/// [`pass`] for a text that could take long in one piece. The [`Scanner`] is fast,
/// but doesn't know the groups, and gives up on some texts. The `regex` crate then
/// often finds a faster way, so it gets what it finishes in time whatever the text
/// is. The [`Vm`] does the rest. It can stop anywhere, so no plain pattern is
/// refused for the length of a text.
fn long_pass(
    it: &mut Interp,
    re: &Compiled,
    regex: &meta::Regex,
    text: &str,
    from: usize,
    groups: bool,
    ctx: &str,
) -> Result<Spans, Throw> {
    let found = match make(it, re, &re.scanner, Scanner::new, ctx)? {
        Some(scanner) => scanner.find(it, text, from, re.cost.new_state())?,
        None => Err(Unsupported),
    };
    // Where to look for the match with its groups. They are inside it.
    let range = match found {
        Ok(None) => return Ok(None),
        Ok(Some(span)) if !groups => return Ok(Some(vec![Some(span)])),
        Ok(Some((start, end))) => start..end,
        Err(Unsupported) => from..text.len(),
    };
    if re.cost.pass(range.len()) <= LONGEST_PASS {
        return pass(it, re, regex, text, range, groups);
    }
    let vm = make(it, re, &re.vm, Vm::new, ctx)?.ok_or_else(|| invalid(ctx))?;
    let mut spans = vm.find(it, text, range)?;
    if let Some(spans) = &mut spans {
        spans.resize(re.cost.groups() + 1, None);
    }
    Ok(spans)
}

/// What `new` makes of a plain pattern, the first time that it is needed.
fn make<'a, T>(
    it: &mut Interp,
    re: &Compiled,
    made: &'a OnceCell<Option<T>>,
    new: fn(&str) -> Option<T>,
    ctx: &str,
) -> Result<Option<&'a T>, Throw> {
    if made.get().is_none() {
        // The pattern can have been compiled by a script that was less deep.
        check_levels(it, re.levels, ctx)?;
        let start = Instant::now();
        made.get_or_init(|| new(re.cost.plain.as_deref().unwrap_or_default()));
        it.charge_time(start.elapsed())?;
    }
    Ok(made.get().and_then(Option::as_ref))
}

/// Run one match of a pattern that backtracks. The engine asks its input for
/// the text at every step, and that is where the clock is looked at.
fn backtrack(
    it: &mut Interp,
    regex: &Regex,
    text: &str,
    from: usize,
    step: u64,
    ctx: &str,
) -> Result<Spans, Throw> {
    let ticking = Ticking {
        text,
        it: RefCell::new(it),
        left: Cell::new(1),
        every: (LONGEST_PASS / step.max(1)).clamp(1, 1024) as u32,
        billed: Cell::new(Instant::now()),
        stopped: Cell::new(None),
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let found = regex.captures_input(RegexInput::new(&ticking).from_pos(from));
        found.map(|found| found.map(|found| (0..found.len()).map(|i| found.get(i)).collect()))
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

    // At the end of the text it asks for nothing else.
    fn len(&self) -> usize {
        self.tick();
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

impl Scanner {
    fn new(plain: &str) -> Option<Scanner> {
        let config = dfa::DFA::config()
            .skip_cache_capacity_check(true)
            .unicode_word_boundary(true);
        let regex = lazy::Regex::builder().dfa(config).build(plain).ok()?;
        Some(Scanner {
            cache: RefCell::new(regex.create_cache()),
            regex,
        })
    }

    /// The bounds of the first match in `text` from byte `from`. A byte can take
    /// `slowest` nanoseconds if it needs a new state.
    fn find(
        &self,
        it: &mut Interp,
        text: &str,
        from: usize,
        slowest: u64,
    ) -> Result<Result<Option<Span>, Unsupported>, Throw> {
        let mut cache = self.cache.borrow_mut();
        let (forward, reverse) = cache.as_parts_mut();
        let piece = ((1 << 25) / slowest.max(1)).clamp(1, 1 << 16) as usize;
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
        Ok(match starts {
            Ok(Some(start)) => Ok(Some((start, end))),
            _ => Err(Unsupported),
        })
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

fn too_slow(ctx: &str) -> Throw {
    throw_classified(
        "eval/contract",
        "MCT001",
        &format!(
            "{ctx}: this pattern is too slow: it could take more than {} s, for itself or on a \
             text of this size, without a chance to cancel it; match shorter pieces of the text, \
             or make the pattern simpler",
            LONGEST_PASS / 1_000_000_000
        ),
    )
}

fn too_large(ctx: &str) -> Throw {
    throw_classified(
        "eval/contract",
        "MCT001",
        &format!(
            "{ctx}: this pattern is too large: it could take more memory than the heap limit \
             allows, for itself or on a text of this size; repeat less, or use smaller \
             classes, such as [0-9A-Za-z_] for \\w"
        ),
    )
}

fn too_deep(ctx: &str) -> Throw {
    throw_classified(
        "eval/contract",
        "MCT001",
        &format!(
            "{ctx}: this pattern is nested too deeply, counting the groups that it calls, for what \
             the script leaves of its depth limit; nest less, or match in a function that is \
             called less deeply"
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
    /// groups, as the two crates do on their own.
    #[test]
    fn every_engine_finds_the_same_match() {
        use super::{Engine, Spans};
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
            "(?=.\\w)",
            "(?!a)",
            "x{2}",
            "(?(DEFINE)(b))",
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
        let (mut scanned, mut hoisted, mut ticked) = (0, 0, 0);
        for _ in 0..3000 {
            let mut source: String = (0..=pick(4))
                .map(|_| match pick(5) {
                    0 => format!("|{}", atoms[pick(atoms.len())]),
                    _ => format!(
                        "(?:{}){}",
                        atoms[pick(atoms.len())],
                        repeats[pick(repeats.len())]
                    ),
                })
                .collect();
            if pick(8) == 0 {
                source = format!("(?:{source})(?=b|(é))");
            }
            let text: String = (0..pick(40)).map(|_| pieces[pick(pieces.len())]).collect();
            let mut from = pick(text.len() + 1);
            while !text.is_char_boundary(from) {
                from -= 1;
            }
            let Ok(re) = super::compile_source(&mut it, source.clone(), "test") else {
                continue;
            };
            let context = || format!("{source:?} on {text:?} from {from}");
            let from_fancy = |regex: &fancy_regex::Regex| -> Spans {
                let found = regex.captures_from_pos(&text, from).unwrap()?;
                let span = |i| {
                    found
                        .get(i)
                        .map(|m: fancy_regex::Match| (m.start(), m.end()))
                };
                Some((0..found.len()).map(span).collect())
            };
            let end = text.len();
            match &re.engine {
                Engine::Plain(regex) => {
                    let found = super::pass(&mut it, &re, regex, &text, from..end, true);
                    let right = found.ok().unwrap();
                    let bounds = right.as_ref().and_then(|spans| spans[0]);
                    if re.cost.hoisted {
                        hoisted += 1;
                        let without = |mut spans: Vec<_>| {
                            spans.remove(0);
                            spans
                        };
                        let fancy = fancy_regex::Regex::new(&source).unwrap();
                        let fancy = from_fancy(&fancy);
                        assert_eq!(right.clone().map(without), fancy, "{}", context());
                    } else {
                        // The rewriting of `fancy-regex` gets `(a+?)*` wrong.
                        let mut builder = fancy_regex::RegexBuilder::new(&source);
                        let fancy = from_fancy(&builder.optimize(false).build().unwrap());
                        assert_eq!(right, fancy, "{}", context());
                    }
                    let scanner = super::Scanner::new(re.cost.plain.as_ref().unwrap()).unwrap();
                    if let Ok(Ok(found)) = scanner.find(&mut it, &text, from, 20) {
                        scanned += 1;
                        assert_eq!(found, bounds, "{}", context());
                        if let Some((start, end)) = found {
                            let found = super::pass(&mut it, &re, regex, &text, start..end, true);
                            assert_eq!(found.ok().unwrap(), right, "{}", context());
                        }
                    }
                    let vm = super::Vm::new(re.cost.plain.as_ref().unwrap()).unwrap();
                    // Twice, to have the threads of a search left behind, and then only
                    // over the match.
                    for range in [Some((from, end)), Some((from, end)), bounds] {
                        let Some((start, end)) = range else { continue };
                        let mut found = vm.find(&mut it, &text, start..end);
                        if let Ok(Some(spans)) = &mut found {
                            spans.resize(re.cost.groups() + 1, None);
                        }
                        assert_eq!(found.ok().unwrap(), right, "{}", context());
                    }
                }
                Engine::Backtracking(regex) => {
                    ticked += 1;
                    let found =
                        super::backtrack(&mut it, regex, &text, from, super::LONGEST_PASS, "test");
                    assert_eq!(found.ok().unwrap(), from_fancy(regex), "{}", context());
                }
            }
        }
        let counts = [scanned, hoisted, ticked];
        assert!(counts.iter().all(|n| *n > 50), "{counts:?}");
    }

    /// A group that is repeated no times is still a group, also as the last one.
    #[test]
    fn a_group_that_never_runs_is_nil() {
        assert_eq!(ev(r#"(re-find #"(a)(b){0}" "ab")"#), r#"["a" "a" nil]"#);
        assert_eq!(ev(r#"(re-find #"(b){0}a(?=b)" "ab")"#), r#"["a" nil]"#);
    }

    /// A group that can call itself where it starts is an error, and one that takes text
    /// first isn't.
    #[test]
    fn a_group_can_not_call_itself_where_it_starts() {
        let refused = |source| {
            let tree = fancy_regex::Expr::parse_tree(source).unwrap();
            super::recurs_in_place(&tree.expr)
        };
        for source in [
            r"(\g<1>?a)",
            r"((\g<1>?)a)",
            r"(?=a)(()()(\g<1>?){2,})*$",
            r"(a*(?=b)(?:x|(?>\g<1>)))",
            r"(a?\g<2>b)(b?\g<1>?)",
            r"(?:a|)\g<0>?",
            r"((?((?=a))(\g<1>?)b|c))",
        ] {
            assert!(refused(source), "{source}");
        }
        for source in [
            r"(\((?:[^()]++|\g<1>)*\))",
            r"(a(\g<1>?)b)",
            r"((?:x|y)(\g<1>?)){2,}",
            r"(a|b)(\1\g<2>?)",
            r"(a\g<2>?)(b\g<1>?)",
            r"(?(DEFINE)(x(\g<1>?)))a",
            r"(a)\g<1>\g<1>",
            r"(c)?((?(1)a|b)(\g<2>?))",
        ] {
            assert!(!refused(source), "{source}");
        }
        assert!(Interp::new()
            .eval_str(r#"(re-find #"((\g<1>?)a)(?!z)" "aaaa")"#)
            .is_err());
    }

    /// A definition matches nothing, however often it is repeated.
    #[test]
    fn a_definition_matches_nothing() {
        for (source, text, found) in [
            (r"a(?(DEFINE)x)*b", "aab", r#""ab""#),
            (
                r"(a)(?(DEFINE)(?<w>\w+))(?(DEFINE)x){2}+(b)",
                "aab",
                r#"["ab" "a" nil "b"]"#,
            ),
            (
                r"(?(DEFINE)(?<w>\w+))(-)\g<w>",
                "a-bc",
                r#"["-bc" "bc" nil]"#,
            ),
        ] {
            assert_eq!(ev(&format!("(re-find #\"{source}\" \"{text}\")")), found);
        }
    }

    /// An interpreter keeps a few patterns compiled, and only as much of them, with
    /// what they need to run again, as fits in its heap limit.
    #[test]
    fn few_patterns_stay_compiled() {
        let mut it = Interp::new();
        for i in 0..20 {
            it.eval_str(&format!("(re-find #\"a{i}\" \"a\")")).unwrap();
        }
        assert_eq!(it.regexes.0.len(), super::CACHED);
        it.limits.heap_bytes = Some(64 << 20);
        // Each of these takes 36 MB by estimate.
        for i in 0..3 {
            it.eval_str(&format!("(re-find #\"\\w{{200}}{i}\" \"a\")"))
                .unwrap();
        }
        assert_eq!(it.regexes.0.len(), 1);
        // The stack of each one stays for the next time, and counts for a quarter.
        let text = "(apply str (repeat 400000 \"a\"))";
        for i in 0..4 {
            it.eval_str(&format!("(re-find #\"(?:(?=a)(a)){{1,}}{i}?\" {text})"))
                .unwrap();
        }
        assert_eq!(it.regexes.0.len(), 2);
    }

    /// `replace` goes on with its pattern when the function that it calls has used more
    /// patterns than stay compiled.
    #[test]
    fn a_replacement_can_use_many_patterns() {
        let src = r#"(clojure.string/replace "a1b2" #"([a-z])(?=(\d))" (fn [[_ x n]]
            (str (clojure.string/upper-case x) n
                 (count (filter (fn [i] (re-find (re-pattern (str i "|[ab]")) x)) (range 20))))))"#;
        assert_eq!(ev(src), r#""A1201B2202""#);
    }

    /// A DFA is used for the largest patterns too: without one, a long text takes a
    /// hundred times as long.
    #[test]
    fn a_large_pattern_has_a_scanner() {
        assert!(super::Scanner::new(r"\w{50}\W{50}Z").is_some());
    }

    /// The host's hook can run while the DFAs of a scanner work out new states,
    /// which takes long for a large pattern.
    #[test]
    fn a_scan_is_charged_as_it_goes() {
        let mut it = Interp::new();
        it.limits.steps = Some(u64::MAX);
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let counter = calls.clone();
        it.check_hook = Some(Box::new(move || {
            counter.set(counter.get() + 1);
            Ok(())
        }));
        let source = r"^(?i)(?:\pL{1,100})*$".to_string();
        let re = super::compile_source(&mut it, source, "test").ok().unwrap();
        let scanner = super::Scanner::new(re.cost.plain.as_ref().unwrap()).unwrap();
        let text = "𐐷".repeat(1000);
        calls.set(0);
        let found = scanner.find(&mut it, &text, 0, re.cost.new_state());
        assert_eq!(found.ok().unwrap().ok().unwrap(), Some((0, 4000)));
        assert!(calls.get() > 10, "{}", calls.get());
    }

    /// A search that starts inside a text sees the character before it, in both
    /// directions.
    #[test]
    fn a_scan_sees_what_is_before_its_start() {
        let mut it = Interp::new();
        let scanner = super::Scanner::new(r"\bab|b").unwrap();
        let found = scanner.find(&mut it, "xab", 1, 20);
        assert_eq!(found.ok().unwrap().ok().unwrap(), Some((2, 3)));
    }

    /// Without limits or a hook there is nothing to wait for, and no pattern is
    /// refused.
    #[test]
    fn a_slow_pattern_runs_without_limits() {
        let src = "(re-find #\"^(?=(?:a{1,50}){1,50}b*c)a\" (apply str (repeat 1000000 \"b\")))";
        assert_eq!(ev(src), "nil");
        let mut it = Interp::new();
        it.limits.steps = Some(u64::MAX);
        assert!(it.eval_str(src).is_err());
    }

    /// Repeats that backtrack: each group is what it matched last, and a
    /// reference in any case takes a character of another length.
    #[test]
    fn repeated_groups_that_backtrack_are_right() {
        for (source, text, found) in [
            (r"(a+?)*(?!a)", "aab", r#"["aa" "a"]"#),
            (r"(?!c)(b?)+", "bb", r#"["bb" "b"]"#),
            (r"^(?:(\d+)+,)\1$", "12,2", r#"["12,2" "2"]"#),
            (r"((?(1)a|b)+)+", "baab", r#"["baa" "aa"]"#),
            (r"(a)+b?(a)+(?!c)", "aaaa", r#"["aaaa" "a" "a"]"#),
            (r"(?i)(.)\1", "K\u{212a}", "[\"K\u{212a}\" \"K\"]"),
        ] {
            assert_eq!(ev(&format!("(re-find #\"{source}\" \"{text}\")")), found);
        }
    }

    /// Groups that refer to themselves and to each other, more than once, aren't too
    /// large.
    #[test]
    fn references_inside_their_group_are_not_refused() {
        let mut it = Interp::new();
        it.limits.heap_bytes = Some(64 << 20);
        let mut ev = |src: &str| it.eval_str(src).map(|v| print_str(&v)).ok();
        let found = ev(r#"(re-find #"(a|\1b|\1c)+(?!a)" "aabaab")"#);
        assert_eq!(found.as_deref(), Some(r#"["aa" "a"]"#));
        let all: String = (1..40).map(|i| format!("\\{i}")).collect();
        let source = format!("({all}|a)").repeat(39);
        let found = ev(&format!(
            r#"(first (re-find #"{source}" "{}"))"#,
            "a".repeat(50)
        ));
        assert_eq!(found, Some(format!("{:?}", "a".repeat(39))));
        let source = format!(r"({}|\1b|\1c|a)(?!a)", "a".repeat(3000));
        let found = ev(&format!(r#"(re-find #"{source}" "aab")"#));
        assert_eq!(found.as_deref(), Some(r#"["a" "a"]"#));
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
            r#"(re-find #"(?x)( ?<=a)b" "ab")"#,
            r#"(re-matches #"(?x)a( (?#-)?<!b)b" "ab")"#,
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
            ev("(clojure.string/split \"aBcD\" #\"(?=[A-Z])\")"),
            "[\"a\" \"Bc\" \"D\"]"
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
