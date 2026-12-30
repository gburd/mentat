//! The instant value: the component map `clojure.instant/read-instant-date`
//! returns, marked by `:mino/instant true` in its metadata. mino has no host
//! date type, so scripts see (and may edit) the components.

use crate::collections::map::PMap;
use crate::symbol::Symbol;
use crate::value::Value;
use gc::Gc;

/// The components of an instant. The clock fields are local time at the offset
/// (`offset_sign` is 1 or -1). Nothing here is range-checked: a script can
/// store any integer in the map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Instant {
    pub years: i64,
    pub months: i64,
    pub days: i64,
    pub hours: i64,
    pub minutes: i64,
    pub seconds: i64,
    pub nanoseconds: i64,
    pub offset_sign: i64,
    pub offset_hours: i64,
    pub offset_minutes: i64,
}

fn marker() -> Value {
    Value::Keyword(Symbol::namespaced("mino", "instant"))
}

fn key(name: &str) -> Value {
    Value::Keyword(Symbol::plain(name))
}

impl Instant {
    /// The instant `m` holds, or `None` for a map without the marker. A missing
    /// component takes the default `read-instant-date` documents.
    pub fn of(m: &PMap) -> Option<Instant> {
        if !m.meta.as_ref()?.get(&marker())?.is_truthy() {
            return None;
        }
        let field = |name: &str, default: i64| match m.get(&key(name)) {
            Some(Value::Int(n)) => *n,
            _ => default,
        };
        Some(Instant {
            years: field("years", 1970),
            months: field("months", 1),
            days: field("days", 1),
            hours: field("hours", 0),
            minutes: field("minutes", 0),
            seconds: field("seconds", 0),
            nanoseconds: field("nanoseconds", 0),
            offset_sign: field("offset-sign", 1),
            offset_hours: field("offset-hours", 0),
            offset_minutes: field("offset-minutes", 0),
        })
    }

    /// The value `read-instant-date` would return for this instant.
    pub fn value(self) -> Value {
        let m = [
            ("years", self.years),
            ("months", self.months),
            ("days", self.days),
            ("hours", self.hours),
            ("minutes", self.minutes),
            ("seconds", self.seconds),
            ("nanoseconds", self.nanoseconds),
            ("offset-sign", self.offset_sign),
            ("offset-hours", self.offset_hours),
            ("offset-minutes", self.offset_minutes),
        ]
        .into_iter()
        .fold(PMap::empty(), |m, (k, v)| m.assoc(key(k), Value::Int(v)));
        let meta = PMap::empty().assoc(marker(), Value::Bool(true));
        Value::Map(Gc::new(m.with_meta(Some(Gc::new(meta)))))
    }
}
