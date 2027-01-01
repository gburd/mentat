// Copyright 2016-2018 Mozilla
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use
// this file except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed
// under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
// CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.

//! Limits that the parser checks before the grammar runs: how deep the input nests,
//! and how long a number is.
//!
//! The `peg` grammar recurses once per nesting level, so the parser's stack use
//! grows with input nesting. Before this check, deeply nested input overflowed
//! the stack: in pg_mentat an unprivileged `mentat_query` with a vector nested
//! 3,000 deep killed the backend with SIGSEGV and forced a cluster-wide crash
//! recovery. Rust gives no tail-call guarantee and none of these recursions are
//! tail calls (each needs its children's results), so the fix is to refuse such
//! input up front with a linear scan that uses O(1) stack.
//!
//! Refusing it here also means no deeply nested `Value` is ever built, which
//! matters because the compiler-generated `Drop` of such a value recurses too.
//!
//! A decimal becomes a big integer in time that grows with the square of its length,
//! and nothing can stop that on the way: 4 million digits kept a PostgreSQL backend
//! busy for half a minute, whatever its `statement_timeout`.

use peg::error::ParseError;
use peg::str::LineCol;

/// Deepest nesting of `(`, `[`, `{`, and `#{` any public parse entry point
/// accepts.
///
/// Measured stack cost per level (rustc 1.98, x86-64): about 2.9 KB
/// unoptimized, about 470 B in a release build. A 1 MB stack therefore holds
/// ~350 levels in a debug build and ~2,200 in release; PostgreSQL backends
/// commonly run with `max_stack_depth` = 2 MB. The deepest query or
/// transaction anywhere in mentat's and pg_mentat's test suites nests 5
/// levels. 256 leaves 50x headroom over real use and still fits a 1 MB stack
/// unoptimized (`tests/nesting.rs::limit_holds_on_a_small_stack`).
pub const MAX_NESTING: usize = 256;

/// The longest number that any public parse entry point accepts, in characters with its
/// sign, base and suffix.
///
/// This many digits take 0.13 ms to read and 0.2 ms to print (release build, x86-64, 2023).
/// A text full of them takes 13 ns for each byte, and one of small maps 47 ns.
pub const MAX_NUMBER_LEN: usize = 10_000;

/// Check what the grammar can't: see [`check_nesting`] and [`check_numbers`].
pub(crate) fn check(input: &str) -> Result<(), ParseError<LineCol>> {
    check_nesting(input, MAX_NESTING)?;
    check_numbers(input)
}

/// Check that `input` never nests deeper than `max` levels.
///
/// Counts `(`, `[`, `{` (which also covers `#{`) and their closers, outside strings
/// and comments. Unbalanced closers are left for the grammar to report; this only
/// bounds depth.
///
/// Linear time, constant stack.
pub fn check_nesting(input: &str, max: usize) -> Result<(), ParseError<LineCol>> {
    let mut depth: usize = 0;
    for (offset, b) in code(input) {
        match b {
            b'(' | b'[' | b'{' => {
                depth += 1;
                if depth > max {
                    return Err(error(input, offset, max_nesting(max)));
                }
            }
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(())
}

/// What ends a number or a name, as in the grammar.
const SPACE: &[u8] = b" \r\n\t,";
const MARKS: &[u8] = b"()[]{}\";";

/// Check that no number in `input` is longer than [`MAX_NUMBER_LEN`].
///
/// Takes for a number whatever starts like one, as the grammar does. The digits after
/// `#bytes` aren't a number, and can be as long as they like.
///
/// Linear time, constant stack.
fn check_numbers(input: &str) -> Result<(), ParseError<LineCol>> {
    // Almost no text has a token that long. It would be at one of these places, so the
    // others needn't be looked at.
    let in_token = |b: &&u8| !SPACE.contains(b) && !MARKS.contains(b);
    let long = |at| {
        let (before, after) = input.as_bytes().split_at(at);
        let before = before.iter().rev().take_while(in_token);
        let token = before.chain(after.iter().take_while(in_token));
        token.take(MAX_NUMBER_LEN + 1).count() > MAX_NUMBER_LEN
    };
    if !(0..input.len()).step_by(MAX_NUMBER_LEN).any(long) {
        return Ok(());
    }
    let is_number = |token: &str| {
        let digits = token.strip_prefix(['+', '-']).unwrap_or(token);
        digits.starts_with(|c: char| c.is_ascii_digit())
    };
    // Where the token starts that this is in, and the one before it.
    let (mut token, mut before) = (None, "");
    for (offset, b) in code(input) {
        if MARKS.contains(&b) {
            (token, before) = (None, "");
        } else if SPACE.contains(&b) {
            if let Some(start) = token.take() {
                before = &input[start..offset];
            }
        } else {
            let start = *token.get_or_insert(offset);
            let too_long = offset - start == MAX_NUMBER_LEN;
            if too_long && before != "#bytes" && is_number(&input[start..]) {
                return Err(error(input, start, limit::number("")));
            }
        }
    }
    Ok(())
}

/// The bytes of `input` outside string literals (honouring `\"` and `\\` escapes) and
/// `;` comments, with their offsets. What opens one of these is included.
fn code(input: &str) -> impl Iterator<Item = (usize, u8)> + '_ {
    #[derive(PartialEq)]
    enum Lex {
        Code,
        Str,
        StrEscape,
        Comment,
    }
    let mut state = Lex::Code;
    input.bytes().enumerate().filter(move |(_, b)| {
        let code = state == Lex::Code;
        state = match (&state, b) {
            (Lex::Code, b'"') | (Lex::StrEscape, _) => Lex::Str,
            (Lex::Code, b';') => Lex::Comment,
            (Lex::Str, b'\\') => Lex::StrEscape,
            (Lex::Str, b'"') | (Lex::Comment, b'\n' | b'\r') => Lex::Code,
            _ => return code,
        };
        code
    })
}

/// An error at `offset`, with what `expected` expects.
///
/// `ExpectedSet` has no public constructor; `peg` builds one only through a
/// failed parse. So the messages are rules of a grammar that always fail.
fn error(
    input: &str,
    offset: usize,
    expected: Result<(), ParseError<LineCol>>,
) -> ParseError<LineCol> {
    let before = &input[..offset];
    let line = before.bytes().filter(|&b| b == b'\n').count() + 1;
    let column = offset - before.rfind('\n').map_or(0, |i| i + 1) + 1;
    ParseError {
        location: LineCol {
            line,
            column,
            offset,
        },
        expected: expected.expect_err("expected! always fails").expected,
    }
}

// The messages need a `'static` str, so the limits are written out.
peg::parser!(grammar limit() for str {
    pub rule default() = expected!("nesting depth at most 256")
    pub rule pg_value() = expected!("nesting depth at most 100")
    pub rule other() = expected!("less nesting (input nests too deeply)")
    pub rule number() = expected!("a number of at most 10000 characters")
});

fn max_nesting(max: usize) -> Result<(), ParseError<LineCol>> {
    match max {
        MAX_NESTING => limit::default(""),
        100 => limit::pg_value(""),
        _ => limit::other(""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_every_opener() {
        assert!(check_nesting("[({#{}})]", 4).is_ok());
        assert!(check_nesting("[({#{}})]", 3).is_err());
    }

    #[test]
    fn strings_and_comments_are_opaque() {
        assert!(check_nesting(r#"["[[[[" "\"[[[[" "\\" ]"#, 1).is_ok());
        assert!(check_nesting("[ ; [[[[\n ]", 1).is_ok());
        assert!(check_nesting("[ ; [[[[\r ]", 1).is_ok());
    }

    #[test]
    fn escaped_backslash_ends_the_string() {
        // "\\" is a complete string; the [ after it is code.
        assert!(check_nesting(r#"["\\" [ ]]"#, 1).is_err());
        assert!(check_nesting(r#"["\\" [ ]]"#, 2).is_ok());
    }

    #[test]
    fn error_names_the_limit_and_position() {
        let e = check_nesting("[\n [[", MAX_NESTING.min(2)).unwrap_err();
        assert_eq!((e.location.line, e.location.column), (2, 3));
        let e = check_nesting(&"[".repeat(MAX_NESTING + 1), MAX_NESTING).unwrap_err();
        assert!(e.to_string().contains("nesting depth at most 256"), "{e}");
    }

    #[test]
    fn a_long_number_is_an_error_where_it_starts() {
        let digits = |n| "9".repeat(n);
        let longest = digits(MAX_NUMBER_LEN - 1);
        let message = format!("a number of at most {MAX_NUMBER_LEN} characters");
        for (before, number, after) in [
            ("", format!("{longest}9N"), ""),
            ("[:a\n {:b (1, ", format!("-{longest}N"), ")}]"),
            ("[\"a \\\" 1\" ; 2\n", format!("{longest}99"), "]"),
            ("", format!("0x{longest}"), ""),
            ("", format!("36r{longest}"), ""),
            ("", format!("1.{longest}"), ""),
            ("", format!("1e{longest}"), ""),
            ("[#bytes \"00\" ", format!("{longest}9N"), "]"),
            ("[#bytes 00 ", format!("{longest}9N"), "]"),
        ] {
            let text = format!("{before}{number}{after}");
            let e = crate::parse::value(&text).unwrap_err();
            assert!(e.to_string().ends_with(&message), "{before}: {e}");
            assert_eq!(e.location.offset, before.len(), "{before}");
        }
        let v = crate::parse::value(&format!("[{longest}N, \"{longest}99\" ;{longest}99\n 1]"));
        assert!(v.is_ok(), "{:?}", v.err());
        assert!(crate::parse::value(&format!("#bytes {longest}999")).is_ok());
        assert!(crate::parse::value(&format!("a{longest}999")).is_ok());
    }

    #[test]
    fn unbalanced_closers_do_not_underflow() {
        assert!(check_nesting("]]]][", 1).is_ok());
    }
}
