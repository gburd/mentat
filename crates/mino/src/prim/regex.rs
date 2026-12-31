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
use fancy_regex::Regex;
use gc::Gc;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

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
/// pattern may have (`parts`), the bytes of each part's DFA cache, and the most
/// time, in nanoseconds, that matching takes per byte of text.
///
/// The first covers ordinary patterns. A backtracking one may instead have many
/// small parts, and a plain one a single large part. Without a bound on `parts`
/// a pattern of a few bytes that calls its own groups expands until memory runs
/// out.
struct Size {
    part: usize,
    parts: usize,
    cache: usize,
    ns_per_byte: u64,
}

const SIZES: &[Size] = &[
    Size {
        part: 256 << 10,
        parts: 64,
        cache: 512 << 10,
        ns_per_byte: 10,
    },
    Size {
        part: 64 << 10,
        parts: 1000,
        cache: 64 << 10,
        ns_per_byte: 100,
    },
    Size {
        part: 10 << 20,
        parts: 6,
        cache: 2 << 20,
        ns_per_byte: 4000,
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
    /// The program with increasing limits on backtracking, each made when the
    /// one before isn't enough: a match can't be interrupted, so how long a
    /// larger limit would take has to be learned from a smaller one.
    stages: RefCell<Vec<(usize, Rc<Regex>)>>,
}

impl Compiled {
    fn build(source: &str, size: &Size, backtracks: usize) -> Result<Regex, fancy_regex::Error> {
        fancy_regex::RegexBuilder::new(source)
            .delegate_size_limit(size.part)
            .max_prog_size(size.parts)
            .delegate_dfa_size_limit(size.cache)
            .backtrack_limit(backtracks)
            .build()
    }

    /// The program that backtracks at most `backtracks` times. Shared, because
    /// a clone of a `Regex` starts without the matching tables built so far.
    fn stage(&self, backtracks: usize) -> Result<Rc<Regex>, fancy_regex::Error> {
        let mut stages = self.stages.borrow_mut();
        if let Some((_, re)) = stages.iter().find(|(limit, _)| *limit == backtracks) {
            return Ok(re.clone());
        }
        let re = Rc::new(timed(|| {
            Compiled::build(&self.source, self.size, backtracks)
        })?);
        stages.push((backtracks, re.clone()));
        Ok(re)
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
    for size in SIZES {
        if let Ok(re) = timed(|| Compiled::build(&source, size, FIRST_STAGE)) {
            let compiled = Rc::new(Compiled {
                source,
                size,
                stages: RefCell::new(vec![(FIRST_STAGE, Rc::new(re))]),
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

/// The first limit on backtracking to try.
const FIRST_STAGE: usize = 64;

/// The first match of `re` in `text` from byte `from`, with its groups.
pub fn captures<'t>(
    _it: &mut Interp,
    re: &Compiled,
    text: &'t str,
    from: usize,
    ctx: &str,
) -> Result<Option<fancy_regex::Captures<'t, str>>, Throw> {
    run(re, text.len() - from, ctx, |re| {
        re.captures_from_pos(text, from)
    })
}

/// The bounds of the first match of `re` in `text` from byte `from`.
pub fn find(
    _it: &mut Interp,
    re: &Compiled,
    text: &str,
    from: usize,
    ctx: &str,
) -> Result<Option<(usize, usize)>, Throw> {
    run(re, text.len() - from, ctx, |re| {
        Ok(re.find_from_pos(text, from)?.map(|m| (m.start(), m.end())))
    })
}

/// Run one match over `bytes` bytes of text, with as much backtracking as it
/// needs and the budget allows.
fn run<R>(
    re: &Compiled,
    bytes: usize,
    ctx: &str,
    search: impl Fn(&Regex) -> Result<R, fancy_regex::Error>,
) -> Result<R, Throw> {
    use fancy_regex::{Error, RuntimeError};
    // Each time it backtracks, it may run a part over all of the text again.
    let once = 64 + re.size.ns_per_byte.saturating_mul(bytes as u64);
    let affordable = (work::ONE_OPERATION / 8 / once).max(1);
    let mut backtracks = FIRST_STAGE;
    while backtracks as u64 > affordable && backtracks > 1 {
        backtracks /= 8;
    }
    let mut expected = once;
    loop {
        // Ask for the time first, but charge what it took: a match near the
        // start of a long text is quick.
        if !work::left(expected) {
            work::afford(expected, 0)?;
        }
        let start = Instant::now();
        let result = re.stage(backtracks).and_then(|re| search(&re));
        let took = start.elapsed().as_nanos() as u64;
        work::afford(took, 0)?;
        match result {
            Ok(r) => return Ok(r),
            Err(Error::RuntimeError(RuntimeError::BacktrackLimitExceeded))
                if backtracks < MAX_BACKTRACKS =>
            {
                backtracks = (backtracks * 8).min(MAX_BACKTRACKS);
                expected = took.saturating_mul(8);
            }
            Err(_) => {
                return Err(throw_classified(
                    "eval/contract",
                    "MCT001",
                    &format!("{ctx}: the pattern needs too much backtracking on this text"),
                ))
            }
        }
    }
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

/// Build the match result at a `fancy_regex::Captures`: a plain string when
/// the pattern has NO groups, or `[whole g1 g2 ...]` (nil for unmatched
/// groups) when it does. Ports `match_vector` + the groupless branch.
fn match_result(caps: &fancy_regex::Captures<str>) -> Value {
    let n_groups = caps.len() - 1; // group 0 is the whole match
    let whole = caps.get(0).map(|m| m.as_str()).unwrap_or("");
    if n_groups == 0 {
        return Value::Str(Gc::new(whole.to_string()));
    }
    let mut items = Vec::with_capacity(caps.len());
    items.push(Value::Str(Gc::new(whole.to_string())));
    for i in 1..caps.len() {
        match caps.get(i) {
            Some(m) => items.push(Value::Str(Gc::new(m.as_str().to_string()))),
            None => items.push(Value::Nil),
        }
    }
    Value::Vector(Gc::new(PVec::from_vec(items)))
}

/// `(re-pattern s)` -- compile a regex from a string (no-op on an existing
/// regex). Storage only; the actual regex compile happens at match time, so
/// even a pattern mino would reject is stored here without error.
pub fn re_pattern(_it: &mut Interp, args: &[Value]) -> Result<Value, Throw> {
    match args {
        [v @ Value::Regex(_)] => Ok(v.clone()),
        [Value::Str(s)] => Ok(Value::Regex(Gc::new(RegexVal::new((**s).clone())))),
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
    match captures(it, &re, text, 0, "re-find")? {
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
    match captures(it, &re, text, 0, "re-matches")? {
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
    let re = compile(it, pat, "re-find-from")?;
    // fancy-regex `captures_from_pos` scans forward from a byte position but
    // still reports absolute offsets into the full text.
    match captures(it, &re, text, byte_start as usize, "re-find-from")? {
        None => Ok(Value::Nil),
        Some(caps) => {
            let whole = caps.get(0).unwrap();
            let abs_start = whole.start() as i64;
            let abs_end = whole.end() as i64;
            let matched = match_result(&caps);
            let items = vec![matched, Value::Int(abs_start), Value::Int(abs_end)];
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
