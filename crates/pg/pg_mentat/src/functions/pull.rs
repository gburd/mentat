//! Pull: an entity, and the entities it refers to, as nested JSON.
//!
//! [`Puller::fetch`] walks the pattern level by level and reads what a level
//! needs for all of its entities at once, so the number of SQL queries grows
//! with the depth of the pattern, not with the number of entities.
//! [`Puller::entity`] then builds the maps from memory.

use crate::error::MentatError;
use crate::functions::compile::Compiler;
use crate::functions::limits;
use crate::functions::query::{
    resolve_schema_prefix, resolve_store_id, select_cached, TemporalOption,
};
use crate::functions::term::Term;
use crate::functions::value::{Scalar, Style, Ty};
use pgrx::prelude::*;
use pgrx::spi::SpiClient;
use pgrx::JsonB;
use serde_json::{json, Value as Json};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Default limit for cardinality-many results (Datomic default is 1000).
const DEFAULT_MANY_LIMIT: usize = 1000;

/// The most entities one pulled entity can expand to.  Recursion over a graph
/// follows every path, and the paths can grow without end.
const MAX_EXPANSIONS: usize = 1_000_000;

// ---------------------------------------------------------------------------
// Pull pattern AST
// ---------------------------------------------------------------------------

/// An attribute of a pull pattern and its options.
#[derive(Debug, Clone)]
struct AttrSpec {
    /// As the user wrote it: the key in the result, unless renamed.
    ident: String,
    /// True if this is a reverse lookup (underscore prefix on name).
    reverse: bool,
    /// The forward ident used for schema lookups when `reverse` is true.
    forward_ident: String,
    rename: Option<String>,
    default: Option<edn::Value>,
    limit: Option<LimitSpec>,
}

impl AttrSpec {
    fn key(&self) -> &str {
        self.rename.as_deref().unwrap_or(&self.ident)
    }

    fn limit(&self) -> usize {
        match self.limit {
            Some(LimitSpec::Count(n)) => n,
            Some(LimitSpec::Unlimited) => usize::MAX,
            None => DEFAULT_MANY_LIMIT,
        }
    }
}

/// A single element in a pull pattern.
#[derive(Debug, Clone)]
enum PullAttrSpec {
    /// An attribute, e.g. `:person/name` or `(:person/name :as "Name")`.
    Attribute(AttrSpec),
    /// Follow a ref, e.g. `{:person/friends [:person/name]}`.
    MapSpec(AttrSpec, Vec<PullAttrSpec>),
    /// Follow a ref with the pattern this stands in, e.g. `{:person/friends
    /// ...}` or `{:person/friends 6}`.
    RecursiveSpec(AttrSpec, RecursionDepth),
    /// Wildcard `*`: every attribute.
    Wildcard,
}

impl PullAttrSpec {
    fn attr(&self) -> Option<&AttrSpec> {
        match self {
            PullAttrSpec::Attribute(a)
            | PullAttrSpec::MapSpec(a, _)
            | PullAttrSpec::RecursiveSpec(a, _) => Some(a),
            PullAttrSpec::Wildcard => None,
        }
    }
}

#[derive(Debug, Clone)]
enum LimitSpec {
    /// A specific numeric limit.
    Count(usize),
    /// No limit (`:limit nil`).
    Unlimited,
}

#[derive(Debug, Clone)]
enum RecursionDepth {
    /// Fixed depth limit.
    Bounded(usize),
    /// Unlimited recursion (`...`).
    Unbounded,
}

type PullError = Box<dyn std::error::Error + Send + Sync>;

// ---------------------------------------------------------------------------
// SQL functions
// ---------------------------------------------------------------------------

/// The options of a pull: edn_q's temporal keys and `"tagged"`.
fn parse_options(options: &Json) -> Result<(TemporalOption, Style), PullError> {
    let invalid = |message: String| -> PullError {
        format!(":db.error/invalid-pull-options {message}").into()
    };
    let mut temporal = TemporalOption::default();
    let mut style = Style::Pull;
    if options.is_null() {
        return Ok((temporal, style));
    }
    let Some(options) = options.as_object() else {
        return Err(invalid("options must be a JSON object".to_string()));
    };
    for (k, v) in options {
        match (k.as_str(), v) {
            (_, Json::Null) => {}
            ("asOf" | "since", v) => {
                let t = v
                    .as_i64()
                    .ok_or_else(|| invalid(format!("\"{k}\" must be an integer tx id, got {v}")))?;
                if k == "asOf" {
                    temporal.as_of = Some(t);
                } else {
                    temporal.since = Some(t);
                }
            }
            ("tagged", Json::Bool(false)) => {}
            ("tagged", Json::Bool(true)) => style = Style::Tagged,
            ("tagged", v) => return Err(invalid(format!("\"tagged\" must be a boolean, got {v}"))),
            ("history", _) => {
                return Err(invalid(
                    "\"history\" does not apply to pull (a pull shows one basis, not the log); \
                     use edn_q with a [?e ?a ?v ?tx ?added] pattern"
                        .to_string(),
                ))
            }
            (other, _) => {
                return Err(invalid(format!(
                    "unknown option \"{other}\" (expected asOf, since, tagged)"
                )))
            }
        }
    }
    Ok((temporal, style))
}

/// Pull entity data using a pull pattern.
///
/// Supports:
///   - Simple attributes: `[:person/name :person/age]`
///   - Wildcard: `[*]`
///   - Nested/map specs: `[{:person/friends [:person/name]}]`
///   - Reverse lookups: `[:person/_friends]`
///   - Recursion: `[:person/name {:person/friends ...}]` or `{:person/friends 6}`
///   - Limits: `[(:person/friends :limit 5)]`
///   - Defaults: `[(:person/email :default "none")]`
///   - Rename: `[(:person/name :as "Name")]`
///   - Wildcard with map overrides: `[* {:person/friends [:person/name]}]`
#[pg_extern(name = "edn_pull")]
pub fn mentat_pull(pattern: &str, entity_id: i64) -> Result<JsonB, PullError> {
    pull("default", pattern, entity_id)
}

/// `edn_pull(pattern, entity_id, options)`: [`mentat_pull`] on a historical
/// basis. `options` takes edn_q's temporal keys: `{"asOf": T}` pulls the state
/// after tx T, `{"since": S}` only the current datoms transacted after S, both
/// the assertions with S < tx <= T not retracted by T; `{}` is the current
/// state. `{"tagged": true}` returns values with their types, as in edn_q.
#[pg_extern(name = "edn_pull")]
pub fn mentat_pull_with_options(
    pattern: &str,
    entity_id: i64,
    options: JsonB,
) -> Result<JsonB, PullError> {
    pull_with_options("default", pattern, entity_id, options)
}

/// `pull(store, pattern, entity_id, options)`: [`pull`] with
/// [`mentat_pull_with_options`]'s options.
#[pg_extern(name = "pull")]
pub fn pull_with_options(
    store: &str,
    pattern: &str,
    entity_id: i64,
    options: JsonB,
) -> Result<JsonB, PullError> {
    limits::run(|| {
        let (temporal, style) = parse_options(&options.0)?;
        let mut maps = pull_entities(store, pattern, &[entity_id], &temporal, style)?;
        Ok(JsonB(maps.pop().unwrap_or(Json::Null)))
    })
}

/// Pull entity data using a pull pattern from a named store.
///
/// Supports the same pull patterns as edn_pull but operates on the specified store.
///
/// # Example
/// ```sql
/// SELECT mentat_pull_in_store('my_store', '[:person/name :person/age]', 123);
/// ```
#[pg_extern]
pub fn pull(store: &str, pattern: &str, entity_id: i64) -> Result<JsonB, PullError> {
    pull_with_options(store, pattern, entity_id, JsonB(Json::Null))
}

/// Pull entity data for multiple entities using a pull pattern.
///
/// This is the batched counterpart to `edn_pull`: a level of the pattern is
/// read with the same few queries for one entity or for thousands.
///
/// Returns a JSONB array with one result per entity ID, in their order.
///
/// Example:
/// ```sql
/// SELECT mentat_pull_many('[:person/name :person/age]', ARRAY[100, 101, 102]);
/// ```
#[pg_extern]
pub fn mentat_pull_many(pattern: &str, entity_ids: Vec<i64>) -> Result<JsonB, PullError> {
    pull_many("default", pattern, entity_ids)
}

/// Pull entity data for multiple entities from a named store using a pull pattern.
///
/// This is the batched counterpart to `mentat_pull_in_store`.
///
/// # Example
/// ```sql
/// SELECT mentat_pull_many_in_store('my_store', '[:person/name :person/age]', ARRAY[100, 101, 102]);
/// ```
#[pg_extern]
pub fn pull_many(store: &str, pattern: &str, entity_ids: Vec<i64>) -> Result<JsonB, PullError> {
    limits::run(|| {
        let now = TemporalOption::default();
        let maps = pull_entities(store, pattern, &entity_ids, &now, Style::Pull)?;
        Ok(JsonB(Json::Array(maps)))
    })
}

/// Pull `pattern` on each of `ids`, on the given basis; also edn_q's
/// find-pull.
pub(crate) fn pull_entities(
    store: &str,
    pattern: &str,
    ids: &[i64],
    temporal: &TemporalOption,
    style: Style,
) -> Result<Vec<Json>, PullError> {
    let invalid =
        |message: String| -> PullError { MentatError::InvalidPullPattern { message }.into() };
    let parsed = edn::parse::value(pattern).map_err(|e| {
        invalid(format!(
            "Failed to parse pull pattern as EDN: {e}. \
             Expected a vector like [:person/name :person/age] or [*]."
        ))
    })?;
    let edn::Value::Vector(items) = parsed.without_spans() else {
        return Err(invalid(
            "Pull pattern must be a vector. Expected: [:person/name :person/age] or [*] or \
             [{:person/friends [:person/name]}]. Got a non-vector EDN value."
                .to_string(),
        ));
    };
    let pattern = parse_pull_pattern(&items)?;
    let wildcard = [PullAttrSpec::Wildcard];
    let prefix = resolve_schema_prefix(store);
    let store_id = resolve_store_id(&prefix)?;
    let mut puller = Puller {
        compiler: Compiler::new(&prefix, store, store_id, temporal, &[]),
        style,
        wildcard: &wildcard,
        attrs: HashMap::new(),
        by_ident: HashMap::new(),
        forward: HashMap::new(),
        reverse: HashMap::new(),
        idents: HashMap::new(),
    };
    Spi::connect(|client| puller.fetch(client, &pattern, ids))?;
    let left = recursions(&pattern);
    ids.iter()
        .map(|id| {
            let mut expansions = 0;
            let map = puller.entity(&pattern, &left, *id, &mut Vec::new(), &mut expansions)?;
            Ok(Json::Object(map))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Pattern parsing
// ---------------------------------------------------------------------------

/// Parse a pull pattern vector into a list of PullAttrSpec.
fn parse_pull_pattern(items: &[edn::Value]) -> Result<Vec<PullAttrSpec>, PullError> {
    let mut specs = Vec::new();
    let mut items = items.iter().peekable();
    while let Some(item) = items.next() {
        match item {
            edn::Value::PlainSymbol(sym) if sym.name() == "*" => {
                specs.push(PullAttrSpec::Wildcard);
            }
            edn::Value::Map(map) => {
                for (k, v) in map {
                    let attr = parse_attribute(k)?;
                    specs.push(match v {
                        edn::Value::Vector(sub) => {
                            PullAttrSpec::MapSpec(attr, parse_pull_pattern(sub)?)
                        }
                        edn::Value::PlainSymbol(sym) if sym.name() == "..." => {
                            PullAttrSpec::RecursiveSpec(attr, RecursionDepth::Unbounded)
                        }
                        edn::Value::Integer(n) => PullAttrSpec::RecursiveSpec(
                            attr,
                            RecursionDepth::Bounded(usize::try_from(*n).unwrap_or(0)),
                        ),
                        _ => {
                            return Err(format!(
                                ":db.error/invalid-pull-pattern Map spec value must be a \
                                 sub-pattern vector, '...' (unbounded recursion), or integer \
                                 depth limit, got: {v}. \
                                 Examples: {{:attr [:sub-attr]}}, {{:attr ...}}, {{:attr 3}}"
                            )
                            .into());
                        }
                    });
                }
            }
            item => {
                let mut attr = parse_attribute(item)?;
                // `:attr :as :name`, the form of a pull in :find.
                if matches!(item, edn::Value::Keyword(_))
                    && matches!(items.peek(), Some(edn::Value::Keyword(k)) if is_word(k, "as"))
                {
                    items.next();
                    attr.rename = Some(parse_name(items.next())?);
                }
                specs.push(PullAttrSpec::Attribute(attr));
            }
        }
    }
    Ok(specs)
}

/// Whether `k` is the keyword `:<word>`, with no namespace.
fn is_word(k: &edn::symbols::Keyword, word: &str) -> bool {
    k.namespace().is_none() && k.name() == word
}

/// Parse an attribute: `:person/name`, an expression like `(:person/name
/// :limit 5 :default "none" :as "Name")`, or its older forms `(limit
/// :person/name 5)` and `(default :person/name "none")`.
fn parse_attribute(item: &edn::Value) -> Result<AttrSpec, PullError> {
    let items: Vec<edn::Value> = match item {
        edn::Value::Keyword(_) => vec![item.clone()],
        edn::Value::List(l) => l.iter().cloned().collect(),
        edn::Value::Vector(v) => v.clone(),
        _ => Vec::new(),
    };
    match items.as_slice() {
        [edn::Value::PlainSymbol(f), edn::Value::Keyword(k), value]
            if matches!(f.name(), "limit" | "default") =>
        {
            let mut attr = parse_keyword(k);
            if f.name() == "limit" {
                attr.limit = Some(parse_limit_value(value)?);
            } else {
                attr.default = Some(value.clone());
            }
            Ok(attr)
        }
        [edn::Value::Keyword(k), options @ ..] => {
            let mut attr = parse_keyword(k);
            for option in options.chunks(2) {
                let edn::Value::Keyword(name) = &option[0] else {
                    return Err(format!(
                        ":db.error/invalid-pull-pattern Expected keyword modifier (:limit, \
                         :default, or :as) in attribute expression, got: {}",
                        option[0]
                    )
                    .into());
                };
                let value = option.get(1);
                match (name.name(), value) {
                    ("as", value) => attr.rename = Some(parse_name(value)?),
                    ("limit", Some(value)) => attr.limit = Some(parse_limit_value(value)?),
                    ("default", Some(value)) => attr.default = Some(value.clone()),
                    ("limit" | "default", None) => {
                        return Err(format!(
                            ":db.error/invalid-pull-pattern :{} requires a value. \
                             Example: (:attr :limit 10)",
                            name.name()
                        )
                        .into())
                    }
                    (other, _) => {
                        return Err(format!(
                            ":db.error/invalid-pull-pattern Unknown attribute modifier :{other}. \
                             Valid modifiers: :limit, :default, :as"
                        )
                        .into())
                    }
                }
            }
            Ok(attr)
        }
        _ => Err(format!(
            ":db.error/invalid-pull-pattern Unsupported pull pattern element: {item}. \
             Valid elements: keyword attributes (:ns/name), wildcard (*), \
             map specs ({{:attr [...]}}), or attribute expressions ((:attr :limit N))"
        )
        .into()),
    }
}

/// The name an `:as` gives: a string, or a keyword, whose name has its colon.
fn parse_name(value: Option<&edn::Value>) -> Result<String, PullError> {
    match value {
        Some(edn::Value::Text(s)) => Ok(s.to_string()),
        Some(edn::Value::Keyword(k)) => Ok(k.to_string()),
        _ => Err(
            ":db.error/invalid-pull-pattern :as value must be a string or a keyword. \
                  Example: (:attr :as \"Display Name\")"
                .into(),
        ),
    }
}

/// The attribute a keyword names. `:person/_friends` is the reverse of
/// `:person/friends`.
fn parse_keyword(kw: &edn::symbols::Keyword) -> AttrSpec {
    let ident = kw.to_string();
    let forward = kw
        .name()
        .strip_prefix('_')
        .map(|name| match kw.namespace() {
            Some(ns) => format!(":{ns}/{name}"),
            None => format!(":{name}"),
        });
    AttrSpec {
        reverse: forward.is_some(),
        forward_ident: forward.unwrap_or_else(|| ident.clone()),
        ident,
        rename: None,
        default: None,
        limit: None,
    }
}

/// Parse a limit value: integer or nil.
fn parse_limit_value(val: &edn::Value) -> Result<LimitSpec, PullError> {
    match val {
        edn::Value::Integer(n) => {
            if *n < 0 {
                Err(format!(
                    ":db.error/invalid-limit :limit value must be non-negative, got {}. \
                     Use a positive integer or nil for unlimited.",
                    n
                ).into())
            } else {
                Ok(LimitSpec::Count(*n as usize))
            }
        }
        edn::Value::Nil => Ok(LimitSpec::Unlimited),
        _ => Err(format!(
            ":db.error/invalid-limit :limit value must be a non-negative integer or nil (for unlimited), \
             got: {val}"
        ).into()),
    }
}

/// A `:default` value as JSON.
fn edn_to_json(val: &edn::Value, style: Style) -> Json {
    let scalar = match val {
        edn::Value::Nil => return Json::Null,
        edn::Value::Boolean(b) => Scalar::Bool(*b),
        edn::Value::Integer(n) => Scalar::Long(*n),
        edn::Value::Float(f) => Scalar::Double(f.into_inner()),
        edn::Value::Text(s) => Scalar::Str(s.to_string()),
        edn::Value::Keyword(kw) => Scalar::Kw(kw.to_string().trim_start_matches(':').to_string()),
        edn::Value::Instant(t) => Scalar::Instant(t.timestamp_micros()),
        edn::Value::Uuid(u) => Scalar::Uuid(*u),
        _ => return json!(val.to_string()),
    };
    scalar.json(style)
}

// ---------------------------------------------------------------------------
// Pull execution engine
// ---------------------------------------------------------------------------

struct AttrInfo {
    ident: String,
    ty: Ty,
    many: bool,
    component: bool,
}

/// A pattern to pull on an entity. `left`: how many more steps each of the
/// pattern's recursions may take ([`recursions`]).
struct Demand<'p> {
    pattern: &'p [PullAttrSpec],
    left: Vec<usize>,
    entity: i64,
}

/// The steps of each spec of `pattern` that is a recursion, when the pattern
/// is entered anew.
fn recursions(pattern: &[PullAttrSpec]) -> Vec<usize> {
    let max = crate::planner::max_recursion_depth();
    pattern
        .iter()
        .map(|spec| match spec {
            PullAttrSpec::RecursiveSpec(_, RecursionDepth::Bounded(n)) => *n,
            PullAttrSpec::RecursiveSpec(_, RecursionDepth::Unbounded) => {
                usize::try_from(max).unwrap_or(0)
            }
            _ => 0,
        })
        .collect()
}

struct Puller<'p> {
    compiler: Compiler<'p>,
    style: Style,
    /// The pattern a component is pulled with.
    wildcard: &'p [PullAttrSpec],
    attrs: HashMap<i64, AttrInfo>,
    by_ident: HashMap<String, i64>,
    /// The values read, by entity and attribute.
    forward: HashMap<i64, BTreeMap<i64, Vec<Scalar>>>,
    /// The entities that refer to an entity with an attribute.
    reverse: HashMap<(i64, i64), Vec<i64>>,
    /// The idents of schema entities that are the value of a ref.
    idents: HashMap<i64, String>,
}

impl<'p> Puller<'p> {
    /// Read everything that pulling `pattern` on `ids` needs.
    fn fetch(
        &mut self,
        client: &SpiClient<'_>,
        pattern: &'p [PullAttrSpec],
        ids: &[i64],
    ) -> Result<(), PullError> {
        self.load_named_attrs(client, pattern)?;
        let mut done: HashMap<(*const PullAttrSpec, i64), Vec<Vec<usize>>> = HashMap::new();
        let mut level: Vec<Demand<'p>> = ids
            .iter()
            .map(|id| Demand {
                pattern,
                left: recursions(pattern),
                entity: *id,
            })
            .collect();
        loop {
            pgrx::check_for_interrupts!();
            // An entity met again needs nothing more, unless one of the
            // pattern's recursions may now go further.
            level.retain(|d| {
                let before = done.entry((d.pattern.as_ptr(), d.entity)).or_default();
                let covered = |b: &Vec<usize>| b.iter().zip(&d.left).all(|(b, l)| b >= l);
                let new = !before.iter().any(covered);
                if new {
                    before.push(d.left.clone());
                }
                new
            });
            if level.is_empty() {
                return self.load_ref_idents(client);
            }
            let mut patterns: Vec<(&'p [PullAttrSpec], Vec<i64>)> = Vec::new();
            for d in &level {
                let same =
                    |p: &&mut (&[PullAttrSpec], Vec<i64>)| p.0.as_ptr() == d.pattern.as_ptr();
                match patterns.iter_mut().find(same) {
                    Some((_, ids)) => ids.push(d.entity),
                    None => patterns.push((d.pattern, vec![d.entity])),
                }
            }
            for (pattern, mut ids) in patterns {
                // An entity is here once for each depth it is asked for with.
                ids.sort_unstable();
                ids.dedup();
                self.read_forward(client, pattern, &ids)?;
                self.read_reverse(client, pattern, &ids)?;
            }
            let mut next = Vec::new();
            for d in &level {
                self.follow(d, &mut next);
            }
            level = next;
        }
    }

    /// What pulling `d` pulls on the entities `d.entity` refers to.
    fn follow(&self, d: &Demand<'p>, next: &mut Vec<Demand<'p>>) {
        let mut push = |pattern: &'p [PullAttrSpec], left: &[usize], refs: &[i64]| {
            next.extend(refs.iter().map(|entity| Demand {
                pattern,
                left: left.to_vec(),
                entity: *entity,
            }));
        };
        for (i, spec) in d.pattern.iter().enumerate() {
            let Some(attr) = spec.attr() else {
                for a in self.unnamed(d.pattern, d.entity) {
                    if self.attrs[&a].component {
                        push(self.wildcard, &[0], &self.refs(d.entity, a));
                    }
                }
                continue;
            };
            if let Some((pattern, left)) = self.sub_pull(d.pattern, &d.left, i) {
                push(pattern, &left, &self.spec_refs(attr, d.entity));
            }
        }
    }

    /// The pattern that spec `i` pulls on the entities it refers to, or None
    /// if it shows them as they are.
    fn sub_pull(
        &self,
        pattern: &'p [PullAttrSpec],
        left: &[usize],
        i: usize,
    ) -> Option<(&'p [PullAttrSpec], Vec<usize>)> {
        match &pattern[i] {
            PullAttrSpec::Attribute(a) => {
                let info = self.info(a)?;
                (info.component && !a.reverse).then(|| (self.wildcard, vec![0]))
            }
            PullAttrSpec::MapSpec(_, sub) => Some((sub, recursions(sub))),
            PullAttrSpec::RecursiveSpec(..) => {
                let mut left = left.to_vec();
                left[i] = left[i].checked_sub(1)?;
                Some((pattern, left))
            }
            PullAttrSpec::Wildcard => None,
        }
    }

    fn info(&self, attr: &AttrSpec) -> Option<&AttrInfo> {
        self.by_ident
            .get(&attr.forward_ident)
            .and_then(|a| self.attrs.get(a))
    }

    /// The attributes of `entity` that a `*` in `pattern` shows: those the
    /// pattern does not name itself.
    fn unnamed(&self, pattern: &[PullAttrSpec], entity: i64) -> Vec<i64> {
        let named: HashSet<i64> = pattern
            .iter()
            .filter_map(PullAttrSpec::attr)
            .filter(|a| !a.reverse)
            .filter_map(|a| self.by_ident.get(&a.forward_ident).copied())
            .collect();
        let known = |a: &i64| self.attrs.contains_key(a) && !named.contains(a);
        self.forward
            .get(&entity)
            .map(|attrs| attrs.keys().copied().filter(known).collect())
            .unwrap_or_default()
    }

    fn values(&self, entity: i64, attr: i64) -> &[Scalar] {
        self.forward
            .get(&entity)
            .and_then(|attrs| attrs.get(&attr))
            .map_or(&[], Vec::as_slice)
    }

    fn refs(&self, entity: i64, attr: i64) -> Vec<i64> {
        let id = |v: &Scalar| match v {
            Scalar::Ref(id) => Some(*id),
            _ => None,
        };
        self.values(entity, attr).iter().filter_map(id).collect()
    }

    /// The entities `attr` leads to from `entity`, up to its limit.
    fn spec_refs(&self, attr: &AttrSpec, entity: i64) -> Vec<i64> {
        let Some(a) = self.by_ident.get(&attr.forward_ident) else {
            return Vec::new();
        };
        let mut refs = if attr.reverse {
            self.reverse.get(&(entity, *a)).cloned().unwrap_or_default()
        } else {
            self.refs(entity, *a)
        };
        refs.truncate(attr.limit());
        refs
    }

    // -----------------------------------------------------------------------
    // Reading
    // -----------------------------------------------------------------------

    /// Load what the schema says of the attributes `pattern` names.
    fn load_named_attrs(
        &mut self,
        client: &SpiClient<'_>,
        pattern: &[PullAttrSpec],
    ) -> Result<(), PullError> {
        fn names(pattern: &[PullAttrSpec], out: &mut Vec<String>) {
            for spec in pattern {
                out.extend(spec.attr().map(|a| a.forward_ident.clone()));
                if let PullAttrSpec::MapSpec(_, sub) = spec {
                    names(sub, out);
                }
            }
        }
        let mut idents = Vec::new();
        names(pattern, &mut idents);
        self.load_attrs(client, "ident", idents.into())
    }

    fn load_attrs(
        &mut self,
        client: &SpiClient<'_>,
        column: &str,
        keys: pgrx::datum::DatumWithOid<'static>,
    ) -> Result<(), PullError> {
        let sql = format!(
            "SELECT entid, ident, value_type::pg_catalog.text, cardinality::pg_catalog.text, component \
             FROM {}schema WHERE {column} = ANY($1)",
            self.compiler.prefix
        );
        for row in select_cached(client, &sql, &[keys])? {
            let entid: i64 = row.get(1)?.ok_or("Missing entid in schema")?;
            let ident: String = row.get(2)?.ok_or("Missing ident in schema")?;
            let ty: String = row.get(3)?.ok_or("Missing value type in schema")?;
            let info = AttrInfo {
                ident: ident.clone(),
                ty: Ty::from_name(&ty).ok_or("Unknown value type in schema")?,
                many: row.get::<String>(4)?.as_deref() == Some("many"),
                component: row.get(5)?.unwrap_or(false),
            };
            self.by_ident.insert(ident, entid);
            self.attrs.insert(entid, info);
        }
        Ok(())
    }

    /// Read the values of `ids` for the attributes of `pattern`, or for all
    /// if it has a `*`.
    fn read_forward(
        &mut self,
        client: &SpiClient<'_>,
        pattern: &[PullAttrSpec],
        ids: &[i64],
    ) -> Result<(), PullError> {
        let all = pattern.iter().any(|s| matches!(s, PullAttrSpec::Wildcard));
        let attrs: Vec<i64> = pattern
            .iter()
            .filter_map(PullAttrSpec::attr)
            .filter(|a| !a.reverse)
            .filter_map(|a| self.by_ident.get(&a.forward_ident).copied())
            .collect();
        let types: Vec<Ty> = Ty::ALL
            .into_iter()
            .filter(|t| all || attrs.iter().any(|a| self.attrs[a].ty == *t))
            .collect();
        if types.is_empty() {
            return Ok(());
        }
        let mark = self.compiler.params.0.len();
        let ids = self.compiler.params.bind(ids.to_vec());
        let only = if all {
            String::new()
        } else {
            format!(" AND t.a = ANY({})", self.compiler.params.bind(attrs))
        };
        let arms: Vec<String> = types
            .into_iter()
            .map(|ty| {
                format!(
                    "(SELECT t.e, t.a, {} FROM ({}) AS t WHERE t.e = ANY({ids}){only} \
                     ORDER BY t.e, t.a, t.v)",
                    Term::One("t.v".to_string(), ty).encoded(),
                    self.compiler.datoms(ty, None, false)
                )
            })
            .collect();
        let sql = arms.join(" UNION ALL ");
        let mut read: HashMap<(i64, i64), Vec<Scalar>> = HashMap::new();
        for row in select_cached(client, &sql, &self.compiler.params.0)? {
            let e: i64 = row.get(1)?.ok_or("Missing entity")?;
            let a: i64 = row.get(2)?.ok_or("Missing attribute")?;
            let v: String = row.get(3)?.ok_or("Missing value")?;
            read.entry((e, a)).or_default().push(Scalar::decode(&v)?);
        }
        self.compiler.params.0.truncate(mark);
        let unknown: HashSet<i64> = read
            .keys()
            .map(|(_, a)| *a)
            .filter(|a| !self.attrs.contains_key(a))
            .collect();
        for ((e, a), values) in read {
            self.forward.entry(e).or_default().insert(a, values);
        }
        if !unknown.is_empty() {
            let unknown: Vec<i64> = unknown.into_iter().collect();
            self.load_attrs(client, "entid", unknown.into())?;
        }
        Ok(())
    }

    /// Read which entities refer to `ids` with the reverse attributes of
    /// `pattern`.  Each is read up to the limit: many entities can refer to
    /// one.
    fn read_reverse(
        &mut self,
        client: &SpiClient<'_>,
        pattern: &[PullAttrSpec],
        ids: &[i64],
    ) -> Result<(), PullError> {
        let mut attrs = Vec::new();
        let mut limit = 0;
        for a in pattern.iter().filter_map(PullAttrSpec::attr) {
            if let (true, Some(entid)) = (a.reverse, self.by_ident.get(&a.forward_ident)) {
                attrs.push(*entid);
                limit = limit.max(a.limit());
            }
        }
        if attrs.is_empty() {
            return Ok(());
        }
        let mark = self.compiler.params.0.len();
        let ids = self.compiler.params.bind(ids.to_vec());
        let attrs = self.compiler.params.bind(attrs);
        let limit = self.compiler.params.bind(i64::try_from(limit).ok());
        let sql = format!(
            "SELECT i.id, x.a, r.e FROM pg_catalog.unnest({ids}) AS i(id), pg_catalog.unnest({attrs}) AS x(a), \
             LATERAL (SELECT t.e FROM ({}) AS t WHERE t.v = i.id AND t.a = x.a \
             ORDER BY t.e LIMIT {limit}) AS r",
            self.compiler.datoms(Ty::Ref, None, false)
        );
        let mut read: HashMap<(i64, i64), Vec<i64>> = HashMap::new();
        for row in select_cached(client, &sql, &self.compiler.params.0)? {
            let id: i64 = row.get(1)?.ok_or("Missing entity")?;
            let a: i64 = row.get(2)?.ok_or("Missing attribute")?;
            let e: i64 = row.get(3)?.ok_or("Missing referring entity")?;
            read.entry((id, a)).or_default().push(e);
        }
        self.compiler.params.0.truncate(mark);
        self.reverse.extend(read);
        Ok(())
    }

    /// Load the idents of the schema entities that a `*` shows as a value.
    fn load_ref_idents(&mut self, client: &SpiClient<'_>) -> Result<(), PullError> {
        let refs: HashSet<i64> = self
            .forward
            .values()
            .flat_map(BTreeMap::values)
            .flatten()
            .filter_map(|v| match v {
                Scalar::Ref(id) => Some(*id),
                _ => None,
            })
            .collect();
        if refs.is_empty() {
            return Ok(());
        }
        let refs: Vec<i64> = refs.into_iter().collect();
        let sql = format!(
            "SELECT entid, ident FROM {}schema WHERE entid = ANY($1)",
            self.compiler.prefix
        );
        for row in select_cached(client, &sql, &[refs.into()])? {
            if let (Some(id), Some(ident)) = (row.get(1)?, row.get(2)?) {
                self.idents.insert(id, ident);
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Building the result
    // -----------------------------------------------------------------------

    /// The map of `entity`. `path`: the entities whose maps this one is in. An
    /// entity on the path is not expanded again by a recursion or as a
    /// component, only shown as `{":db/id": n}`.
    fn entity(
        &self,
        pattern: &'p [PullAttrSpec],
        left: &[usize],
        entity: i64,
        path: &mut Vec<i64>,
        expansions: &mut usize,
    ) -> Result<serde_json::Map<String, Json>, PullError> {
        pgrx::check_for_interrupts!();
        // SAFETY: raises an ERROR if the stack is nearly used up.
        unsafe { pg_sys::check_stack_depth() };
        *expansions += 1;
        if *expansions > MAX_EXPANSIONS {
            return Err(format!(
                ":db.error/pull-too-large This pull expands more than {MAX_EXPANSIONS} entities \
                 below one. Give the recursion a depth ({{:attr 3}}) or a limit \
                 ({{(:attr :limit 10) ...}})."
            )
            .into());
        }
        path.push(entity);
        let mut map = serde_json::Map::new();
        map.insert(":db/id".to_string(), json!(entity));
        for (i, spec) in pattern.iter().enumerate() {
            let Some(attr) = spec.attr() else {
                for a in self.unnamed(pattern, entity) {
                    let info = &self.attrs[&a];
                    let mut values = Vec::new();
                    for v in self.values(entity, a) {
                        values.push(match v {
                            Scalar::Ref(id) if info.component => {
                                self.expand(self.wildcard, &[0], *id, path, expansions)?
                            }
                            Scalar::Ref(id) => match self.idents.get(id) {
                                Some(ident) => json!(ident),
                                None => json!({":db/id": id}),
                            },
                            v => v.json(self.style),
                        });
                    }
                    insert(&mut map, &info.ident, values, info.many);
                }
                continue;
            };
            let info = self.info(attr);
            let mut values = Vec::new();
            if let (PullAttrSpec::Attribute(_), Some(info), false) = (spec, info, attr.reverse) {
                if info.ty != Ty::Ref {
                    let stored = self.values(entity, self.by_ident[&attr.forward_ident]);
                    let shown = stored.iter().take(attr.limit());
                    values.extend(shown.map(|v| v.json(self.style)));
                }
            }
            let refs = self.spec_refs(attr, entity);
            let deeper = self.sub_pull(pattern, left, i);
            if let (PullAttrSpec::RecursiveSpec(_, depth), None) = (spec, &deeper) {
                // The end of the recursion.
                if let (RecursionDepth::Unbounded, false) = (depth, refs.is_empty()) {
                    return Err(too_deep(attr));
                }
                continue;
            }
            for id in refs {
                values.push(match (&deeper, spec) {
                    (Some((pattern, left)), PullAttrSpec::MapSpec(..)) => {
                        Json::Object(self.entity(pattern, left, id, path, expansions)?)
                    }
                    (Some((pattern, left)), _) => {
                        self.expand(pattern, left, id, path, expansions)?
                    }
                    (None, _) => json!({":db/id": id}),
                });
            }
            if values.is_empty() {
                if let Some(default) = &attr.default {
                    map.insert(attr.key().to_string(), edn_to_json(default, self.style));
                }
                continue;
            }
            let many = attr.reverse || info.is_some_and(|i| i.many);
            insert(&mut map, attr.key(), values, many);
        }
        path.pop();
        Ok(map)
    }

    fn expand(
        &self,
        pattern: &'p [PullAttrSpec],
        left: &[usize],
        entity: i64,
        path: &mut Vec<i64>,
        expansions: &mut usize,
    ) -> Result<Json, PullError> {
        if path.contains(&entity) {
            return Ok(json!({":db/id": entity}));
        }
        self.entity(pattern, left, entity, path, expansions)
            .map(Json::Object)
    }
}

fn too_deep(attr: &AttrSpec) -> PullError {
    let max = crate::planner::max_recursion_depth();
    format!(
        ":db.error/pull-recursion-limit {{{} ...}} goes deeper than mentat.max_recursion_depth = \
         {max}. Raise it for this transaction with SET LOCAL mentat.max_recursion_depth = {}, or \
         give the recursion a depth: {{{} {max}}}.",
        attr.ident,
        max.saturating_mul(10).min(10_000),
        attr.ident
    )
    .into()
}

/// Set `key` to the values: a list if the attribute has many, else the value.
fn insert(map: &mut serde_json::Map<String, Json>, key: &str, mut values: Vec<Json>, many: bool) {
    let value = if many {
        Some(Json::Array(values))
    } else {
        values.pop()
    };
    if let Some(value) = value {
        map.insert(key.to_string(), value);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(any(test, feature = "pg_test"))]
#[pg_schema]
mod tests {
    use super::*;

    #[pg_test]
    fn test_parse_simple_pattern() -> Result<(), PullError> {
        crate::ensure_extension_loaded();
        let parsed = edn::parse::value("[:person/name :person/age]")
            .map_err(|e| -> PullError { format!("{e}").into() })?;
        let items = match parsed.without_spans() {
            edn::Value::Vector(v) => v,
            _ => panic!("expected vector"),
        };
        let specs = parse_pull_pattern(&items)?;
        assert_eq!(specs.len(), 2);
        match &specs[0] {
            PullAttrSpec::Attribute(a) => {
                assert_eq!(a.ident, ":person/name");
                assert!(!a.reverse);
            }
            _ => panic!("expected Attribute"),
        }
        Ok(())
    }

    #[pg_test]
    fn test_parse_wildcard_pattern() -> Result<(), PullError> {
        crate::ensure_extension_loaded();
        let parsed =
            edn::parse::value("[*]").map_err(|e| -> PullError { format!("{e}").into() })?;
        let items = match parsed.without_spans() {
            edn::Value::Vector(v) => v,
            _ => panic!("expected vector"),
        };
        let specs = parse_pull_pattern(&items)?;
        assert_eq!(specs.len(), 1);
        assert!(matches!(&specs[0], PullAttrSpec::Wildcard));
        Ok(())
    }

    #[pg_test]
    fn test_parse_reverse_lookup() -> Result<(), PullError> {
        crate::ensure_extension_loaded();
        let parsed = edn::parse::value("[:person/_friends]")
            .map_err(|e| -> PullError { format!("{e}").into() })?;
        let items = match parsed.without_spans() {
            edn::Value::Vector(v) => v,
            _ => panic!("expected vector"),
        };
        let specs = parse_pull_pattern(&items)?;
        assert_eq!(specs.len(), 1);
        match &specs[0] {
            PullAttrSpec::Attribute(a) => {
                assert_eq!(a.ident, ":person/_friends");
                assert!(a.reverse);
                assert_eq!(a.forward_ident, ":person/friends");
            }
            _ => panic!("expected Attribute"),
        }
        Ok(())
    }

    #[pg_test]
    fn test_parse_map_spec() -> Result<(), PullError> {
        crate::ensure_extension_loaded();
        let parsed = edn::parse::value("[{:person/friends [:person/name]}]")
            .map_err(|e| -> PullError { format!("{e}").into() })?;
        let items = match parsed.without_spans() {
            edn::Value::Vector(v) => v,
            _ => panic!("expected vector"),
        };
        let specs = parse_pull_pattern(&items)?;
        assert_eq!(specs.len(), 1);
        match &specs[0] {
            PullAttrSpec::MapSpec(a, sub_pattern) => {
                assert_eq!(a.ident, ":person/friends");
                assert_eq!(sub_pattern.len(), 1);
            }
            _ => panic!("expected MapSpec"),
        }
        Ok(())
    }

    #[pg_test]
    fn test_parse_recursive_unbounded() -> Result<(), PullError> {
        crate::ensure_extension_loaded();
        let parsed = edn::parse::value("[{:person/friends ...}]")
            .map_err(|e| -> PullError { format!("{e}").into() })?;
        let items = match parsed.without_spans() {
            edn::Value::Vector(v) => v,
            _ => panic!("expected vector"),
        };
        let specs = parse_pull_pattern(&items)?;
        assert_eq!(specs.len(), 1);
        match &specs[0] {
            PullAttrSpec::RecursiveSpec(_, depth) => {
                assert!(matches!(depth, RecursionDepth::Unbounded));
            }
            _ => panic!("expected RecursiveSpec"),
        }
        Ok(())
    }

    #[pg_test]
    fn test_parse_recursive_bounded() -> Result<(), PullError> {
        crate::ensure_extension_loaded();
        let parsed = edn::parse::value("[{:person/friends 3}]")
            .map_err(|e| -> PullError { format!("{e}").into() })?;
        let items = match parsed.without_spans() {
            edn::Value::Vector(v) => v,
            _ => panic!("expected vector"),
        };
        let specs = parse_pull_pattern(&items)?;
        assert_eq!(specs.len(), 1);
        match &specs[0] {
            PullAttrSpec::RecursiveSpec(_, depth) => {
                assert!(matches!(depth, RecursionDepth::Bounded(3)));
            }
            _ => panic!("expected RecursiveSpec"),
        }
        Ok(())
    }

    #[pg_test]
    fn test_edn_to_json() {
        crate::ensure_extension_loaded();
        assert_eq!(
            edn_to_json(&edn::Value::Integer(42), Style::Pull),
            json!(42)
        );
        assert_eq!(
            edn_to_json(&edn::Value::Boolean(true), Style::Pull),
            json!(true)
        );
        assert_eq!(
            edn_to_json(&edn::Value::Text("hello".into()), Style::Pull),
            json!("hello")
        );
        assert_eq!(
            edn_to_json(&edn::Value::Nil, Style::Pull),
            serde_json::Value::Null
        );
    }

    /// Test that cycle detection prevents infinite loops on circular references.
    ///
    /// Creates a graph: A->B->C->A and verifies that recursive pull:
    /// 1. Completes without infinite loop
    /// 2. Returns {:db/id N} stubs for cycles (Datomic-compatible)
    /// 3. Works at various recursion depths
    #[pg_test]
    fn test_recursive_pull_cycle_detection() -> spi::Result<()> {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()")?;

        // Define the ref + string attributes through the real transact path so
        // the schema cache, idents, narrow tables and current-state projection
        // all stay consistent (mentat.datoms is a VIEW now -- raw INSERT/INDEX
        // against it is no longer valid).
        Spi::run(
            "SELECT edn_t('[
                {:db/ident :person/friend :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}
                {:db/ident :person/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
            ]'::TEXT)",
        )?;

        // Create circular graph: A(1000)->B(1001)->C(1002)->A(1000) using
        // explicit entity IDs.
        Spi::run(
            "SELECT edn_t('[
                [:db/add 1000 :person/name \"Alice\"]
                [:db/add 1001 :person/name \"Bob\"]
                [:db/add 1002 :person/name \"Carol\"]
                [:db/add 1000 :person/friend 1001]
                [:db/add 1001 :person/friend 1002]
                [:db/add 1002 :person/friend 1000]
            ]'::TEXT)",
        )?;

        // Test 1: Pull with depth 10 - should not infinite loop
        let result = Spi::get_one::<JsonB>("SELECT edn_pull('[{:person/friend 10}]', 1000)")?;

        assert!(
            result.is_some(),
            "Pull should complete without infinite loop"
        );

        if let Some(JsonB(json_val)) = result {
            let obj = json_val.as_object().expect("result should be an object");
            assert!(obj.contains_key(":db/id"), "result should contain :db/id");
            assert!(
                obj.contains_key(":person/friend"),
                "result should contain :person/friend"
            );
            let json_str = serde_json::to_string(&json_val).unwrap();
            assert!(
                json_str.contains(":db/id"),
                "result should contain :db/id references: {}",
                json_str
            );
        }

        // Test 2: Pull with unbounded recursion (...) - should hit MAX_RECURSION_DEPTH
        let result = Spi::get_one::<JsonB>("SELECT edn_pull('[{:person/friend ...}]', 1000)")?;

        assert!(
            result.is_some(),
            "Unbounded pull should complete without infinite loop"
        );

        if let Some(JsonB(json_val)) = result {
            let json_str = serde_json::to_string(&json_val).unwrap();
            assert!(
                json_str.contains(":db/id"),
                "unbounded pull should contain :db/id stubs for cycles: {}",
                json_str
            );
            assert!(
                !json_str.contains("_cycle"),
                "should not contain non-standard _cycle markers: {}",
                json_str
            );
        }

        // Test 3: Pull with depth 1 - should get one level without cycles
        let result = Spi::get_one::<JsonB>("SELECT edn_pull('[{:person/friend 1}]', 1000)")?;
        assert!(result.is_some(), "Depth-1 pull should complete");

        // Test 4: Verify that non-cyclic paths in the same graph work correctly
        Spi::run(
            "SELECT edn_t('[
                [:db/add 1003 :person/friend 1000]
            ]'::TEXT)",
        )?;

        let result = Spi::get_one::<JsonB>("SELECT edn_pull('[{:person/friend 5}]', 1003)")?;
        assert!(result.is_some(), "Diamond pattern pull should complete");

        Ok(())
    }

    /// Test that cycle detection works with cardinality-many attributes.
    #[pg_test]
    fn test_recursive_pull_many_cycles() -> spi::Result<()> {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()")?;

        // :person/friends is a cardinality-many ref.
        Spi::run(
            "SELECT edn_t('[
                {:db/ident :person/friends :db/valueType :db.type/ref :db/cardinality :db.cardinality/many}
            ]'::TEXT)",
        )?;

        // Create graph with multiple cycles:
        // A has friends [B, C]
        // B has friends [C, A] (cycle to A)
        // C has friends [A]     (cycle to A)
        Spi::run(
            "SELECT edn_t('[
                [:db/add 2000 :person/friends 2001]
                [:db/add 2000 :person/friends 2002]
                [:db/add 2001 :person/friends 2002]
                [:db/add 2001 :person/friends 2000]
                [:db/add 2002 :person/friends 2000]
            ]'::TEXT)",
        )?;

        // Pull from A with depth 5
        let result = Spi::get_one::<JsonB>("SELECT edn_pull('[{:person/friends 5}]', 2000)")?;

        assert!(
            result.is_some(),
            "Cardinality-many cycle detection should complete"
        );

        if let Some(JsonB(json_val)) = result {
            let json_str = serde_json::to_string(&json_val).unwrap();
            assert!(
                json_str.contains(":db/id"),
                "many-cardinality result should contain :db/id stubs: {}",
                json_str
            );
            assert!(
                !json_str.contains("_cycle"),
                "should not contain non-standard _cycle markers: {}",
                json_str
            );
        }

        Ok(())
    }

    /// Test that component attributes are automatically pulled recursively.
    ///
    /// Creates an Order entity with component LineItem entities. When pulling
    /// :order/items (marked as component), the referenced line items should be
    /// fully expanded with all their attributes, not returned as bare {:db/id N}.
    #[pg_test]
    fn test_component_auto_pull() -> spi::Result<()> {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()")?;

        // Schema: :order/items is a component ref (many), :item/name is a string,
        // :item/qty is a long, :order/name is a string.
        Spi::run(
            "SELECT edn_t('[
                {:db/ident :order/items :db/valueType :db.type/ref :db/cardinality :db.cardinality/many :db/isComponent true}
                {:db/ident :item/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
                {:db/ident :item/qty :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
                {:db/ident :order/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
            ]'::TEXT)",
        )?;

        // Order 3000 has two line items: 3001 and 3002
        Spi::run(
            "SELECT edn_t('[
                [:db/add 3000 :order/name \"Order-1\"]
                [:db/add 3001 :item/name \"Widget\"]
                [:db/add 3002 :item/name \"Gadget\"]
                [:db/add 3001 :item/qty 5]
                [:db/add 3002 :item/qty 3]
                [:db/add 3000 :order/items 3001]
                [:db/add 3000 :order/items 3002]
            ]'::TEXT)",
        )?;

        // Pull :order/items -- should recursively expand component entities
        let result = Spi::get_one::<JsonB>("SELECT edn_pull('[:order/name :order/items]', 3000)")?;

        assert!(result.is_some(), "Component pull should succeed");
        if let Some(JsonB(json_val)) = result {
            let obj = json_val.as_object().expect("result should be object");

            // :order/name should be present
            assert_eq!(obj.get(":order/name"), Some(&json!("Order-1")));

            // :order/items should be an array of fully-expanded component entities
            let items = obj.get(":order/items").expect("should have :order/items");
            let arr = items.as_array().expect("items should be array");
            assert_eq!(arr.len(), 2, "should have 2 line items");

            // Each item should have :db/id, :item/name, :item/qty (fully expanded)
            for item in arr {
                let item_obj = item.as_object().expect("item should be object");
                assert!(item_obj.contains_key(":db/id"), "item should have :db/id");
                assert!(
                    item_obj.contains_key(":item/name"),
                    "item should have :item/name"
                );
                assert!(
                    item_obj.contains_key(":item/qty"),
                    "item should have :item/qty"
                );
            }
        }

        Ok(())
    }

    /// Test mentat_pull_many: batched pull of multiple entities.
    #[pg_test]
    fn test_pull_many_basic() -> spi::Result<()> {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()")?;

        Spi::run(
            "SELECT edn_t('[
                {:db/ident :person/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
                {:db/ident :person/age :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
            ]'::TEXT)",
        )?;

        Spi::run(
            "SELECT edn_t('[
                [:db/add 4000 :person/name \"Alice\"]
                [:db/add 4001 :person/name \"Bob\"]
                [:db/add 4002 :person/name \"Carol\"]
                [:db/add 4000 :person/age 30]
                [:db/add 4001 :person/age 25]
                [:db/add 4002 :person/age 35]
            ]'::TEXT)",
        )?;

        // Pull multiple entities at once
        let result = Spi::get_one::<JsonB>(
            "SELECT mentat_pull_many('[:person/name :person/age]', ARRAY[4000, 4001, 4002])",
        )?;

        assert!(result.is_some(), "Pull many should return results");
        if let Some(JsonB(json_val)) = result {
            let arr = json_val.as_array().expect("result should be array");
            assert_eq!(arr.len(), 3, "should have 3 entities");

            // Results should be in input order
            let first = arr[0].as_object().expect("first should be object");
            assert_eq!(first.get(":person/name"), Some(&json!("Alice")));
            assert_eq!(first.get(":person/age"), Some(&json!(30)));

            let second = arr[1].as_object().expect("second should be object");
            assert_eq!(second.get(":person/name"), Some(&json!("Bob")));

            let third = arr[2].as_object().expect("third should be object");
            assert_eq!(third.get(":person/name"), Some(&json!("Carol")));
        }

        Ok(())
    }

    /// Test mentat_pull_many with empty entity list.
    #[pg_test]
    fn test_pull_many_empty() -> Result<(), PullError> {
        crate::ensure_extension_loaded();
        let result = mentat_pull_many("[:person/name]", vec![])?;
        let arr = result.0.as_array().expect("should be array");
        assert!(arr.is_empty(), "empty input should produce empty output");
        Ok(())
    }

    /// Test recursive pull with mixed attributes: name + recursive friends.
    ///
    /// Pattern: `[:person/name {:person/friend ...}]`
    /// Verifies that at each level of recursion, the entity's :person/name
    /// attribute is included alongside the recursive :person/friend traversal.
    #[pg_test]
    fn test_recursive_pull_with_mixed_attrs() -> spi::Result<()> {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()")?;

        Spi::run(
            "SELECT edn_t('[
                {:db/ident :person/friend :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}
                {:db/ident :person/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
            ]'::TEXT)",
        )?;

        // Chain: Alice -> Bob -> Carol (no cycle)
        Spi::run(
            "SELECT edn_t('[
                [:db/add 5000 :person/name \"Alice\"]
                [:db/add 5001 :person/name \"Bob\"]
                [:db/add 5002 :person/name \"Carol\"]
                [:db/add 5000 :person/friend 5001]
                [:db/add 5001 :person/friend 5002]
            ]'::TEXT)",
        )?;

        let result =
            Spi::get_one::<JsonB>("SELECT edn_pull('[:person/name {:person/friend ...}]', 5000)")?;

        assert!(result.is_some(), "Mixed recursive pull should succeed");
        if let Some(JsonB(json_val)) = result {
            let obj = json_val.as_object().expect("root should be object");
            assert_eq!(obj.get(":db/id"), Some(&json!(5000)));

            // The recursion pulls the pattern it stands in at every level.
            assert_eq!(obj.get(":person/name"), Some(&json!("Alice")));

            // Follow to Bob
            let bob = obj
                .get(":person/friend")
                .expect("should have :person/friend");
            let bob_obj = bob.as_object().expect("friend should be object");
            assert_eq!(bob_obj.get(":db/id"), Some(&json!(5001)));
            assert_eq!(
                bob_obj.get(":person/name"),
                Some(&json!("Bob")),
                "Bob should have :person/name"
            );

            // Follow to Carol
            let carol = bob_obj
                .get(":person/friend")
                .expect("Bob should have :person/friend");
            let carol_obj = carol.as_object().expect("Carol should be object");
            assert_eq!(carol_obj.get(":db/id"), Some(&json!(5002)));
            assert_eq!(
                carol_obj.get(":person/name"),
                Some(&json!("Carol")),
                "Carol should have :person/name"
            );
        }

        Ok(())
    }

    /// Test bounded recursion depth limit.
    ///
    /// Pattern: `{:person/friend 2}` on chain A -> B -> C -> D
    /// Should stop at depth 2, so D should not appear.
    #[pg_test]
    fn test_recursive_bounded_depth() -> spi::Result<()> {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()")?;

        Spi::run(
            "SELECT edn_t('[
                {:db/ident :node/next :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}
                {:db/ident :node/label :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
            ]'::TEXT)",
        )?;

        // Chain: N0 -> N1 -> N2 -> N3
        Spi::run(
            "SELECT edn_t('[
                [:db/add 6000 :node/label \"N0\"]
                [:db/add 6001 :node/label \"N1\"]
                [:db/add 6002 :node/label \"N2\"]
                [:db/add 6003 :node/label \"N3\"]
                [:db/add 6000 :node/next 6001]
                [:db/add 6001 :node/next 6002]
                [:db/add 6002 :node/next 6003]
            ]'::TEXT)",
        )?;

        // Depth 2: should get N0 -> N1 -> N2, but N2 should NOT have :node/next
        let result =
            Spi::get_one::<JsonB>("SELECT edn_pull('[:node/label {:node/next 2}]', 6000)")?;

        assert!(result.is_some(), "Bounded depth pull should succeed");
        if let Some(JsonB(json_val)) = result {
            let n0 = json_val.as_object().expect("root should be object");
            assert_eq!(n0.get(":db/id"), Some(&json!(6000)));

            let n1 = n0
                .get(":node/next")
                .expect("N0 should have :node/next")
                .as_object()
                .expect("N1 should be object");
            assert_eq!(n1.get(":db/id"), Some(&json!(6001)));
            assert_eq!(n1.get(":node/label"), Some(&json!("N1")));

            let n2 = n1
                .get(":node/next")
                .expect("N1 should have :node/next")
                .as_object()
                .expect("N2 should be object");
            assert_eq!(n2.get(":db/id"), Some(&json!(6002)));
            assert_eq!(n2.get(":node/label"), Some(&json!("N2")));

            // N2 should NOT have :node/next because we hit depth limit 2.
            assert!(
                n2.get(":node/next").is_none(),
                "N2 should NOT have :node/next at depth 2, got: {:?}",
                n2
            );
        }

        Ok(())
    }

    /// Test reverse recursive pulls.
    ///
    /// Pattern: `{:person/_friend ...}` follows reverse refs recursively.
    #[pg_test]
    fn test_reverse_recursive_pull() -> spi::Result<()> {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()")?;

        Spi::run(
            "SELECT edn_t('[
                {:db/ident :mgr/reports-to :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}
                {:db/ident :mgr/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
            ]'::TEXT)",
        )?;

        // Org chart: Employee(7002) reports-to Manager(7001) reports-to VP(7000)
        Spi::run(
            "SELECT edn_t('[
                [:db/add 7000 :mgr/name \"VP\"]
                [:db/add 7001 :mgr/name \"Manager\"]
                [:db/add 7002 :mgr/name \"Employee\"]
                [:db/add 7001 :mgr/reports-to 7000]
                [:db/add 7002 :mgr/reports-to 7001]
            ]'::TEXT)",
        )?;

        // Reverse recursive: from VP, find who reports to them recursively
        let result =
            Spi::get_one::<JsonB>("SELECT edn_pull('[:mgr/name {:mgr/_reports-to 3}]', 7000)")?;

        assert!(result.is_some(), "Reverse recursive pull should succeed");
        if let Some(JsonB(json_val)) = result {
            let vp = json_val.as_object().expect("root should be object");
            assert_eq!(vp.get(":db/id"), Some(&json!(7000)));

            // VP should have reverse lookup results
            let reports = vp
                .get(":mgr/_reports-to")
                .expect("VP should have :mgr/_reports-to");
            let reports_arr = reports
                .as_array()
                .expect("reverse recursive should produce array");
            assert!(
                !reports_arr.is_empty(),
                "VP should have at least one report"
            );

            // Find the manager in the reports
            let manager = reports_arr
                .iter()
                .find(|r| r.get(":db/id") == Some(&json!(7001)))
                .expect("Manager should appear in VP's reports");
            let manager_obj = manager.as_object().expect("manager should be object");
            assert_eq!(
                manager_obj.get(":mgr/name"),
                Some(&json!("Manager")),
                "Manager should have their name"
            );
        }

        Ok(())
    }

    /// Test component with recursive combined: component attribute within a recursively-pulled entity.
    ///
    /// Setup: Person has :person/friend (recursive) and :person/address (component).
    /// Pattern: `[:person/name :person/address {:person/friend ...}]` includes the
    /// address at each level as an expanded component.
    #[pg_test]
    fn test_component_within_recursive_pull() -> spi::Result<()> {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()")?;

        Spi::run(
            "SELECT edn_t('[
                {:db/ident :person/friend :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}
                {:db/ident :person/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
                {:db/ident :person/address :db/valueType :db.type/ref :db/cardinality :db.cardinality/one :db/isComponent true}
                {:db/ident :address/city :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
            ]'::TEXT)",
        )?;

        // Alice(8000) -> addr(8010, city=NYC)
        // Alice friends Bob(8001) -> addr(8011, city=LA)
        Spi::run(
            "SELECT edn_t('[
                [:db/add 8000 :person/name \"Alice\"]
                [:db/add 8001 :person/name \"Bob\"]
                [:db/add 8010 :address/city \"NYC\"]
                [:db/add 8011 :address/city \"LA\"]
                [:db/add 8000 :person/friend 8001]
                [:db/add 8000 :person/address 8010]
                [:db/add 8001 :person/address 8011]
            ]'::TEXT)",
        )?;

        let result = Spi::get_one::<JsonB>(
            "SELECT edn_pull('[:person/name :person/address {:person/friend ...}]', 8000)",
        )?;

        assert!(result.is_some(), "Component+recursive pull should succeed");
        if let Some(JsonB(json_val)) = result {
            let alice = json_val.as_object().expect("root should be object");
            assert_eq!(alice.get(":db/id"), Some(&json!(8000)));

            assert_eq!(alice.get(":person/name"), Some(&json!("Alice")));

            // Bob is pulled with the same pattern, his component address
            // expanded.
            let bob = alice
                .get(":person/friend")
                .expect("Alice should have :person/friend");
            let bob_obj = bob.as_object().expect("Bob should be object");
            assert_eq!(bob_obj.get(":person/name"), Some(&json!("Bob")));

            let bob_addr = bob_obj
                .get(":person/address")
                .expect("Bob should have :person/address");
            let bob_addr_obj = bob_addr
                .as_object()
                .expect("Bob's address should be object (component expanded)");
            assert_eq!(
                bob_addr_obj.get(":address/city"),
                Some(&json!("LA")),
                "Bob's address should have city=LA"
            );
        }

        Ok(())
    }

    /// Test pull_many with recursive map specs.
    ///
    /// Verifies that mentat_pull_many correctly handles map specs.
    #[pg_test]
    fn test_pull_many_with_map_spec() -> spi::Result<()> {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()")?;

        Spi::run(
            "SELECT edn_t('[
                {:db/ident :team/members :db/valueType :db.type/ref :db/cardinality :db.cardinality/many}
                {:db/ident :person/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
                {:db/ident :team/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
            ]'::TEXT)",
        )?;

        Spi::run(
            "SELECT edn_t('[
                [:db/add 9000 :team/name \"Alpha\"]
                [:db/add 9001 :team/name \"Beta\"]
                [:db/add 9100 :person/name \"Alice\"]
                [:db/add 9101 :person/name \"Bob\"]
                [:db/add 9000 :team/members 9100]
                [:db/add 9001 :team/members 9101]
            ]'::TEXT)",
        )?;

        let result = Spi::get_one::<JsonB>(
            "SELECT mentat_pull_many('[:team/name {:team/members [:person/name]}]', ARRAY[9000, 9001])",
        )?;

        assert!(result.is_some(), "Pull many with map spec should succeed");
        if let Some(JsonB(json_val)) = result {
            let arr = json_val.as_array().expect("result should be array");
            assert_eq!(arr.len(), 2, "should have 2 teams");

            let alpha = arr[0].as_object().expect("first should be object");
            assert_eq!(alpha.get(":team/name"), Some(&json!("Alpha")));
            let members = alpha
                .get(":team/members")
                .expect("Alpha should have members")
                .as_array()
                .expect("members should be array");
            assert_eq!(members.len(), 1);
            let alice = members[0].as_object().expect("member should be object");
            assert_eq!(alice.get(":person/name"), Some(&json!("Alice")));

            let beta = arr[1].as_object().expect("second should be object");
            assert_eq!(beta.get(":team/name"), Some(&json!("Beta")));
        }

        Ok(())
    }

    /// Test that self-referencing entity (points to itself) terminates.
    #[pg_test]
    fn test_recursive_self_reference() -> spi::Result<()> {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()")?;

        Spi::run(
            "SELECT edn_t('[
                {:db/ident :node/self :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}
                {:db/ident :node/val :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
            ]'::TEXT)",
        )?;

        // Use a tempid for the data entity. Hardcoding a literal entid that
        // falls in the user-allocation band collides with the auto-assigned
        // schema-attribute entids (mentat.t allocates attributes from
        // partition_user_seq, which starts at 1000000). A tempid avoids the
        // collision by using whatever the allocator returns.
        let report = Spi::get_one::<String>(
            "SELECT edn_t('[
                {:db/id \"n\" :node/val 42}
                [:db/add \"n\" :node/self \"n\"]
            ]'::TEXT)",
        )?
        .expect("tx report");
        let report: serde_json::Value = serde_json::from_str(&report).expect("parse tx report");
        let nid = report["tempids"]["n"].as_i64().expect("tempid n");

        let result = Spi::get_one::<JsonB>(&format!(
            "SELECT edn_pull('[:node/val {{:node/self ...}}]', {})",
            nid
        ))?;

        assert!(result.is_some(), "Self-referencing pull should complete");
        if let Some(JsonB(json_val)) = result {
            let obj = json_val.as_object().expect("root should be object");
            assert_eq!(obj.get(":db/id"), Some(&json!(nid)));
            assert_eq!(obj.get(":node/val"), Some(&json!(42)));

            // The :node/self should be a {:db/id nid} stub (cycle)
            let self_ref = obj.get(":node/self").expect("should have :node/self");
            let self_obj = self_ref
                .as_object()
                .expect(":node/self should be an object");
            assert_eq!(
                self_obj.get(":db/id"),
                Some(&json!(nid)),
                "Self-reference should be a {{:db/id}} stub"
            );
        }

        Ok(())
    }
}
