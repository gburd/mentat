//! Interned symbols/keywords with namespaced names.
//!
//! Split rules mirror Mentat's `edn/namespaceable_name.rs`: a name is always
//! non-empty, and a present namespace is non-empty. Keywords reuse `Symbol`
//! (the `Value` variant distinguishes them).

use std::fmt;
use std::rc::Rc;

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Symbol {
    pub ns: Option<Rc<str>>,
    pub name: Rc<str>,
}

/// Names up to this many bytes are free to make and to look up. A script takes a
/// few steps for each, so they can't add up to much.
const SHORT: usize = 32;

impl Symbol {
    /// A name without a namespace. Its bytes count as script memory from here on,
    /// because the garbage collector doesn't see them.
    pub fn plain(name: &str) -> Self {
        charge(name.len());
        // An empty name is a legal *constructed* keyword/symbol (`(keyword "")`
        // -> `:`, `(symbol "")` -> the empty symbol, matching mino). The
        // reader rejects a bare `:` itself (MRE008) before reaching here, so
        // this constructor need not.
        Self {
            ns: None,
            name: name.into(),
        }
    }

    pub fn namespaced(ns: &str, name: &str) -> Self {
        assert!(
            !ns.is_empty(),
            "Symbols and keywords cannot have an empty namespace."
        );
        charge(ns.len() + name.len());
        Self {
            ns: Some(ns.into()),
            name: name.into(),
        }
    }

    /// The same name in the namespace `ns`, or in none. Shares the name's bytes.
    pub(crate) fn in_ns(&self, ns: Option<&str>) -> Self {
        Self {
            ns: ns.map(Into::into),
            name: self.name.clone(),
        }
    }

    /// The bytes of the whole name: what hashing or comparing it goes over.
    pub(crate) fn len(&self) -> usize {
        self.ns.as_ref().map_or(0, |ns| ns.len()) + self.name.len()
    }

    /// Charge for looking this name up in one table.
    #[inline]
    pub(crate) fn spend_lookup(&self) {
        let len = self.len();
        if len > SHORT {
            crate::work::spend(2 * len as u64, 0);
        }
    }
}

fn charge(bytes: usize) {
    if bytes > SHORT {
        crate::work::spend(bytes as u64, bytes as u64);
    }
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match &self.ns {
            Some(ns) => write!(f, "{ns}/{}", self.name),
            None => write!(f, "{}", self.name),
        }
    }
}

// Symbol holds only Rc<str>, no Gc pointers -> empty trace.
// (gc 0.5's `unsafe_empty_trace!` takes no type arg, so impl by hand.)
impl gc::Finalize for Symbol {}
unsafe impl gc::Trace for Symbol {
    gc::unsafe_empty_trace!();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbol_display_and_split() {
        assert_eq!(Symbol::plain("foo").to_string(), "foo");
        let s = Symbol::namespaced("mino.store", "open");
        assert_eq!(s.to_string(), "mino.store/open");
        assert_eq!(s.ns.as_deref(), Some("mino.store"));
        assert_eq!(&*s.name, "open");
    }
}
