//! ALTER EXTENSION pg_mentat UPDATE needs a chain of sql/pg_mentat--A--B.sql
//! scripts from every released version to the newest one. A next-release
//! script that starts from an older patch release (1.17.1 -> 1.18.0 after
//! 1.17.2 shipped) leaves the latest release stranded.

#[test]
fn every_version_reaches_the_newest_by_upgrade_scripts() {
    use std::collections::{HashMap, HashSet};
    let ver = |s: &str| -> Vec<u32> { s.split('.').map(|n| n.parse().unwrap()).collect() };
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/sql");
    let mut edges: HashMap<String, Vec<String>> = HashMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        // pg_mentat--A--B.sql (pg_mentat--1.0.0.sql is an install script).
        let edge = name
            .strip_prefix("pg_mentat--")
            .and_then(|r| r.strip_suffix(".sql"))
            .and_then(|r| r.split_once("--"));
        if let Some((from, to)) = edge {
            edges.entry(from.into()).or_default().push(to.into());
        }
    }
    let newest = edges
        .values()
        .flatten()
        .max_by_key(|v| ver(v))
        .unwrap()
        .clone();
    let control = include_str!("../pg_mentat.control");
    let default = control
        .lines()
        .find_map(|l| l.strip_prefix("default_version = '"))
        .and_then(|l| l.strip_suffix('\''))
        .unwrap();
    // Every version any script mentions, as a start or a target, plus the
    // control file's default: a version that only appears as a target (the
    // latest release, before its next edge exists) must reach the newest too.
    let mut versions: HashSet<String> = edges.keys().cloned().collect();
    versions.extend(edges.values().flatten().cloned());
    versions.insert(default.to_string());
    for from in versions {
        let (mut seen, mut todo) = (HashSet::new(), vec![from.clone()]);
        while let Some(v) = todo.pop() {
            if seen.insert(v.clone()) {
                todo.extend(edges.get(&v).into_iter().flatten().cloned());
            }
        }
        assert!(seen.contains(&newest), "no upgrade path {from} -> {newest}");
    }
}

/// 1.18.0 -> 1.19.1 is the released 1.18.0 -> 1.19.0 script with the
/// upgrade-locks section in front (#428), and that script stays as released:
/// a 1.18.0 database updating to 1.19.0 or later must run the same SQL as
/// ones that already did, apart from the locking.
#[test]
fn the_1_19_1_edge_is_the_1_19_0_script() {
    let released = include_str!("../sql/pg_mentat--1.18.0--1.19.0.sql");
    let edge = include_str!("../sql/pg_mentat--1.18.0--1.19.1.sql");
    // FNV-1a of the file as tagged v1.19.0 (100677 bytes).
    let fnv = released.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    });
    assert_eq!(
        (fnv, released.len()),
        (0x87843720521e9874, 100677),
        "pg_mentat--1.18.0--1.19.0.sql changed since v1.19.0"
    );
    let tail = |s: &'static str| &s[s.find("-- === pg-subs ===").unwrap()..];
    assert_eq!(tail(edge), tail(released));
    let head = &edge[..edge.find("-- === pg-subs ===").unwrap()];
    assert!(head.contains("-- === upgrade-locks (#428) ===\n"));
    // The lock section is the only thing ahead of the 1.19.0 script.
    assert_eq!(head.lines().filter(|l| l.starts_with("-- === ")).count(), 1);
}

/// 1.18.0 -> 1.22.0 is the released scripts of the steps it replaces, one after the other,
/// except for how it locks and for what it does about excised entities.
#[test]
fn the_1_22_0_edge_from_1_18_0_is_the_released_scripts() {
    // From the first section on. A script without one has only comments.
    let sections = |script: &'static str| -> &'static str {
        match script.find("\n-- === ") {
            Some(at) => &script[at + 1..],
            None => {
                assert!(script.lines().all(|l| l.is_empty() || l.starts_with("--")));
                ""
            }
        }
    };
    let cut = |script: &str, from: &str, to: &str| -> String {
        assert_eq!(script.matches(from).count(), 1, "{from}");
        let start = script.find(from).unwrap();
        let end = start + script[start..].find(to).expect(to);
        format!("{}{}", &script[..start], &script[end..])
    };
    let rest = |script: &str| {
        let script = cut(
            script,
            "-- === upgrade-locks (#428) ===\n",
            "-- === pg-subs ===\n",
        );
        cut(
            &script,
            "-- Entities excised before 1.19.0 (#396).",
            "$excised$;\n",
        )
    };
    let released = [
        include_str!("../sql/pg_mentat--1.18.0--1.19.1.sql"),
        include_str!("../sql/pg_mentat--1.19.1--1.20.0.sql"),
        include_str!("../sql/pg_mentat--1.20.0--1.21.0.sql"),
        include_str!("../sql/pg_mentat--1.21.0--1.21.1.sql"),
        include_str!("../sql/pg_mentat--1.21.1--1.22.0.sql"),
    ]
    .map(sections)
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n");
    let edge = sections(include_str!("../sql/pg_mentat--1.18.0--1.22.0.sql"));
    assert_eq!(rest(edge), rest(&released));
}

/// The part about excised entities runs as superuser over tables of other roles. It looks at a
/// store only after the checks of the released script, word for word.
#[test]
fn the_1_22_0_edge_from_1_18_0_checks_a_store_as_released() {
    let checks = |script: &'static str| {
        let from = script.find("        tabs := ARRAY['schema', 'idents', 'fulltext']");
        let checks = &script[from.expect("the checks")..];
        let skip = "            CONTINUE;\n        END IF;\n";
        let checks = &checks[..checks.find(skip).expect("their end") + skip.len()];
        // Without the advice at the end of the WARNING: the released one could delete what
        // was written to an entity after its excision.
        let advice = checks.find("Their current values may ").expect("advice");
        let args = checks.rfind("st.store_name, bad").expect("its arguments");
        format!("{}{}", &checks[..advice], &checks[args..])
    };
    let released = checks(include_str!("../sql/pg_mentat--1.18.0--1.19.1.sql"));
    assert!(released.contains("owned by more than one role"));
    assert_eq!(
        checks(include_str!("../sql/pg_mentat--1.18.0--1.22.0.sql")),
        released
    );
}

/// An upgraded database gets the pg_gaps helpers of a fresh install, from the
/// 1.21.1 -> 1.22.0 script or from a later one that replaces them.
#[test]
fn upgrades_have_the_fresh_pg_gaps_helpers() {
    let fresh = include_str!("../sql/33_pg_gaps_helpers.sql");
    let edge = include_str!("../sql/pg_mentat--1.21.1--1.22.0.sql");
    let later = include_str!("../sql/pg_mentat--1.22.0--1.23.0.sql");
    for def in fresh.split("CREATE OR REPLACE FUNCTION ").skip(1) {
        let def = def.split("\n\n-- ").next().unwrap().trim();
        assert!(later.contains(def) || edge.contains(def), "{def}");
    }
}

/// The 1.22.0 -> 1.23.0 upgrade defines the mentat.edn operators and their
/// classes as a fresh install does.
#[test]
fn the_1_23_0_edge_has_the_fresh_edn_operators() {
    let edge = include_str!("../sql/pg_mentat--1.22.0--1.23.0.sql");
    let fresh: Vec<&str> = include_str!("../sql/34_edn_operators.sql")
        .lines()
        .filter(|l| !l.starts_with("--"))
        .collect();
    let fresh = fresh.join("\n");
    let statements: Vec<_> = fresh
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    assert_eq!(statements.len(), 4);
    for s in statements {
        assert!(edge.contains(s), "{s}");
    }
}

/// The 1.22.0 -> 1.23.0 upgrade gives each function and view that it replaces the definition
/// a fresh install has.  scripts/pg/check-upgrade.sh finds one that it forgets.
#[test]
fn the_1_23_0_edge_has_the_fresh_definitions() {
    let edge = include_str!("../sql/pg_mentat--1.22.0--1.23.0.sql");
    let mut fresh = String::from(include_str!("lib.rs"));
    fresh += include_str!("functions/script.rs");
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/sql")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if name.ends_with(".sql") && !name.starts_with("pg_mentat--") {
            fresh += &std::fs::read_to_string(&path).unwrap();
        }
    }
    // From the name to the end: of the body, its closing dollar quote and what follows it.
    let mut functions = 0;
    for def in edge.split("CREATE OR REPLACE FUNCTION ").skip(1) {
        let name = &def[..def.find('(').unwrap()];
        let body = def.find("AS $").expect(name) + 3;
        let tag = &def[body..body + def[body + 1..].find('$').unwrap() + 2];
        let rest = body + tag.len() + def[body + tag.len()..].find(tag).expect(name) + tag.len();
        // The one inside an EXECUTE has no semicolon.
        let end = rest + def[rest..].find([';', '\n']).expect(name);
        assert!(fresh.contains(&def[..end]), "{name}");
        functions += 1;
    }
    assert!(functions > 90, "{functions}");
    let views = include_str!("../sql/monitoring_views.sql");
    let views = &views[views.find("-- mentat.index_health").unwrap()..];
    assert!(edge.contains(views));
}

/// The upgrade to 1.23.0 gives the functions that write their new C symbols as a fresh
/// install does, after everything else: a definition that came later would undo it.
#[test]
fn the_1_23_0_edge_ends_with_the_write_symbols() {
    let block = |s: &'static str| &s[s.find("DO $write_symbols$").expect("the block")..];
    assert_eq!(
        block(include_str!("../sql/pg_mentat--1.22.0--1.23.0.sql")),
        block(include_str!("../sql/27_dump_config.sql"))
    );
}
