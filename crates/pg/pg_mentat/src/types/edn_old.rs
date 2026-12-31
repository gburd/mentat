//! Reads the text that `mentat.edn` stored up to 1.22.0.
//!
//! It was printed without escapes: `"say "hi""` for the string `say "hi"`, and
//! `"C:\dir"` with one backslash. Most of it is still readable, because that
//! printer put a space on both sides of every value in a collection, so the
//! quote that closes a string is followed by a space or the end.

use edn::Value;
use std::ops::Range;
use std::rc::Rc;

/// An open collection. Immutable, so that going back to an earlier state is
/// taking an earlier pointer.
struct Open {
    close: &'static str,
    /// A map that has a key without its value.
    half_pair: bool,
    is_map: bool,
    depth: usize,
    outer: Stack,
}

type Stack = Option<Rc<Open>>;

/// A string whose end isn't certain: any later quote before a space could be
/// it.
struct Choice {
    start: usize,
    /// Where to look for the next possible end.
    from: usize,
    /// The quotes passed so far, and whether they pair up (see `Reader::next_end`).
    quotes: usize,
    paired: bool,
    /// What to go back to: the pieces read before the string, and its place.
    pieces: usize,
    stack: Stack,
}

enum Piece {
    Token(Range<usize>),
    Text(Range<usize>),
    /// A double, which was printed without a decimal point.
    Float(f64),
}

struct Reader<'a> {
    old: &'a str,
    pieces: Vec<Piece>,
    stack: Stack,
    choices: Vec<Choice>,
    /// Take a string to end only where the quotes inside it pair up.
    paired: bool,
    /// The bytes that may still be looked at. Going back can be exponential.
    budget: usize,
}

/// The value that `old` stands for, or `None` if it can't be told, and whether
/// it could be another one.
///
/// A string with a quote in it can often be read in several ways. The first of
/// these that makes the whole text valid is taken: every string as short as
/// possible with the quotes inside it in pairs, as in `say "hi" to "bob"`, or
/// with one at its end, as in `5"`; then every string as short as possible.
/// It could be another value if there is a second reading of the same kind, or
/// if the shortest strings are a different one.
pub fn read(old: &str) -> Option<(Value, bool)> {
    let parse = |text: &str| Some(edn::parse::value(text).ok()?.without_spans());
    if !old.contains('\\') && quotes_are_plain(old) {
        if let Some(v) = parse(old) {
            return Some((v, false));
        }
    }
    [true, false].into_iter().find_map(|paired| {
        let mut reader = Reader::new(old, paired);
        let value = parse(&reader.run(0)?)?;
        let differs = |text: String| parse(&text).is_some_and(|other| other != value);
        let mut uncertain = paired && Reader::new(old, false).run(0).is_some_and(differs);
        while let (false, Some(at)) = (uncertain, reader.next_end()) {
            uncertain = reader.run(at).is_some_and(differs);
        }
        Some((value, uncertain))
    })
}

/// Whether the quotes, taken as opening and closing in turn, all have the space
/// that goes with it.
fn quotes_are_plain(old: &str) -> bool {
    let b = old.as_bytes();
    let mut quotes = old.match_indices('"').map(|(i, _)| i);
    while let Some(open) = quotes.next() {
        let Some(close) = quotes.next() else {
            return false;
        };
        let before = open == 0 || b[open - 1] == b' ';
        if !before || !matches!(b.get(close + 1), None | Some(b' ')) {
            return false;
        }
    }
    true
}

impl<'a> Reader<'a> {
    fn new(old: &'a str, paired: bool) -> Reader<'a> {
        Reader {
            old,
            pieces: Vec::new(),
            stack: None,
            choices: Vec::new(),
            paired,
            budget: 64 * old.len() + (1 << 20),
        }
    }

    /// Read on from `at` to the end of the text, and return all of it with the
    /// strings escaped.
    fn run(&mut self, mut at: usize) -> Option<String> {
        while at < self.old.len() || self.stack.is_some() {
            at = match self.token(at) {
                Some(next) => next,
                None => self.next_end()?,
            };
        }
        // Printing and parsing it again also takes time.
        self.budget = self.budget.checked_sub(self.old.len())?;
        let mut out = String::with_capacity(self.old.len() + 16);
        for piece in &self.pieces {
            match piece {
                Piece::Token(range) => out.push_str(&self.old[range.clone()]),
                Piece::Text(range) => {
                    out.push_str(&Value::Text(self.old[range.clone()].to_string()).to_string());
                }
                Piece::Float(f) => out.push_str(&Value::from_float(*f).to_string()),
            }
            out.push(' ');
        }
        Some(out)
    }

    /// Read the token at `at` and return where the next one starts, or `None`
    /// if this isn't how the text goes.
    fn token(&mut self, at: usize) -> Option<usize> {
        let rest = self.old.get(at..).filter(|rest| !rest.is_empty())?;
        let mut len = rest.find(' ').unwrap_or(rest.len());
        self.budget = self.budget.checked_sub(len + 1)?;
        let word = &rest[..len];
        if let Some(open) = self.stack.clone().filter(|open| open.close == word) {
            if open.half_pair {
                return None;
            }
            self.stack = open.outer.clone();
            self.pieces.push(Piece::Token(at..at + len));
            return Some(at + len + 1);
        }
        // Outside a collection there is one value.
        if self.stack.is_none() && !self.pieces.is_empty() {
            return None;
        }
        self.stack = self.stack.take().map(|open| {
            Rc::new(Open {
                close: open.close,
                half_pair: open.is_map && !open.half_pair,
                is_map: open.is_map,
                depth: open.depth,
                outer: open.outer.clone(),
            })
        });
        if rest.starts_with('"') {
            self.choices.push(Choice {
                start: at + 1,
                from: at + 1,
                quotes: 0,
                paired: true,
                pieces: self.pieces.len(),
                stack: self.stack.clone(),
            });
            return None;
        }
        let close = match word {
            "[" => Some("]"),
            "(" => Some(")"),
            "{" | "#{" => Some("}"),
            _ => None,
        };
        if let Some(close) = close {
            let depth = self.stack.as_ref().map_or(0, |open| open.depth) + 1;
            if depth > super::edn::MAX_EDN_NESTING + 1 {
                return None;
            }
            self.stack = Some(Rc::new(Open {
                close,
                half_pair: false,
                is_map: word == "{",
                depth,
                outer: self.stack.take(),
            }));
            self.pieces.push(Piece::Token(at..at + len));
            return Some(at + len + 1);
        }
        if matches!(word, "#f" | "#bytes" | "#inst" | "#uuid") {
            let value = rest.get(len + 1..)?;
            len += 1 + value.find(' ').unwrap_or(value.len());
        }
        self.pieces.push(match edn::parse::value(&rest[..len]) {
            Ok(v) if v.is_atom() => Piece::Token(at..at + len),
            // Integers that don't fit in 64 bits were printed with an `N`.
            _ if word
                .trim_start_matches('-')
                .bytes()
                .all(|b| b.is_ascii_digit()) =>
            {
                Piece::Float(word.parse().ok()?)
            }
            _ => return None,
        });
        Some(at + len + 1)
    }

    /// Go back to the last string that could end later than it was taken to, end
    /// it there, and return where the next token starts.
    fn next_end(&mut self) -> Option<usize> {
        let b = self.old.as_bytes();
        loop {
            let choice = self.choices.last_mut()?;
            let Some(quote) = self.old[choice.from..].find('"').map(|i| choice.from + i) else {
                self.budget = self.budget.checked_sub(self.old.len() - choice.from)?;
                self.choices.pop();
                continue;
            };
            self.budget = self.budget.checked_sub(quote + 1 - choice.from)?;
            let pairs_up = choice.paired && choice.quotes.is_multiple_of(2);
            // If it is inside the string, it opens a quotation when the number
            // before it is even, and closes one otherwise.
            choice.paired &= match choice.quotes.is_multiple_of(2) {
                true => !matches!(b.get(quote + 1), None | Some(b' ')),
                false => b[quote - 1] != b' ',
            };
            choice.quotes += 1;
            choice.from = quote + 1;
            // Two quotes and a space: the first is the string's own last
            // character, as in `"5""` for a length of 5 inches.
            let doubled = quote > choice.start && b[quote - 1] == b'"';
            let ends = matches!(b.get(quote + 1), None | Some(b' '));
            if !ends || (self.paired && !pairs_up && !doubled) {
                continue;
            }
            self.pieces.truncate(choice.pieces);
            self.pieces.push(Piece::Text(choice.start..quote));
            self.stack = choice.stack.clone();
            return Some(quote + 2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Display` as it was up to 1.22.0.
    fn old_text(v: &Value) -> String {
        let all = |open: &str, items: Vec<&Value>, close: &str| {
            let items: String = items.iter().map(|x| format!(" {}", old_text(x))).collect();
            format!("{open}{items} {close}")
        };
        match v {
            Value::Text(s) => format!("\"{s}\""),
            Value::Float(f) if f.is_finite() => format!("{f}"),
            Value::Vector(items) => all("[", items.iter().collect(), "]"),
            Value::List(items) => all("(", items.iter().collect(), ")"),
            Value::Set(items) => all("#{", items.iter().collect(), "}"),
            Value::Map(m) => all("{", m.iter().flat_map(|(k, v)| [k, v]).collect(), "}"),
            _ => v.to_string(),
        }
    }

    #[test]
    fn old_values_read_back() {
        for text in [
            r#"{:quote "say \"hi\""}"#,
            r#"{:quote "say \"hi\" to \"bob\" now" :n 1}"#,
            r#"["He said \"hi\" and \"bye\" and left"]"#,
            r#"{:path "C:\\dir" :b "\\"}"#,
            r#"{:a "5\" pipe" :b "6\" pipe"}"#,
            r#"{:height "5\"" :width "6\""}"#,
            r#"{:screen "15\"" :name "TV" :depth "3\""}"#,
            r#"["15\"" "say \"hi\"" "17\"" "an \"\" empty one" "\""]"#,
            r#"["\"" "" "\"\"" "a\\" "x\\n" "a\nb"]"#,
            r#""\"""#,
            r#""\"hi\"""#,
            r#""ends with \" ""#,
            r#"{:a "plain" :b "also plain" :c [1 (2 #{3}) {}]}"#,
            r#"{:sql "select \"a b\" from t where x = '[ 1 ]'" :k {:v "\\\"q\\\""}}"#,
            r##"[1.5 -7 12345678901234567890N #f NaN #bytes 0aff :a/b sym nil true "\"x\""
                 #inst "1969-12-31T23:59:59.999999Z" #uuid "12345678-1234-5678-1234-567812345678"]"##,
            r#"{"key \"one\"" ["a \"b\" c" "d"] :e "\"f\" g"}"#,
        ] {
            let v = edn::parse::value(text).unwrap().without_spans();
            let read = read(&old_text(&v)).map(|(v, _)| v);
            assert_eq!(read, Some(v), "{text}");
        }
        // An old double without its point can only be told from an integer when
        // it is too large for one.
        assert_eq!(
            read(&old_text(&Value::from_float(1e300))),
            Some((Value::from_float(1e300), false))
        );
        assert_eq!(
            read(&old_text(&Value::from_float(5.0))),
            Some((Value::Integer(5), false))
        );
    }

    #[test]
    fn a_second_reading_is_noticed() {
        for (text, uncertain) in [
            (r#"{:a "plain" :b "say \"hi\" now" :c "C:\\dir"}"#, false),
            (r#"{:json "{\"a\": 1, \"b\": [\"c\", \"d\"]}" :n 1}"#, false),
            (r#"{:html "<a href=\"x\">y</a>" :n nil}"#, false),
            (r#"{:height "5\"" :n 1}"#, false),
            // These are read as other values: one string takes in what follows it.
            (r#"{:c "it's \"x" :b "said \"it's\""}"#, true),
            (
                r#"{:a "19\" x 26\"" :b "6' 2 ok\" 6' 2 the" :c "\"\"the\"\""}"#,
                true,
            ),
            // These are read correctly, but could be other values.
            (r#"["a\" b" "c"]"#, true),
            (r#"{:html "<a href=\"x\">y</a>" :height "5\""}"#, true),
        ] {
            let v = edn::parse::value(text).unwrap().without_spans();
            let (_, second) = read(&old_text(&v)).unwrap();
            assert_eq!(second, uncertain, "{text}");
        }
    }

    #[test]
    fn what_cannot_be_read_is_given_up_quickly() {
        let tangled = format!("[ {}", "\" [ ".repeat(200_000));
        let deep = format!("\"\" {}", "[ ".repeat(200_000));
        for text in [
            "", "[ 1", "{ :a }", "a b", "\"x", "[ 1 ] ]", " ", "#inst", &tangled, &deep,
        ] {
            let start = std::time::Instant::now();
            assert_eq!(read(text), None, "{:.40}", text);
            assert!(start.elapsed().as_secs() < 20, "{:.40}", text);
        }
    }
}
