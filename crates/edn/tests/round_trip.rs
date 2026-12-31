// Copyright 2016-2018 Mozilla
//
// `Display` and `to_pretty` must print text that parses back to the same
// value: transaction data, stored `mentat.edn` values and exports all pass
// through printed text.

use std::collections::{BTreeMap, BTreeSet, LinkedList};

use edn::symbols::{Keyword, NamespacedSymbol, PlainSymbol};
use edn::{BigInt, DateTime, FromMicros, OrderedFloat, Utc, Uuid, Value};

/// xorshift64*: enough randomness for a generator, with no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }
    fn text(&mut self) -> String {
        const PIECES: &[&str] = &[
            "\"", "\\", "\n", "\r", "\t", "\0", "\u{1b}", "\u{7f}", "\\n", "\\\"", "a", " ", ",",
            ";", "}", "]", ")", "#", ":db/add", "é", "漢", "🦀", "\u{2028}", "\u{feff}",
        ];
        (0..self.below(8)).map(|_| *self.pick(PIECES)).collect()
    }
    fn name(&mut self) -> String {
        const NAMES: &[&str] = &[
            "a", "nil?", "true?", "a.b", "foo-bar", "x1", "_r", "*", "a+b", "c.d.e", "<=", "false1",
        ];
        self.pick(NAMES).to_string()
    }
    fn float(&mut self) -> f64 {
        const FLOATS: &[f64] = &[
            5.0,
            -0.0,
            0.0,
            1e300,
            -1e300,
            1e-300,
            0.1,
            f64::MAX,
            f64::MIN_POSITIVE,
            5e-324,
            1e16,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        if self.below(2) == 0 {
            *self.pick(FLOATS)
        } else {
            f64::from_bits(self.next())
        }
    }
    fn value(&mut self, depth: usize) -> Value {
        match self.below(if depth == 0 { 13 } else { 17 }) {
            0 => Value::Nil,
            1 => Value::Boolean(self.below(2) == 0),
            2 => Value::Integer(*self.pick(&[0, -1, 7, i64::MAX, i64::MIN])),
            3 => Value::Integer(self.next() as i64),
            4 => Value::BigInteger(BigInt::from(self.next() as i64) * BigInt::from(self.next())),
            5 => Value::Float(OrderedFloat(self.float())),
            // Any microsecond count up to about the years -27000 and 31000.
            6 => Value::Instant(DateTime::<Utc>::from_micros(self.next() as i64 / 10)),
            7 => Value::Text(self.text()),
            8 => Value::Uuid(Uuid::from_u64_pair(self.next(), self.next())),
            9 => Value::PlainSymbol(PlainSymbol::plain(self.name())),
            10 => Value::NamespacedSymbol(NamespacedSymbol::namespaced("n.s", self.name())),
            11 => Value::Keyword(match self.below(2) {
                0 => Keyword::plain(self.name()),
                _ => Keyword::namespaced("n.s-1", self.name()),
            }),
            12 => Value::Bytes(self.next().to_le_bytes()[self.below(9)..].to_vec().into()),
            13 => Value::Vector(self.values(depth)),
            14 => Value::List(LinkedList::from_iter(self.values(depth))),
            15 => Value::Set(BTreeSet::from_iter(self.values(depth))),
            _ => Value::Map(BTreeMap::from_iter(
                self.values(depth)
                    .into_iter()
                    .map(|k| (k, self.value(depth - 1)))
                    .collect::<Vec<_>>(),
            )),
        }
    }
    fn values(&mut self, depth: usize) -> Vec<Value> {
        (0..self.below(5)).map(|_| self.value(depth - 1)).collect()
    }
}

/// `Debug` tells `-0.0` from `0.0`; `==` on an `OrderedFloat` doesn't.
fn assert_round_trips(v: &Value) {
    for printed in [
        v.to_string(),
        v.to_pretty(20).unwrap(),
        v.clone().with_spans().to_string(),
    ] {
        let back = edn::parse::value(&printed)
            .unwrap_or_else(|e| panic!("{v:?} printed as {printed:?}, which doesn't parse: {e}"))
            .without_spans();
        assert_eq!(format!("{back:?}"), format!("{v:?}"), "via {printed:?}");
    }
}

#[test]
fn random_values_round_trip() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..20_000 {
        assert_round_trips(&rng.value(3));
    }
}

/// A symbol or keyword can be built from any string. It prints as text that
/// reads as that name, or doesn't read.
#[test]
fn names_never_print_as_more_than_a_name() {
    const PIECES: &[&str] = &[
        "a",
        "b/c",
        " ",
        ",",
        "\n",
        ";",
        "\"",
        "{",
        "}",
        "[",
        "]",
        "(",
        ")",
        "#",
        "#_",
        "#inst",
        "#f",
        "NaN",
        ":",
        "/",
        ".",
        "-",
        "+",
        "5",
        "1.5",
        "nil",
        "true",
        "é",
        "\\",
        "1} {:u/admin true",
    ];
    let mut rng = Rng(0x0123_4567_89AB_CDEF);
    let mut readable = 0;
    let keyword = std::mem::discriminant(&Value::Keyword(Keyword::plain("k")));
    for _ in 0..5_000 {
        let name: String = (0..=rng.below(4)).map(|_| *rng.pick(PIECES)).collect();
        for v in [
            Value::Keyword(Keyword::plain(name.clone())),
            Value::Keyword(Keyword::namespaced("n", name.clone())),
            Value::PlainSymbol(PlainSymbol::plain(name.clone())),
            Value::NamespacedSymbol(NamespacedSymbol::namespaced("n", name.clone())),
        ] {
            let nested = Value::Vector(vec![v.clone(), Value::Text("2020-01-01T00:00:00Z".into())]);
            for v in [v, nested] {
                for printed in [v.to_string(), v.to_pretty(20).unwrap()] {
                    if let Ok(back) = edn::parse::value(&printed) {
                        // Same kind, same text: `plain("a/b")` reads as `a/b` with a namespace.
                        let back = back.without_spans();
                        assert_eq!(back.to_string(), v.to_string(), "{v:?}");
                        assert_eq!(
                            std::mem::discriminant(&back) == keyword,
                            std::mem::discriminant(&v) == keyword,
                            "{v:?}"
                        );
                        readable += 1;
                    }
                }
            }
        }
    }
    assert!(readable > 1_000, "{readable}");
}

#[test]
fn printed_forms() {
    for (value, printed) in [
        (Value::from_float(5.0), "5.0"),
        (Value::from_float(-0.0), "-0.0"),
        (Value::from_float(1e300), "1e300"),
        (Value::Text("a\"b\\c".into()), r#""a\"b\\c""#),
        (Value::Bytes(Vec::new().into()), r##"#bytes """##),
        (
            Value::Instant(DateTime::<Utc>::from_micros(-1)),
            r##"#inst "1969-12-31T23:59:59.999999Z""##,
        ),
        (Value::Keyword(Keyword::plain("nil")), ":nil"),
        (Value::PlainSymbol(PlainSymbol::plain("...")), "..."),
    ] {
        assert_eq!(value.to_string(), printed);
        assert_round_trips(&value);
    }
}

/// The text of a query part that embeds values reads back too.
#[test]
fn query_parts_print_values_as_edn() {
    let q = r#"[:find (f "a\"b" 5.0 $src :k/w) (the ?x) :where [?x _ _]]"#;
    let parsed = edn::parse::parse_query(q).unwrap();
    let edn::query::FindSpec::FindRel(elements) = &parsed.find_spec else {
        panic!("expected a relation");
    };
    assert_eq!(elements[0].to_string(), r#"(f "a\"b" 5.0 $src :k/w)"#);
}
