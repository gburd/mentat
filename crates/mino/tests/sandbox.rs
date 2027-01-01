//! Sandbox + resource-limit tests for the host embedding API. A separate test
//! binary (= separate process), so a pre-fix stack overflow only aborts this.

use mino_rs::embed::Limits;
use mino_rs::Interpreter;
use std::time::{Duration, Instant};

fn err_of(it: &mut Interpreter, src: &str) -> String {
    match it.eval_to_string(src) {
        Ok(v) => panic!("expected an error from {src}, got {v}"),
        Err(e) => e,
    }
}

fn assert_limit(e: &str, which: &str) {
    assert!(e.contains(":eval/limit"), "not a limit error: {e}");
    assert!(e.contains(which), "expected {which} in: {e}");
}

const MB: u64 = 1024 * 1024;

#[test]
fn sandboxed_has_no_filesystem() {
    let mut it = Interpreter::sandboxed();
    for src in [
        "(slurp \"/etc/passwd\")",
        "(spit \"/tmp/mino-sandbox-spit\" \"x\")",
        "(rm-rf \"/tmp/mino-sandbox-nope\")",
        "(mkdir-p \"/tmp/mino-sandbox-dir\")",
        "(file-exists? \"/\")",
    ] {
        let e = err_of(&mut it, src);
        assert!(e.contains("unbound symbol"), "{src} => {e}");
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let p = path.display().to_string();
    let e = err_of(&mut it, &format!("(mino.store/open \"{p}\")"));
    assert!(e.contains("sandbox"), "{e}");
    assert!(!path.exists());
    assert!(!std::path::Path::new(&format!("{p}.wal")).exists());
    assert_eq!(it.eval_to_string("(+ 1 2)").unwrap(), "3");
    assert!(it.eval("(mino.store/open)").is_ok());
}

#[test]
fn sandboxed_captures_print() {
    let mut it = Interpreter::sandboxed();
    it.eval("(println \"hi\")").unwrap();
    assert_eq!(it.take_output(), "hi\n");
    assert_eq!(it.take_output(), "");
}

#[test]
fn step_limit_stops_infinite_loop() {
    let mut it = Interpreter::sandboxed();
    it.set_limits(Limits {
        steps: Some(100_000),
        ..Default::default()
    });
    let e = err_of(&mut it, "(loop [] (recur))");
    assert_limit(&e, ":steps");
    assert!(e.contains("\"step limit exceeded\""), "{e}");
    assert!(e.contains(":mino/code \"MLM001\""), "{e}");
}

#[test]
fn limit_cannot_be_caught() {
    let mut it = Interpreter::sandboxed();
    it.set_limits(Limits {
        steps: Some(100_000),
        ..Default::default()
    });
    let e = err_of(
        &mut it,
        "(loop [] (try (loop [] (recur)) (catch e nil)) (recur))",
    );
    assert_limit(&e, ":steps");
    let e = err_of(&mut it, "(try (loop [] (recur)) (catch e :caught))");
    assert!(!e.contains(":caught"));
    assert_limit(&e, ":steps");
}

#[test]
fn limits_reset_per_top_level_eval() {
    let mut it = Interpreter::sandboxed();
    // Calibrate: count how many steps a fixed loop takes, then budget so each
    // run uses ~60% of it.
    let src = "(loop [i 0] (if (< i 2000) (recur (inc i)) i))";
    it.set_limits(Limits {
        steps: Some(u64::MAX),
        ..Default::default()
    });
    it.eval(src).unwrap();
    let used = it.interp().steps;
    it.set_limits(Limits {
        steps: Some(used * 10 / 6),
        ..Default::default()
    });
    assert_eq!(it.eval_to_string(src).unwrap(), "2000");
    assert_eq!(it.eval_to_string(src).unwrap(), "2000");
}

#[test]
fn check_hook_can_abort() {
    use std::cell::Cell;
    use std::rc::Rc;
    let calls = Rc::new(Cell::new(0u32));
    let c = calls.clone();
    let mut it = Interpreter::sandboxed();
    it.set_check_hook(Box::new(move || {
        c.set(c.get() + 1);
        if c.get() > 3 {
            Err(mino_rs::error::throw_str("cancelled by host"))
        } else {
            Ok(())
        }
    }));
    let e = err_of(
        &mut it,
        "(loop [i 0] (if (< i 10000000) (recur (inc i)) i))",
    );
    assert!(e.contains("cancelled by host"), "{e}");
    calls.set(0);
    let e = err_of(&mut it, "(try (loop [] (recur)) (catch e :caught))");
    assert!(e.contains("cancelled by host"), "{e}");
}

#[test]
fn heap_limit_stops_one_step_allocation() {
    let mut it = Interpreter::sandboxed();
    it.set_limits(Limits {
        heap_bytes: Some(8 * MB),
        ..Default::default()
    });
    for src in [
        "(range 100000000000)",
        "(count (vec (range 100000000)))",
        "(apply str (repeat 100000000 \"x\"))",
    ] {
        let t = Instant::now();
        let e = err_of(&mut it, src);
        assert_limit(&e, ":heap");
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "{src} took {:?}",
            t.elapsed()
        );
    }
}

#[test]
fn depth_limit_turns_eval_recursion_into_an_error() {
    let h = std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(|| {
            let mut it = Interpreter::sandboxed();
            it.set_limits(Limits {
                depth: Some(500),
                ..Default::default()
            });
            it.eval_to_string("(defn f [n] (if (zero? n) 0 (inc (f (dec n))))) (f 1000000)")
        })
        .unwrap();
    let r = h.join().expect("thread overflowed or panicked");
    let e = r.expect_err("expected a depth error");
    assert_limit(&e, ":depth");
}

#[test]
fn limits_leave_ordinary_scripts_alone() {
    let mut it = Interpreter::sandboxed();
    it.set_limits(Limits {
        steps: Some(100_000),
        heap_bytes: Some(8 * MB),
        depth: Some(500),
    });
    assert_eq!(
        it.eval_to_string("(reduce + (range 1000))").unwrap(),
        "499500"
    );
    assert_eq!(
        it.eval_to_string("(loop [i 0] (if (< i 10000) (recur (inc i)) i))")
            .unwrap(),
        "10000"
    );
    assert_eq!(
        it.eval_to_string("(defn g [n] (if (zero? n) 0 (inc (g (dec n))))) (g 100)")
            .unwrap(),
        "100"
    );
}

#[test]
fn new_still_has_host_access() {
    let mut it = Interpreter::new();
    assert!(it.eval("(file-exists? \"/\")").is_ok());
}

#[test]
fn new_has_no_limits_by_default() {
    let mut it = Interpreter::new();
    assert_eq!(
        it.eval_to_string("(loop [i 0] (if (< i 5000000) (recur (inc i)) i))")
            .unwrap(),
        "5000000"
    );
}

/// The defaults of `edn_eval`, with a hook that records the most the
/// garbage-collected heap ever held.
fn limited() -> (Interpreter, std::rc::Rc<std::cell::Cell<usize>>) {
    let mut it = Interpreter::sandboxed();
    it.set_limits(Limits {
        steps: Some(10_000_000),
        heap_bytes: Some(64 * MB),
        depth: Some(500),
    });
    let peak = std::rc::Rc::new(std::cell::Cell::new(0));
    let p = peak.clone();
    it.set_check_hook(Box::new(move || {
        p.set(p.get().max(gc::allocated_bytes()));
        Ok(())
    }));
    (it, peak)
}

/// A debug build is several times slower, and so are the machines of CI.
const SLOWER: u32 = if cfg!(debug_assertions) { 6 } else { 1 };

/// The limits of `edn_eval`, but with time for a debug build on a busy machine:
/// regexes are charged by the clock.
fn slowly_limited() -> Interpreter {
    let (mut it, _) = limited();
    it.set_limits(Limits {
        steps: Some(1_000_000_000),
        heap_bytes: Some(64 * MB),
        depth: Some(500),
    });
    it
}

/// Work done inside one native call, or kept a little at a time, counts
/// against the limits. Each of these ran for more than 20 seconds, or used
/// gigabytes, when only eval steps and bulk allocations did.
#[test]
fn native_work_is_limited() {
    // 3^(2^n), n up to 26: 5 MB of digits.
    let big = |n: u32| format!("(reduce (fn [a _] (*' a a)) 3N (range {n}))");
    // 2^64 leaves, in 64 cells.
    let shared = "(reduce (fn [a _] [a a]) [] (range 64))";
    for src in [
        format!("(count (str {}))", big(26)),
        format!("(read-string (str {}))", big(22)),
        format!("(/ {} (inc' {}))", big(19), big(18)),
        format!("(= {shared} {shared})"),
        format!("(compare {shared} {shared})"),
        format!("(hash {shared})"),
        format!("(contains? #{{{shared}}} {shared})"),
        format!("(count (pr-str {shared}))"),
        format!("(+ 1 {shared})"),
        shared.to_string(),
        "(let [v (vec (range 30))] (loop [a nil i 0] \
           (recur (cons (conj v i) a) (inc i))))"
            .to_string(),
        "(loop [i 0] (def kept (cons (str \"some text \" i) (if (= i 0) nil kept))) \
           (recur (inc i)))"
            .to_string(),
        "(let [s (loop [i 0 s \"a\"] (if (< i 20) (recur (inc i) (str s s)) s))] \
           (re-find #\"(?:(?=a*b)a|a)*c\" s))"
            .to_string(),
        // A pattern of 300 kB that is refused, again and again.
        "(let [p (str (clojure.string/join (repeat 150000 \"a?\")) \"(?!b)\")] \
           (loop [] (try (re-find (re-pattern p) \"a\") (catch :default e nil)) (recur)))"
            .to_string(),
    ] {
        let (mut it, peak) = limited();
        let start = Instant::now();
        let e = err_of(&mut it, &src);
        assert!(e.contains(":eval/limit"), "{src}: {e}");
        let took = start.elapsed();
        assert!(took < Duration::from_secs(60) * SLOWER, "{src}: {took:?}");
        assert!(peak.get() < 300 * MB as usize, "{src}: {}", peak.get());
    }
    let (mut it, _) = limited();
    let e = err_of(&mut it, &format!("(throw {{:data {shared}}})"));
    assert!(e.contains("too large to print"), "{e}");
}

/// The time that this thread has run, which other processes don't add to. Where the
/// system doesn't tell, the time since the first call.
fn cpu_time() -> Duration {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let stat = std::fs::read_to_string("/proc/thread-self/schedstat").ok();
    let ran = stat.and_then(|stat| stat.split(' ').next()?.parse().ok());
    ran.map_or_else(
        || START.get_or_init(Instant::now).elapsed(),
        Duration::from_nanos,
    )
}

/// A pattern that takes long can be stopped while it runs, or is refused, in
/// whatever part of the text the slow part is. The first took 33 seconds in one
/// native call.
#[test]
fn a_slow_regex_can_be_cancelled() {
    let a = |n: usize| "a".repeat(n);
    let blind = |end: &str| format!("(?!b)(?:()|){{20}}{}{end}", "()".repeat(300));
    for (pattern, text) in [
        ("(a{1,50}){1,50}b", a(1 << 20)),
        ("(?:a{1,100}){1,100}b", "x".repeat(1 << 20) + &a(1 << 17)),
        ("(?=a)(a{1,50}){1,50}b", a(1 << 13)),
        ("(?=a)(a{1,50}){1,50}b", a(1 << 20)),
        ("(?:(?=[\\s\\S]*b)a)*c", a(1 << 17) + "b"),
        ("(.*)(.*)(.*)(.*)(.*)(.*)(.*)(.*)", a(1 << 22)),
        ("(?:\\ba?){200}Z", "é".repeat(1 << 20)),
        // Backtracking that never looks at the text.
        (&blind("(?!)"), a(4)),
        (&blind("(?!(?:b(?!c))??)"), a(4)),
        (&format!("(b)?{}", blind("\\1")), a(4)),
        // It asks only for a byte of the text, or only for its length.
        (&blind("$(?!c)b"), a(4)),
        (&format!("aaaa{}", blind("\\O(?!c)")), a(4)),
        ("(?:(?:(?:(?>)){255}){255}){20}(a)\\1", a(4)),
        // A long way through the pattern for each byte, where a DFA gives up.
        (
            &format!("\\b(?:{}.)*Z", "(?:|)".repeat(10_000)),
            "é".repeat(1 << 20),
        ),
        ("(?:a{1,50}){1,50}\\Kb", a(1 << 20)),
        // One pass over the text in spite of the definition.
        ("(?(DEFINE)(x))(?:a{1,50}){1,50}b", a(1 << 18)),
        // Each byte needs a new state of the DFA that goes back to the start.
        ("^(?i)(?:\\pL{1,100})*$", "𐐷".repeat(1 << 18)),
        // Groups that take no text take time.
        (&format!("(?:{}.)*", "(|)".repeat(300)), a(1 << 19)),
        // It takes long to compile.
        (&"a*".repeat(1 << 16), a(4)),
        (&("a*".repeat(20_000) + "(?!b)"), a(4)),
        (
            &format!("({})(?!b){}", a(300_000), "\\1".repeat(2000)),
            a(4),
        ),
        // The ranges of all classes are compared.
        (
            &format!(
                "(?:(?:{})+(?:{})(?!b))+",
                "\\w".repeat(200),
                "\\W".repeat(200)
            ),
            a(4),
        ),
    ] {
        for panics in [false, true] {
            let mut it = Interpreter::sandboxed();
            it.def_global("text", mino_rs::Value::Str(gc::Gc::new(text.clone())));
            // Otherwise a debug build only gets to compile it.
            if text.len() > 4 {
                it.eval(&format!("(re-find #\"{pattern}\" \"\")")).unwrap();
            }
            let start = cpu_time();
            let late = move || cpu_time() - start > Duration::from_millis(50);
            // The hook of a PostgreSQL backend unwinds.
            it.set_check_hook(Box::new(move || match late() {
                true if panics => std::panic::resume_unwind(Box::new("cancelled")),
                true => Err(mino_rs::error::throw_str("cancelled")),
                false => Ok(()),
            }));
            let src = format!("(re-find #\"{pattern}\" text)");
            let r =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| it.eval_to_string(&src)));
            // Many times what a release build takes.
            let took = cpu_time() - start;
            assert!(
                took < Duration::from_secs(10) * SLOWER,
                "{pattern}: {took:?}"
            );
            match r {
                // A release build is done before that with some.
                Ok(Ok(found)) => assert!(
                    matches!(&*found, "nil" | "\"aaaa\"" | "[\"aa\" \"a\"]"),
                    "{pattern}: {found}"
                ),
                Ok(Err(e)) => assert!(
                    ["cancelled", "could take more", "too much backtracking"]
                        .iter()
                        .any(|reason| e.contains(reason)),
                    "{e}"
                ),
                Err(payload) => assert_eq!(payload.downcast_ref(), Some(&"cancelled")),
            }
        }
    }
}

/// Patterns that check a password, a name or an address work with the limits of
/// `edn_eval`, on short and on long texts.
#[test]
fn ordinary_patterns_are_not_refused() {
    let words = (0..150).map(|i| format!("w{i}")).collect::<Vec<_>>();
    let words = words.join("|");
    let log = "2026-12-31 user=joe12 mail=joe.smith@example.com ip=10.0.0.12 status=500 é\n";
    for (pattern, text, found) in [
        (
            r"^(?=.*\d)(?=.*[a-z])(?=.*[A-Z])\w{8,64}$",
            "Abcdefg1",
            "\"Abcdefg1\"",
        ),
        (r"^(?!\d)\w{3,30}$", "abc", "\"abc\""),
        (r"^(?!-)[\w-]{1,63}$", "a-b", "\"a-b\""),
        (
            r"^(?:[a-z0-9-]{1,63}\.){1,127}[a-z]{2,63}$",
            "a.b.com",
            "\"a.b.com\"",
        ),
        (
            r"^(?=(?:[a-z0-9-]{1,63}\.){1,127}[a-z]{2,63}$).{1,253}$",
            "a.b.com",
            "\"a.b.com\"",
        ),
        (
            r"^(?=.{1,254}$)(?=.{1,64}@)[\w.+-]+@[\w-]+\.[\w.-]+$",
            "a@b.com",
            "\"a@b.com\"",
        ),
        (
            r"(\p{L}{2,50}) (\p{L}{2,50}), \1",
            "ab cd, ab",
            "[\"ab cd, ab\" \"ab\" \"cd\"]",
        ),
        (
            r"(?i)\b(\w{2,50})(?:\W+\1\b)+",
            "The the",
            "[\"The the\" \"The\"]",
        ),
        (
            r"^(?:(?!#)([^,\n]*),([^,\n]*),([^,\n]*),([^,\n]*),([^,\n]*),([^,\n]*)\n)*$",
            &"a,b,c,d,e,f\n".repeat(1 << 14),
            "CSV",
        ),
        // A loop with a call back in one of its alternatives.
        (
            r"(\((?:[^()]++|\g<1>)*\))",
            &"(a (b) c) ".repeat(1 << 19),
            r#"["(a (b) c)" "(a (b) c)"]"#,
        ),
        (
            r"(\((?:[^()]++|\g<1>)*\))$",
            &format!("({})", "(a (b) c) ".repeat(1 << 15)),
            "BRACKETS",
        ),
        // Many words, before such a loop and in it.
        (
            &format!(r"\b(?:{words})\s*(?<p>\((?:[^()]++|\g<p>)*\))"),
            "a w7 (b (c)) d",
            r#"["w7 (b (c))" "(b (c))"]"#,
        ),
        (
            &format!(r"(?<p>\((?:{words}|[^()]|\g<p>)*\))"),
            "a (w7 (b) c) d",
            r#"["(w7 (b) c)" "(w7 (b) c)"]"#,
        ),
        // Many plain pieces, but the regex crate gets them together.
        (&("[ab]c?".repeat(600) + "(?!x)"), "abab", "nil"),
        // On 4 MB of text.
        (r"zzz(\d+)(?=[^\n]{1,200}status=500)", log, "nil"),
        (r"(?!.{100})\w+", log, "\"2026\""),
        (r"\b(?:(?:25[0-5]|2[0-4]\d|1?\d?\d)\.){3}999\b", log, "nil"),
        (
            r"(?i)\b(?:about|above|after|again|against|all|and|any|are|because|been)\b",
            log,
            "nil",
        ),
        (r"zzz(.{1,80})(?=\s|$)", log, "nil"),
        (
            r"(?s)^(?!.*(?:password|passphrase|credential|private key|certificate)).*(\d{3})",
            log,
            "LAST",
        ),
        // A word boundary on text that isn't ASCII, and groups in a long match.
        (
            r"\b(January|February|March|April|May|June|July|August|September|October|November|December)\s+(\d{1,2}),\s+(\d{4})\b",
            log,
            "nil",
        ),
        (
            r"(?s)^2026.*?(user=\w+).*(status=\d+).*(-----END CERTIFICATE-----)?(b){0}$",
            log,
            "GROUPS",
        ),
    ] {
        let mut it = slowly_limited();
        let text = match text == log {
            true => text.repeat((4 << 20) / text.len()),
            false => text.to_string(),
        };
        it.def_global("pattern", mino_rs::Value::Str(gc::Gc::new(pattern.into())));
        it.def_global("text", mino_rs::Value::Str(gc::Gc::new(text)));
        let r = it.eval_to_string("(re-find (re-pattern pattern) text)");
        if found == "CSV" {
            assert!(r.is_ok_and(|r| r.ends_with(r#""a" "b" "c" "d" "e" "f"]"#)));
        } else if found == "BRACKETS" {
            assert!(r.as_ref().is_ok_and(|r| r.len() > 320_000), "{r:.300?}");
        } else if found == "LAST" {
            assert!(r.is_ok_and(|r| r.ends_with(r#"status=500" "500"]"#)));
        } else if found == "GROUPS" {
            let groups = r#"" "user=joe12" "status=500" nil nil]"#;
            assert!(r.is_ok_and(|r| r.ends_with(groups)));
        } else {
            assert_eq!(r.as_deref(), Ok(found), "{pattern}");
        }
    }
}

/// The first match in a long text is the one that a short text has, wherever it
/// is. This pattern takes half a second for about 122,570 bytes, by estimate, and
/// a DFA can't run it on text that isn't ASCII. A search in pieces of that size
/// found "York".
#[test]
fn a_long_text_has_the_same_match() {
    let mut it = slowly_limited();
    let after = "é, ".repeat(300_000);
    for before in (122_300..122_700).step_by(3) {
        let text = format!("é{}New York City. {after}", " ".repeat(before));
        it.def_global("text", mino_rs::Value::Str(gc::Gc::new(text)));
        let src = r#"(re-find #"\b(?:New York City|York|x{200})\b" text)"#;
        assert_eq!(
            it.eval_to_string(src).as_deref(),
            Ok("\"New York City\""),
            "{before}"
        );
    }
    // Each search ends at its match, not at the end of the text.
    let text = "é: York. ".repeat(5000) + &after;
    it.def_global("text", mino_rs::Value::Str(gc::Gc::new(text)));
    let src = r#"(count (clojure.string/replace text #"\b(?:New York City|York|x{200})\b" ""))"#;
    assert_eq!(it.eval_to_string(src).as_deref(), Ok("925000"));
}

/// A pattern that is refused says which limit it could hit. It isn't invalid.
#[test]
fn a_refused_pattern_says_why() {
    let a = "a".repeat(4 << 20);
    for (pattern, text, reason) in [
        (
            "(\\w{255}){255}".into(),
            "aaaa",
            "more memory than the heap limit",
        ),
        (
            "\\w".repeat(1 << 18),
            "aaaa",
            "more memory than the heap limit",
        ),
        // Larger than the regex crate allows, on its own and as a part.
        (
            "(?:\\pL{1,40}\\d){1,9}".into(),
            "aaaa",
            "more memory than the heap limit",
        ),
        (
            "(?!b)(?:\\pL{1,40}\\d){1,9}".into(),
            "aaaa",
            "more memory than the heap limit",
        ),
        // Calls of groups, which are compiled in place: each doubles the pattern, and
        // each is inside the one before.
        (
            "(a\\g<1>?\\g<1>?)".into(),
            "aaaa",
            "more memory than the heap limit",
        ),
        (
            (0..12_000)
                .map(|i| format!("(\\g<{}>?a)", i + 2))
                .collect::<String>()
                + "(a)(?!b)",
            "aaaa",
            "nested too deeply",
        ),
        // Parts that the regex crate runs one by one.
        (
            (0..1000).map(|i| format!("a*b{i}|")).collect::<String>() + "(?!c)Z",
            "aaaa",
            "more memory than the heap limit",
        ),
        (
            (0..1000).map(|i| format!("(?!a*b{i})")).collect(),
            "aaaa",
            "more memory than the heap limit",
        ),
        // The groups of all times around a loop.
        (
            format!("(?:(?=a){}a{})*$", "(".repeat(20), ")".repeat(20)),
            &a,
            "more memory",
        ),
        // A part that can go over all of the text at each step.
        (
            "(?=(?:a{1,50}){1,50}b*c)a".into(),
            &a,
            "could take more than 3 s",
        ),
        (
            "(?=a)((?:a{1,50}){1,50})+\\1".into(),
            &a,
            "could take more than 3 s",
        ),
        ("a(".into(), "aaaa", "invalid regex pattern"),
    ] {
        let mut it = slowly_limited();
        it.def_global("pattern", mino_rs::Value::Str(gc::Gc::new(pattern)));
        it.def_global("text", mino_rs::Value::Str(gc::Gc::new(text.into())));
        let e = err_of(&mut it, "(re-find (re-pattern pattern) text)");
        assert!(e.contains("MCT001") && e.contains(reason), "{reason}: {e}");
    }
}

/// A pattern is compiled by recursion, through the groups that it calls, and on the stack
/// that the script is on. Together they stay within what the depth limit stands for: 500
/// levels of the script take up to 1.6 MB in a debug build.
#[test]
fn a_nested_pattern_does_not_overflow_the_stack() {
    let nest = |open: &str, inner: String, close: &str, n: usize| {
        format!("({}{inner}{})", open.repeat(n), close.repeat(n))
    };
    let chain = |calls: usize, n| -> String {
        let call = |i| nest("(?>", format!("\\g<{i}>?"), "a|b)*+", n);
        (2..calls + 2).map(call).collect::<String>() + "(a)(?!b)"
    };
    // Each group is compiled 19 times inside itself.
    let ring = |groups: usize, n| -> String {
        let call = |i| nest("(?:b", format!("\\g<{}>?", i % groups + 1), ")?", n);
        (1..=groups).map(call).collect::<String>() + "(?!z)"
    };
    let references = |groups: usize, n| -> String {
        let refer = |i| nest("(?:b", format!("(?:\\{i}|a)"), ")*", n);
        (2..groups + 2).map(refer).collect::<String>() + "(a)(?!b)"
    };
    let mut patterns = vec![chain(50, 60), ring(8, 60), references(40, 60)];
    patterns.extend((0..60).map(|n| chain(1, n)));
    patterns.extend((1..40).map(|n| chain(n, 2)));
    patterns.extend((1..10).map(|n| ring(1, n)));
    let run = move || {
        let (mut it, _) = limited();
        it.eval(
            "(defn at-depth [n p] (if (= n 0) \
               (try (re-find (re-pattern p) \"b\") :found (catch :default e (:mino/message e))) \
               (let [x (at-depth (dec n) p)] x)))",
        )
        .unwrap();
        let (mut found, mut refused) = (0, 0);
        for (i, pattern) in patterns.into_iter().enumerate() {
            it.def_global("p", mino_rs::Value::Str(gc::Gc::new(pattern)));
            for depth in [0, 40, 80, 120] {
                match it.eval_to_string(&format!("(at-depth {depth} p)")) {
                    Ok(r) if r == ":found" => {
                        found += 1;
                        assert!(i > 2, "{i}");
                    }
                    Ok(r) => {
                        refused += 1;
                        assert!(r.contains("nested too deeply"), "{r}");
                    }
                    Err(e) => assert!(e.contains(":depth"), "{e}"),
                }
            }
        }
        assert!(found > 50 && refused > 50, "{found} {refused}");
    };
    let thread = std::thread::Builder::new().stack_size(3 << 20);
    thread.spawn(run).unwrap().join().unwrap();
}

/// A host that watches the stack is asked before a nested pattern needs it, both by the
/// parser and by what compiles the pattern.
#[test]
fn a_host_can_watch_the_stack_of_a_pattern() {
    let nested = |open: &str, close| format!("{}a{}", open.repeat(60), close);
    for (pattern, stops) in [
        ("((a|b)*+c)(?!z)".to_string(), false),
        (nested("(", ""), true),
        (nested("(?>", &"|b)".repeat(60)), true),
    ] {
        let (mut it, _) = limited();
        it.eval("(re-find #\"a\" \"a\")").unwrap();
        let address = || {
            let local = 0_u8;
            std::hint::black_box(&local) as *const u8 as usize
        };
        let top = address();
        let most = if cfg!(debug_assertions) { 600 } else { 100 } << 10;
        it.set_check_hook(Box::new(move || match top - address() {
            used if used > most => Err(mino_rs::error::throw_str("stack")),
            _ => Ok(()),
        }));
        let r = it.eval_to_string(&format!("(re-find #\"{pattern}\" \"b\")"));
        assert_eq!(r.is_err_and(|e| e.contains("stack")), stops, "{pattern}");
    }
}

/// The host can stop a replacement between two matches.
#[test]
fn a_long_replacement_can_be_cancelled() {
    let mut it = Interpreter::sandboxed();
    let text = "ab ".repeat(2_000_000);
    it.def_global("text", mino_rs::Value::Str(gc::Gc::new(text)));
    let start = cpu_time();
    it.set_check_hook(Box::new(move || match cpu_time() - start {
        t if t > Duration::from_millis(20) => Err(mino_rs::error::throw_str("cancelled")),
        _ => Ok(()),
    }));
    let e = err_of(
        &mut it,
        "(count (clojure.string/replace text #\"\\w+\" \"x\"))",
    );
    assert!(e.contains("cancelled"), "{e}");
    let took = cpu_time() - start;
    assert!(took < Duration::from_millis(400), "{took:?}");
}

/// Splitting or replacing in a text of ordinary size is a small part of the
/// budget, however many matches there are.
#[test]
fn many_matches_are_cheap() {
    let text = "(loop [i 0 s \"ab, cd; \"] (if (< i 15) (recur (inc i) (str s s)) s))";
    for (src, result) in [
        (
            "(count (clojure.string/replace s #\"\\w+\" \"x\"))",
            "196608",
        ),
        ("(count (clojure.string/split s #\"[,;] \"))", "65536"),
        (
            "(count (clojure.string/replace s #\"(\\w)(\\w)\" \"$2$1\"))",
            "262144",
        ),
        (
            "(count (clojure.string/replace s #\"\\w(?=[a-z])\" \"\"))",
            "196608",
        ),
    ] {
        let (mut it, _) = limited();
        let r = it.eval_to_string(&format!("(let [s {text}] {src})"));
        assert_eq!(r.as_deref(), Ok(result), "{src}");
        // A debug build takes several times longer than a release build.
        let steps = it.interp().steps;
        assert!(steps < 8_000_000, "{src}: {steps}");
    }
}

/// The host can stop a primitive in the middle of building a big collection. A
/// set of a vector of a million took more than 30 seconds in one native call.
#[test]
fn building_big_collections_can_be_cancelled() {
    use mino_rs::{collections::vector::PVec, Value};
    let numbers = |step: i64| {
        let numbers = (0..200_000).map(|i| Value::Int(i * step)).collect::<PVec>();
        Value::Vector(gc::Gc::new(numbers))
    };
    let mut setup = Interpreter::sandboxed();
    setup.def_global("v", numbers(7));
    setup.def_global("w", numbers(14));
    let mut eval = |src: &str| setup.eval(src).unwrap_or_else(|e| panic!("{src}: {e}"));
    let globals = [
        ("v", numbers(7)),
        ("m", eval("(apply hash-map v)")),
        ("n", eval("(apply hash-map w)")),
        ("s", eval("(set v)")),
        ("set-text", eval("(str (set v))")),
        ("map-text", eval("(str (apply hash-map v))")),
    ];
    for src in [
        "(set v)",
        "(into #{} v)",
        "(into {} m)",
        "(apply hash-map v)",
        "(apply hash-set v)",
        "(apply assoc {} v)",
        "(apply conj #{} v)",
        "(merge m n)",
        "(merge-with + m n)",
        "(conj m n)",
        "(dissoc m 0 14)",
        "(disj s 0 7)",
        "(zipmap v v)",
        "(select-keys m v)",
        "(distinct v)",
        "(read-string set-text)",
        "(read-string map-text)",
    ] {
        let mut it = Interpreter::sandboxed();
        for (name, value) in &globals {
            it.def_global(name, value.clone());
        }
        // Stop at the second call after the primitive has begun. If it doesn't
        // let the hook run until it is done, there are no more calls.
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let c = calls.clone();
        it.set_check_hook(Box::new(move || {
            c.set(c.get() + 1);
            match c.get() {
                0..=3 => Ok(()),
                _ => Err(mino_rs::error::throw_str("cancelled")),
            }
        }));
        let e = err_of(&mut it, &format!("(do {src} 1)"));
        assert!(e.contains("cancelled"), "{src}: {e}");
        assert_eq!(calls.get(), 4, "{src}");
    }
}

/// The most memory this process ever used, in bytes. Linux only.
fn peak_rss() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    line.split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u64>()
        .unwrap()
        * 1024
}

/// The most memory that a process of its own uses to evaluate `src` in `threads`
/// threads, one after the other, with `steps` steps each.
#[cfg(target_os = "linux")]
fn peak_of(src: &str, threads: u32, steps: u64) -> u64 {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "in_a_process_of_its_own", "--nocapture"])
        .env("MINO_TEST_SRC", src)
        .env("MINO_TEST_THREADS", threads.to_string())
        .env("MINO_TEST_STEPS", steps.to_string())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{src}: {text}");
    let peak = text.lines().find_map(|l| l.split_once("peak=")).unwrap();
    peak.1.parse().unwrap()
}

/// The child of [`peak_of`]; does nothing on its own.
#[test]
fn in_a_process_of_its_own() {
    let Ok(src) = std::env::var("MINO_TEST_SRC") else {
        return;
    };
    let threads = std::env::var("MINO_TEST_THREADS").unwrap().parse().unwrap();
    let steps = std::env::var("MINO_TEST_STEPS").unwrap().parse().unwrap();
    for _ in 0..threads {
        let src = src.clone();
        let eval = move || {
            let (mut it, _) = limited();
            it.set_limits(Limits {
                steps: Some(steps),
                heap_bytes: Some(64 * MB),
                depth: Some(500),
            });
            // Don't take the machine down when the limit doesn't hold.
            it.set_check_hook(Box::new(|| match peak_rss() {
                peak if peak > 1024 * MB => Err(mino_rs::error::throw_str("too much memory")),
                _ => Ok(()),
            }));
            let _ = it.eval_to_string(&src);
        };
        std::thread::spawn(eval).join().unwrap();
    }
    println!("\npeak={}", peak_rss());
}

/// The memory limit holds for the process, whatever the collector counts: names
/// of a megabyte, numbers of a megabyte, and a list of the characters of a
/// string. The first used 11 GB.
#[test]
#[cfg(target_os = "linux")]
fn limited_scripts_use_limited_memory() {
    let mb = "(loop [i 0 s \"k\"] (if (< i 20) (recur (inc i) (str s s)) s))";
    let keep = |x: &str| format!("(loop [i 0 kept nil] (recur (inc i) (cons {x} kept)))");
    for src in [
        format!("(let [k (symbol {mb})] {})", keep("(gensym k)")),
        format!("(let [s (str \":\" {mb})] {})", keep("(read-string s)")),
        format!("(let [s {mb}] {})", keep("(keyword s \"a\")")),
        format!(
            "(let [k (symbol {mb})] (loop [i 0] (eval (list 'def (gensym k) i)) (recur (inc i))))"
        ),
        format!("(let [s (str {mb} {mb} {mb} {mb})] {})", keep("(seq s)")),
        format!("(let [s (str {mb} {mb} {mb} {mb})] (count (rest s)))"),
        format!(
            "(let [n (reduce (fn [a _] (*' a a)) 3N (range 22))] {})",
            keep("(+' n i)")
        ),
        // Compiled patterns, and the stack of one that backtracks.
        keep("(try (re-find (re-pattern (str \"\\\\w{100}\" i)) \"a\") (catch :default e nil))"),
        "(re-find (re-pattern (loop [i 0 s \"\\\\w\"] (if (< i 17) (recur (inc i) (str s s)) s))) \"a\")".into(),
        format!("(re-find #\"(?:(?=k)((((((((k)))))))))*$\" {mb})"),
        // Each reference to a large group makes a copy of it.
        "(let [many (fn [n x] (clojure.string/join (repeat n x)))] \
           (re-find (re-pattern (str \"(\" (many 20000 \"a\") \")\" (many 100 \"(?!c)\\\\1\"))) \"a\"))"
            .into(),
    ] {
        let peak = peak_of(&src, 1, 10_000_000);
        assert!(peak < 400 * MB, "{src}: {} MB", peak / MB);
    }
    // These need many times the steps in a debug build.
    let many = "(fn [n x] (clojure.string/join (repeat n x)))";
    for src in [
        // Each part of a pattern that the regex crate runs has a cache of its own.
        "(let [ab (fn [i] (if (< (mod (* i i i) 16381) 8190) \"a\" \"b\"))
               part (fn [i] (str \"(?!(?:a|b)*a(?:a|b){12}[^a-c\" (char (+ 20000 i)) \"])\"))
               pattern (str (clojure.string/join (map part (range 450))) \"a\")]
           (re-find (re-pattern pattern) (clojure.string/join (map ab (range 16000)))))"
            .to_string(),
        // So has each call of a group, also from inside itself.
        "(let [ab (fn [i] (if (< (mod (* i i i) 16381) 8190) \"a\" \"b\"))
               pattern (str \"((?:a|b)*a(?:a|b){12}[^a-c])?\"
                            (clojure.string/join (repeat 900 \"(?!\\\\g<1>)\")) \"a\")]
           (re-find (re-pattern pattern) (clojure.string/join (map ab (range 16000)))))"
            .to_string(),
        "(let [ab (fn [i] (if (< (mod (* i i i) 16381) 8190) \"a\" \"b\"))
               part (fn [i] (str \"(?!(?:a|b)*a(?:a|b){12}[^a-c\" (char (+ 20000 i)) \"])\"))
               pattern (str \"([ab]\" (clojure.string/join (map part (range 40))) \"\\\\g<1>?)\")]
           (re-find (re-pattern pattern) (clojure.string/join (map ab (range 16000)))))"
            .to_string(),
        // Each pattern calls a function for its match that uses the next one.
        "(let [t (loop [i 0 s \"a\"] (if (< i 18) (recur (inc i) (str s s)) s))
               f (fn f [n] (if (= n 0) \"x\" (clojure.string/replace-first t
                     (re-pattern (str \"(?:(?=a)(a))*(?:z\" n \")?\")) (fn [m] (f (dec n))))))]
           (f 60))"
            .to_string(),
        // A long pattern, and the pieces of a text.
        format!("(re-find (re-pattern (str {mb} {mb} {mb} {mb})) \"a\")"),
        format!("(clojure.string/split (str {mb} {mb} {mb}) #\"\")"),
        // Groups that call each other, which are compiled in place.
        "(re-find #\"(a\\g<2>?\\g<2>?)(a\\g<1>?)(?!b)\" \"aaaa\")".into(),
        // `fancy-regex` would rewrite it to 1.5 times the size at each level.
        "(let [p (loop [i 0 x \"a+b?a+\"] \
                   (if (< i 12) (recur (inc i) (str \"(?:\" x \")+b?(?:\" x \")+\")) x))] \
           (re-find (re-pattern (str \"(?!\" p \"z)Z\")) \"aaaa\"))"
            .into(),
        // The groups for each state that the text leads to, and for each branch that
        // backtracking can go back to, also of a group that is called.
        format!(
            "(let [many {many}] (re-find (re-pattern (many 6000 \"(a?)\")) (many 1000 \"a\")))"
        ),
        format!(
            "(let [many {many} p (str \"(?:(?!b)(?:b??\" (many 40 \"()\") \"){{50}}a)*$\")] \
               (re-find (re-pattern p) (many 20000 \"a\")))"
        ),
        format!(
            "(let [many {many} p (str \"(?<x>(?:b??\" (many 40 \"()\") \"){{10}})(?:(?!b)\" \
                                    (many 20 \"\\\\g<x>\") \"a)*$\")] \
               (re-find (re-pattern p) (many 2000 \"a\")))"
        ),
    ] {
        let peak = peak_of(&src, 1, 1_000_000_000);
        assert!(peak < 400 * MB, "{src}: {} MB", peak / MB);
    }
    // A list that is too large is refused before it is made: here one of the 2.6
    // million characters of a string, which took 490 MB.
    let src = "(let [s (loop [i 0 s \"kkkkk\"] (if (< i 19) (recur (inc i) (str s s)) s))] \
                 (count (rest s)))";
    let peak = peak_of(src, 1, 10_000_000);
    assert!(peak < 100 * MB, "{src}: {} MB", peak / MB);
}

/// A thread's interpreters are freed when it ends: 6 MB each.
#[test]
#[cfg(target_os = "linux")]
fn threads_that_end_leave_no_interpreters_behind() {
    let (one, many) = (peak_of("(+ 1 2)", 1, 1000), peak_of("(+ 1 2)", 30, 1000));
    assert!(
        many < one + 40 * MB,
        "{} MB, then {} MB",
        one / MB,
        many / MB
    );
}

/// A long loop doesn't pay for the names the interpreter makes for itself, nor
/// for the ordinary ones it reads.
#[test]
fn ordinary_names_are_free() {
    let (mut it, _) = limited();
    let src = "(loop [i 0] (if (< i 20000) \
                 (do (clojure.string/identity i) (keyword \"some.name.space\" \"a-name\") \
                     (let [{:keys [an-ordinary-name]} {:an-ordinary-name i}] an-ordinary-name) \
                     (recur (inc i))) \
                 i))";
    let r = it.eval_to_string(src);
    assert_eq!(r.as_deref(), Ok("20000"));
    assert!(it.interp().heap < MB / 4, "{}", it.interp().heap);
}

/// A script that keeps little is hardly ever interrupted to look for garbage.
/// Building a small collection item by item took two or three times as long when
/// that happened for every 8 MB.
#[test]
fn a_small_heap_is_rarely_collected() {
    /// Counts how often the collector comes by.
    struct Marked(std::rc::Rc<std::cell::Cell<u32>>);
    impl gc::Finalize for Marked {}
    // SAFETY: it owns nothing that is garbage-collected.
    unsafe impl gc::Trace for Marked {
        unsafe fn trace(&self) {
            self.0.set(self.0.get() + 1);
        }
        unsafe fn root(&self) {}
        unsafe fn unroot(&self) {}
        fn finalize_glue(&self) {}
    }
    let (mut it, _) = limited();
    let marks = std::rc::Rc::new(std::cell::Cell::new(0));
    let _live = gc::Gc::new(Marked(marks.clone()));
    // It makes about 330 MB of garbage.
    let n = it.eval_to_string("(count (reduce conj #{} (range 20000)))");
    assert_eq!(n.as_deref(), Ok("20000"));
    assert!((1..20).contains(&marks.get()), "{}", marks.get());
}

/// Garbage from big-number arithmetic is collected as the script runs.
#[test]
fn big_number_garbage_is_collected() {
    let (mut it, peak) = limited();
    // 2,000 sums of 200 KB each.
    let sums = "(let [x (reduce (fn [a _] (*' a a)) 3N (range 20))] \
                  (reduce (fn [a _] (+' a x)) 0N (range 2000)) 1)";
    assert_eq!(it.eval_to_string(sums).unwrap(), "1");
    assert!(peak.get() < 100 * MB as usize, "{}", peak.get());
}

/// Inputs that overflowed the Rust stack or panicked, and so took the host
/// down with them.
#[test]
fn hostile_input_is_an_error_not_a_crash() {
    let deep = |f: &str| format!("(reduce (fn [a _] {f}) 'x (range 100000))");
    let convergents = "(loop [a 1N b 1N i 0] \
                         (if (< i 60000) (recur b (+' a b) (inc i)) [(/ a b) (/ b (+' a b))]))";
    for src in [
        format!("(= {} {})", deep("#{a}"), deep("#{a}")),
        format!("(eval (list 'let [{} 1] 1))", deep("[a]")),
        format!("(eval (list 'quasiquote {}))", deep("[a]")),
        format!("(let [[p q] {convergents}] (< p q))"),
        "(read-string (apply str (repeat 100000 \"'\")))".into(),
        "(read-string (str \"#(f \" (apply str (repeat 100000 \"% \")) \")\"))".into(),
        "(keyword \"\" \"a\")".into(),
        "(symbol \"\" \"a\")".into(),
        "(range -9223372036854775808 9223372036854775807 9223372036854775807)".into(),
        "(clojure.string/replace \"a\" #\"a\" \"\\\\é\")".into(),
        "(first)".into(),
        "(re-find #\"(a|\\1b)(?!b)\" 1)".into(),
    ] {
        let (mut it, _) = limited();
        // Which of the two it is doesn't matter here.
        let _ = it.eval_to_string(&src);
        assert_eq!(it.eval_to_string("(+ 1 2)").unwrap(), "3", "{src}");
    }
}

/// A sandboxed interpreter is reused after it is dropped. Nothing one script
/// does may be visible to the next, which can belong to another role.
#[test]
fn a_reused_interpreter_is_like_new() {
    let mut fresh = Interpreter::sandboxed();
    let names = "[@tap-fns @listener-registry (str/upper-case \"x\") (map inc [1])]";
    let before = fresh.eval_to_string(names).unwrap();
    drop(fresh);

    let mut it = Interpreter::sandboxed();
    it.register_prim_fn("host/secret", |_, _| Ok(mino_rs::Value::Int(42)));
    it.def_global("injected", mino_rs::Value::Int(1));
    it.set_limits(Limits {
        steps: Some(1_000_000),
        ..Default::default()
    });
    it.set_check_hook(Box::new(|| panic!("the last script's hook")));
    it.eval(
        "(def leaked 1) (def map (fn [& _] :hijacked)) (def upper-case nil) \
         (defmacro when [& _] :hijacked) (swap! tap-fns conj 1) (reset! listener-registry 1) \
         (require '[clojure.set :as str]) (print \"output\")",
    )
    .unwrap_or_else(|e| panic!("every form must run: {e}"));
    drop(it);

    let mut it = Interpreter::sandboxed();
    for gone in ["leaked", "injected", "(host/secret)"] {
        let e = err_of(&mut it, gone);
        assert!(e.contains("unbound symbol"), "{gone}: {e}");
    }
    assert_eq!(it.eval_to_string(names).unwrap(), before);
    assert_eq!(it.eval_to_string("(when true 1)").unwrap(), "1");
    assert_eq!(it.take_output(), "");
    // Neither the limits nor the hook are left.
    it.eval("(loop [i 0] (if (< i 300000) (recur (inc i)) i))")
        .unwrap_or_else(|e| panic!("{e}"));
}

/// The host's closures are dropped with the interpreter: one can hold a
/// database connection.
#[test]
fn dropping_an_interpreter_drops_host_closures() {
    let held = std::rc::Rc::new(());
    let mut it = Interpreter::sandboxed();
    let h = held.clone();
    it.register_prim_fn("host/held", move |_, _| {
        let _ = &h;
        Ok(mino_rs::Value::Nil)
    });
    it.eval("(def f host/held) (f)")
        .unwrap_or_else(|e| panic!("{e}"));
    drop(it);
    assert_eq!(std::rc::Rc::strong_count(&held), 1);
}

/// A thread that kept interpreters, in the pool or in a thread-local of its
/// own, exits cleanly.
#[test]
fn threads_with_interpreters_exit_cleanly() {
    thread_local! {
        static MINE: std::cell::RefCell<Option<Interpreter>> = const { std::cell::RefCell::new(None) };
    }
    for keep_own in [false, true] {
        std::thread::spawn(move || {
            if keep_own {
                MINE.with(|m| *m.borrow_mut() = Some(Interpreter::sandboxed()));
            }
            for _ in 0..3 {
                let mut it = Interpreter::sandboxed();
                assert_eq!(it.eval_to_string("(reduce + (range 10))").unwrap(), "45");
            }
        })
        .join()
        .expect("the thread panicked");
    }
}

/// A panic in a host primitive leaves the next interpreter whole.
#[test]
fn a_panicking_primitive_does_not_spoil_the_pool() {
    let caught = std::panic::catch_unwind(|| {
        let mut it = Interpreter::sandboxed();
        it.register_prim_fn("host/boom", |_, _| panic!("boom"));
        it.eval("(def map nil) (host/boom)").err()
    });
    assert!(caught.is_err());
    let mut it = Interpreter::sandboxed();
    it.set_limits(Limits {
        steps: Some(100_000),
        ..Default::default()
    });
    assert_eq!(it.eval_to_string("(map inc [1])").unwrap(), "(2)");
    assert_limit(&err_of(&mut it, "(loop [] (recur))"), ":steps");
}

/// So does one that the host catches before it drops the interpreter, however
/// often: each leaves the depth it had reached.
#[test]
fn a_caught_panic_does_not_use_up_the_depth() {
    for round in 0..20 {
        let mut it = Interpreter::sandboxed();
        it.set_limits(Limits {
            depth: Some(100),
            ..Default::default()
        });
        assert_eq!(
            it.eval_to_string("(+ 1 (+ 2 3))").as_deref(),
            Ok("6"),
            "{round}"
        );
        it.register_prim_fn("host/boom", |_, _| panic!("boom"));
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = it.eval("(+ 1 (+ 2 (+ 3 (host/boom))))");
        }));
        assert!(caught.is_err());
    }
}
