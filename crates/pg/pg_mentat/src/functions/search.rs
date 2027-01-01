//! Where-functions backed by an index or an optional extension: full-text,
//! fuzzy, vector and spatial search, phonetic functions, and model inference.
//!
//! An extension that isn't installed is reported by PostgreSQL ("function ...
//! does not exist") or by name.  Everything of an extension is named through
//! its own schema ([`ext_qualified`], [`ext_operator`]).

use crate::functions::compile::{Attr, Body, Compiler, Operand};
use crate::functions::query::{ext_operator, ext_qualified};
use crate::functions::term::{Term, TAG};
use crate::functions::value::{Error, Lit, Scalar, Ty};
use edn::query::{Binding, FnArg, WhereFn};
use pgrx::prelude::*;

/// The text search configurations an attribute's `[fts:lang=..]` tag can name.
const LANGUAGES: [&str; 29] = [
    "simple",
    "english",
    "spanish",
    "french",
    "german",
    "italian",
    "portuguese",
    "dutch",
    "finnish",
    "swedish",
    "russian",
    "danish",
    "hungarian",
    "norwegian",
    "romanian",
    "turkish",
    "arabic",
    "armenian",
    "basque",
    "catalan",
    "greek",
    "hindi",
    "indonesian",
    "irish",
    "lithuanian",
    "nepali",
    "serbian",
    "tamil",
    "yiddish",
];

/// The language of a `[fts:lang=<language>]` tag in a :db/doc.
fn language_tag(doc: &str) -> Option<&'static str> {
    let (_, rest) = doc.split_once("[fts:lang=")?;
    let (name, _) = rest.split_once(']')?;
    let name = name.trim().to_lowercase();
    LANGUAGES.into_iter().find(|l| *l == name)
}

/// A REAL as the double that prints the same.
fn real(x: &str) -> String {
    format!("({x})::REAL::pg_catalog.text::DOUBLE PRECISION")
}

fn arity(f: &WhereFn, min: usize, max: usize, usage: &str) -> Result<(), Error> {
    if (min..=max).contains(&f.args.len()) {
        return Ok(());
    }
    let want = if min == max {
        min.to_string()
    } else {
        format!("{min} to {max}")
    };
    Err(format!(
        ":db.error/fn-arity {} requires {want} arguments, got {}. Example: {usage}",
        f.operator.0,
        f.args.len()
    )
    .into())
}

fn bad_arg(f: &WhereFn, i: usize, want: &str) -> Error {
    format!(
        ":db.error/fn-arg {} argument {} must be {want}.",
        f.operator.0,
        i + 1
    )
    .into()
}

impl Compiler<'_> {
    pub(crate) fn search_or_scalar(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        match f.operator.0.as_str() {
            "fulltext" | "rum-fulltext" => self.fulltext(b, f),
            "fuzzy-match" => self.fuzzy_match(b, f),
            "similar-to" => self.similar_to(b, f),
            "bm25-match" => self.bm25_match(b, f),
            "vector-near" | "turbovec-near" => self.vector_near(b, f),
            "infer-near" => self.infer_near(b, f),
            "infer-walk" | "infer-describe" | "infer-predict" => self.infer_table(b, f),
            "geom-near" | "geom-within" | "geom-contains" | "geom-intersects" => self.geom(b, f),
            "gaps-marginals" | "gaps-impute" => self.gaps(b, f),
            "levenshtein" | "soundex" | "metaphone" | "daitch-mokotoff" | "infer-similar"
            | "infer-implies" => self.text_function(b, f),
            op => Err(format!(
                ":db.error/unsupported-where-fn Where-function '{op}' is not supported. \
                 Supported functions: ground, get-else, missing?, +, -, *, /, fulltext, \
                 fuzzy-match, similar-to, rum-fulltext, bm25-match, vector-near, turbovec-near, \
                 levenshtein, soundex, metaphone, daitch-mokotoff, geom-near, geom-within, \
                 geom-contains, geom-intersects, infer-near, infer-similar, infer-implies, \
                 infer-walk, infer-describe, infer-predict, gaps-marginals, gaps-impute."
            )
            .into()),
        }
    }

    // ------------------------------------------------------------------
    // Arguments and results
    // ------------------------------------------------------------------

    /// A string known now: a constant or a scalar `:in` value.
    fn text_arg(&self, b: &Body, f: &WhereFn, i: usize) -> Result<String, Error> {
        match self.operand(b, &f.args[i]) {
            Ok(Operand::Lit(given)) => match given.lit {
                Lit::Exact(Scalar::Kw(_)) => None,
                lit => lit.as_text(),
            },
            _ => None,
        }
        .ok_or_else(|| bad_arg(f, i, "a string or a scalar :in variable"))
    }

    fn number_arg(&self, b: &Body, f: &WhereFn, i: usize) -> Result<f64, Error> {
        let lit = match self.operand(b, &f.args[i]) {
            Ok(Operand::Lit(given)) => given.lit,
            _ => return Err(bad_arg(f, i, "a number")),
        };
        match (lit.as_type(Ty::Long), lit.as_type(Ty::Double)) {
            (Some(Scalar::Long(n)), _) => Ok(n as f64),
            (_, Some(Scalar::Double(x))) => Ok(x),
            _ => Err(bad_arg(f, i, "a number")),
        }
    }

    /// `k`, the number of rows to find.
    fn count_arg(&self, b: &Body, f: &WhereFn, i: usize) -> Result<i64, Error> {
        let k = self.number_arg(b, f, i)?;
        if k.fract() != 0.0 {
            return Err(bad_arg(f, i, "an integer"));
        }
        if k <= 0.0 {
            return Err(
                format!(":db.error/fn-arg {} k must be > 0, got {k}.", f.operator.0).into(),
            );
        }
        Ok(k as i64)
    }

    fn attr_arg(&self, f: &WhereFn, i: usize) -> Result<Attr, Error> {
        let FnArg::IdentOrKeyword(k) = &f.args[i] else {
            return Err(bad_arg(f, i, "a keyword attribute, e.g. :doc/title"));
        };
        self.attr(&k.to_string())
    }

    /// An optional model keyword, `:qwen05b`.
    fn model_arg(f: &WhereFn, i: usize) -> Result<Option<String>, Error> {
        match f.args.get(i) {
            None => Ok(None),
            Some(FnArg::IdentOrKeyword(k)) => {
                Ok(Some(k.to_string().trim_start_matches(':').to_string()))
            }
            Some(_) => Err(bad_arg(f, i, "a model keyword, e.g. :qwen05b")),
        }
    }

    /// Bind the relation `[[?e ?v ..]]` to `columns`.  `score`: the column
    /// of the score, and the order that puts the best match first.
    fn relation(
        &mut self,
        b: &mut Body,
        f: &WhereFn,
        columns: Vec<Term>,
        score: Option<(usize, &'static str)>,
    ) -> Result<(), Error> {
        let op = &f.operator.0;
        let Binding::BindRel(vars) = &f.binding else {
            return Err(format!(
                ":db.error/fn-binding {op} requires a relation binding [[?a ?b ...]]."
            )
            .into());
        };
        if vars.len() > columns.len() {
            return Err(format!(
                ":db.error/fn-binding {op} binds at most {} variables, got {}.",
                columns.len(),
                vars.len()
            )
            .into());
        }
        b.multiplies = true;
        for (i, (var, column)) in vars.iter().zip(columns).enumerate() {
            let Some(var) = var.var() else { continue };
            self.unify(b, var.as_str(), column)?;
            if let (Some((n, order)), None) = (score, &b.score) {
                if n == i {
                    b.score = Some((var.to_string(), order));
                }
            }
        }
        Ok(())
    }

    /// Refuse a function whose own table or index holds current values only
    /// when the query reads another basis.
    fn current_only(&self, f: &WhereFn) -> Result<(), Error> {
        if self.temporal.as_of.is_none() && self.temporal.since.is_none() {
            return Ok(());
        }
        Err(format!(
            ":db.error/unsupported-basis {} searches current values only, so it can't be used \
             with asOf or since. fulltext, fuzzy-match and similar-to can.",
            f.operator.0
        )
        .into())
    }

    /// The tables of vectors and geometries are made for the default store
    /// only.
    fn default_store_only(&self, f: &WhereFn, helper: &str) -> Result<(), Error> {
        if self.store_name == "default" {
            return Ok(());
        }
        Err(format!(
            ":db.error/unsupported {} is not supported for named stores yet (store '{}'): \
             {helper} makes its per-attribute table for the default store only. Query the \
             default store, or use the built-in fulltext / fuzzy / trigram where-fns.",
            f.operator.0, self.store_name
        )
        .into())
    }

    // ------------------------------------------------------------------
    // Text search
    // ------------------------------------------------------------------

    /// The text search configuration of an attribute: the one its :db/doc
    /// names in a `[fts:lang=<language>]` tag, else English.
    fn language(&self, attr: &Attr) -> &'static str {
        let sql = format!(
            "SELECT v FROM {0}current_text WHERE store_id = {1} AND e = {2} \
             AND a = (SELECT entid FROM {0}schema WHERE ident = ':db/doc') LIMIT 1",
            self.prefix, self.store_id, attr.entid
        );
        let doc = Spi::connect(|client| {
            client
                .select(&sql, Some(1), &[])?
                .first()
                .get_one::<String>()
        });
        doc.ok()
            .flatten()
            .and_then(|doc| language_tag(&doc))
            .unwrap_or("english")
    }

    /// `(fulltext $ :attr "words") [[?e ?value ?tx ?score]]`, and
    /// `(rum-fulltext $ :attr "words") [[?e ?value ?score]]`, which scores
    /// with the rum extension.  Quoted words are a phrase.
    fn fulltext(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        let rum = f.operator.0 == "rum-fulltext";
        let binding = if rum {
            "[[?e ?v ?score]]"
        } else {
            "[[?e ?v ?tx ?score]]"
        };
        arity(
            f,
            3,
            3,
            &format!("[({} $ :person/bio \"engineer\") {binding}]", f.operator.0),
        )?;
        let attr = self.attr_arg(f, 1)?;
        let words = self.text_arg(b, f, 2)?;
        let lang = self.language(&attr);
        let phrase = words
            .strip_prefix('"')
            .and_then(|w| w.strip_suffix('"'))
            .map(str::to_string);
        let parse = if phrase.is_some() {
            "pg_catalog.phraseto_tsquery"
        } else {
            "pg_catalog.plainto_tsquery"
        };
        let words = self.params.bind(phrase.unwrap_or(words));
        let query = format!("{parse}('{lang}', {words})");
        let datoms = self.datoms(Ty::Str, Some(attr.entid), false);
        let d = self.alias('t');
        b.from.push(format!("({datoms}) AS {d}"));
        let doc = format!("pg_catalog.to_tsvector('{lang}', {d}.v)");
        b.conds.push(format!("{doc} @@ {query}"));
        let score = if rum {
            format!("{}({doc}, {query})", ext_qualified("rum", "rum_ts_score"))
        } else {
            // Cover density, divided by 1 + log(length): a long text does not
            // win by its length.
            format!("pg_catalog.ts_rank_cd({doc}, {query}, 32)")
        };
        let mut columns = vec![
            Term::One(format!("{d}.e"), Ty::Ref),
            Term::One(format!("{d}.v"), Ty::Str),
        ];
        if !rum {
            columns.push(Term::One(format!("{d}.tx"), Ty::Ref));
        }
        columns.push(Term::One(real(&score), Ty::Double));
        let last = columns.len() - 1;
        self.relation(b, f, columns, Some((last, "DESC")))
    }

    /// `(fuzzy-match $ :attr "pattern" k) [[?e ?value]]`: at most k edits
    /// away from a TRE pattern (pg_tre).
    fn fuzzy_match(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        arity(
            f,
            4,
            4,
            "[(fuzzy-match $ :issue/title \"databse\" 1) [[?e ?v]]]",
        )?;
        let attr = self.attr_arg(f, 1)?;
        let pattern = self.text_arg(b, f, 2)?;
        let k = self.number_arg(b, f, 3)?;
        // More edits make the compiled pattern grow without bound.
        if !(0.0..=8.0).contains(&k) || k.fract() != 0.0 {
            return Err(
                format!(":db.error/fn-arg fuzzy-match k must be in [0, 8], got {k}.").into(),
            );
        }
        let pattern = self.params.bind(pattern);
        let datoms = self.datoms(Ty::Str, Some(attr.entid), false);
        let d = self.alias('t');
        b.from.push(format!("({datoms}) AS {d}"));
        b.conds.push(format!(
            "{d}.v {} {}({pattern}, {k}::INT)",
            ext_operator("pg_tre", "%~~"),
            ext_qualified("pg_tre", "tre_pattern")
        ));
        let columns = vec![
            Term::One(format!("{d}.e"), Ty::Ref),
            Term::One(format!("{d}.v"), Ty::Str),
        ];
        self.relation(b, f, columns, None)
    }

    /// `(similar-to $ :attr "text" threshold) [[?e ?value ?score]]`: trigram
    /// similarity (pg_trgm).
    fn similar_to(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        arity(
            f,
            4,
            4,
            "[(similar-to $ :issue/title \"databse\" 0.3) [[?e ?v ?score]]]",
        )?;
        let attr = self.attr_arg(f, 1)?;
        let text = self.text_arg(b, f, 2)?;
        let threshold = self.number_arg(b, f, 3)?;
        if !(threshold > 0.0 && threshold <= 1.0) {
            return Err(format!(
                ":db.error/fn-arg similar-to threshold must be in (0.0, 1.0], got {threshold}. \
                 Lower thresholds match more loosely; pg_trgm's default is 0.3."
            )
            .into());
        }
        let text = self.params.bind(text);
        let threshold = self.params.bind(threshold);
        let datoms = self.datoms(Ty::Str, Some(attr.entid), false);
        let d = self.alias('t');
        b.from.push(format!("({datoms}) AS {d}"));
        let similarity = format!("{}({d}.v, {text})", ext_qualified("pg_trgm", "similarity"));
        b.conds.push(format!("{similarity} >= {threshold}::REAL"));
        let columns = vec![
            Term::One(format!("{d}.e"), Ty::Ref),
            Term::One(format!("{d}.v"), Ty::Str),
            Term::One(real(&similarity), Ty::Double),
        ];
        self.relation(b, f, columns, Some((2, "DESC")))
    }

    /// `(bm25-match $ :attr "query" k) [[?e ?score]]`: the k best matches by
    /// BM25 (pg_fts).  A smaller score is a better match.
    fn bm25_match(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        arity(
            f,
            4,
            4,
            "[(bm25-match $ :doc/body \"quick fox\" 10) [[?e ?score]]]",
        )?;
        let attr = self.attr_arg(f, 1)?;
        let query = self.text_arg(b, f, 2)?;
        let k = self.count_arg(b, f, 3)?;
        self.current_only(f)?;
        let lang = self.language(&attr);
        let query = self.params.bind(query);
        let k = self.params.bind(k);
        // mentat.create_fts_index builds a partial index on one attribute of
        // one store.  The planner uses it only when the query's own condition
        // implies the index's, so both ids are written out.
        let doc = format!(
            "{}('{lang}'::pg_catalog.regconfig, t.v)",
            ext_qualified("pg_fts", "to_ftsdoc")
        );
        let query = format!(
            "{}('{lang}'::pg_catalog.regconfig, {query})",
            ext_qualified("pg_fts", "to_ftsquery")
        );
        let rank = format!("{doc} {} {query}", ext_operator("pg_fts", "<=>"));
        let d = self.alias('t');
        b.from.push(format!(
            "(SELECT t.e, {rank} AS score FROM {}current_text t WHERE t.a = {} \
             AND t.store_id = {} AND {doc} {} {query} ORDER BY {rank} LIMIT {k}) AS {d}",
            self.prefix,
            attr.entid,
            self.store_id,
            ext_operator("pg_fts", "@@@"),
        ));
        self.ranked(b, f, &d)
    }

    /// Bind `[[?e ?score]]` to a table of the nearest entities.
    fn ranked(&mut self, b: &mut Body, f: &WhereFn, table: &str) -> Result<(), Error> {
        let columns = vec![
            Term::One(format!("{table}.e"), Ty::Ref),
            Term::One(format!("{table}.score::DOUBLE PRECISION"), Ty::Double),
        ];
        self.relation(b, f, columns, Some((1, "ASC")))
    }

    // ------------------------------------------------------------------
    // Vectors and models
    // ------------------------------------------------------------------

    /// `(vector-near $ :attr "[1,2]" k [:cosine]) [[?e ?distance]]` (pgvector)
    /// and `turbovec-near` (pg_turbovec): the k nearest vectors.  The vectors
    /// are in a table per attribute that mentat.attach_vector_attribute made.
    fn vector_near(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        let op = f.operator.0.as_str();
        let turbo = op == "turbovec-near";
        self.default_store_only(
            f,
            if turbo {
                "mentat.attach_turbovec_attribute"
            } else {
                "mentat.attach_vector_attribute"
            },
        )?;
        arity(
            f,
            4,
            5,
            &format!("[({op} $ :doc/embedding \"[0.1,0.2,0.3]\" 5) [[?e ?dist]]]"),
        )?;
        let attr = self.attr_arg(f, 1)?;
        let vector = self.text_arg(b, f, 2)?;
        let k = self.count_arg(b, f, 3)?;
        self.current_only(f)?;
        let distance = match f.args.get(4).map(ToString::to_string).as_deref() {
            None | Some(":cosine") => "<=>",
            Some(":l2") => "<->",
            Some(":inner") => "<#>",
            Some(":l1") if turbo => "<+>",
            Some(other) => {
                let l1 = if turbo { ", :l1" } else { "" };
                return Err(format!(
                    ":db.error/fn-arg {op} distance op must be one of :cosine, :l2, :inner{l1}, \
                     got {other}."
                )
                .into());
            }
        };
        let (ext, suffix) = if turbo {
            ("pg_turbovec", "tvec")
        } else {
            ("vector", "vector")
        };
        // pg_turbovec always installs into the schema turbovec.
        let (distance, ty) = if turbo {
            (
                format!("OPERATOR(turbovec.{distance})"),
                "turbovec.vector".to_string(),
            )
        } else {
            (ext_operator(ext, distance), ext_qualified(ext, "vector"))
        };
        let vector = self.params.bind(vector);
        let k = self.params.bind(k);
        let d = self.alias('t');
        let score = format!("v {distance} {vector}::{ty}");
        b.from.push(format!(
            "(SELECT e, {score} AS score FROM mentat.attr_{}_{suffix} ORDER BY {score} \
             LIMIT {k}) AS {d}",
            attr.entid
        ));
        self.ranked(b, f, &d)
    }

    /// `(infer-near $ :attr "text" k [:model]) [[?e ?distance]]` (pg_infer).
    /// The model is the one infer.default_model names.
    fn infer_near(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        arity(
            f,
            4,
            5,
            "[(infer-near $ :paper/title \"neural architecture search\" 10) [[?e ?dist]]]",
        )?;
        let attr = self.attr_arg(f, 1)?;
        let text = self.text_arg(b, f, 2)?;
        let k = self.count_arg(b, f, 3)?;
        Self::model_arg(f, 4)?;
        let text = self.params.bind(text);
        let k = self.params.bind(k);
        let datoms = self.datoms(Ty::Str, Some(attr.entid), false);
        let d = self.alias('t');
        let score = format!(
            "v {} {text}::pg_catalog.text",
            ext_operator("pg_infer", "<~>")
        );
        b.from.push(format!(
            "(SELECT e, {score} AS score FROM ({datoms}) AS t ORDER BY {score} LIMIT {k}) AS {d}"
        ));
        self.ranked(b, f, &d)
    }

    /// pg_infer's set-returning functions.
    fn infer_table(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        let op = f.operator.0.as_str();
        let int = |c: &str| (format!("{c}::BIGINT"), Ty::Long);
        let float = |c: &str| (format!("{c}::DOUBLE PRECISION"), Ty::Double);
        let text = |c: &str| (c.to_string(), Ty::Str);
        let (func, columns) = match op {
            "infer-walk" => (
                "walk",
                vec![
                    int("layer"),
                    int("feature"),
                    float("gate_score"),
                    text("concept"),
                ],
            ),
            "infer-describe" => (
                "describe",
                vec![
                    text("relation"),
                    text("target"),
                    float("gate_score"),
                    int("layer"),
                ],
            ),
            _ => (
                "infer",
                vec![text("token"), float("probability"), int("rank")],
            ),
        };
        let min = if op == "infer-describe" { 1 } else { 2 };
        arity(f, min, 3, &format!("[({op} \"France\" ...) [[?a ?b ...]]]"))?;
        let subject = self.text_function_arg(b, f, 0)?;
        // Every argument, with its type: an overload that fits a shorter call
        // better could be anybody's.
        let rest = match (op, f.args.get(1)) {
            ("infer-describe", None | Some(FnArg::IdentOrKeyword(_))) => {
                "NULL::pg_catalog.text, NULL::DOUBLE PRECISION".to_string()
            }
            ("infer-describe", _) => {
                let threshold = self.number_arg(b, f, 1)?;
                format!("NULL::pg_catalog.text, {}", self.params.bind(threshold))
            }
            _ => format!("{}::INT, NULL::pg_catalog.text", self.count_arg(b, f, 1)?),
        };
        Self::model_arg(f, 2)?;
        let d = self.alias('t');
        // Lateral, as the subject may be a variable's value.
        b.from.push(format!(
            "LATERAL {}({subject}, {rest}) AS {d}",
            ext_qualified("pg_infer", func)
        ));
        let columns = columns
            .into_iter()
            .map(|(c, ty)| Term::One(format!("{d}.{c}"), ty))
            .collect();
        self.relation(b, f, columns, None)
    }

    // ------------------------------------------------------------------
    // Functions of text
    // ------------------------------------------------------------------

    /// A string constant or the text of a bound variable.
    fn text_function_arg(&mut self, b: &mut Body, f: &WhereFn, i: usize) -> Result<String, Error> {
        let arg = self.operand(b, &f.args[i])?;
        let mixed = matches!(&arg, Operand::Term(Term::Mixed { .. }));
        let Some(text) = self.string(arg) else {
            let error = bad_arg(f, i, "a string or a variable bound to strings");
            b.mistyped(error.to_string());
            return Ok("NULL::pg_catalog.text".to_string());
        };
        if mixed {
            b.conds.push(format!("{text} IS NOT NULL"));
        }
        Ok(text)
    }

    /// The functions of one or two strings: fuzzystrmatch's, and pg_infer's
    /// similarity and implication.
    fn text_function(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        let op = f.operator.0.as_str();
        let (min, max) = match op {
            "soundex" | "daitch-mokotoff" => (1, 1),
            "levenshtein" | "metaphone" => (2, 2),
            _ => (2, 3),
        };
        arity(f, min, max, &format!("[({op} ?name ...) ?result]"))?;
        let x = self.text_function_arg(b, f, 0)?;
        let fuzzy = |name: &str| ext_qualified("fuzzystrmatch", name);
        let (sql, ty) = match op {
            "soundex" => (format!("{}({x})", fuzzy("soundex")), Ty::Str),
            // An array, as text.
            "daitch-mokotoff" => (
                format!("{}({x})::pg_catalog.text", fuzzy("daitch_mokotoff")),
                Ty::Str,
            ),
            "metaphone" => {
                let n = self.count_arg(b, f, 1)?;
                (format!("{}({x}, {n}::INT)", fuzzy("metaphone")), Ty::Str)
            }
            _ => {
                let y = self.text_function_arg(b, f, 1)?;
                let model = Self::model_arg(f, 2)?;
                match (op, model) {
                    ("levenshtein", _) => (
                        format!("{}({x}, {y})::BIGINT", fuzzy("levenshtein")),
                        Ty::Long,
                    ),
                    ("infer-similar", _) => (
                        format!(
                            "{}({x}, {y})::DOUBLE PRECISION",
                            ext_qualified("pg_infer", "infer_similarity")
                        ),
                        Ty::Double,
                    ),
                    (_, model) => {
                        let model = match model {
                            Some(m) => self.params.bind(m),
                            None => "NULL::pg_catalog.text".to_string(),
                        };
                        let implies = ext_qualified("pg_infer", "implies");
                        // 1 or 0.
                        (
                            format!("{implies}({x}, {y}, {model})::INT::BIGINT"),
                            Ty::Long,
                        )
                    }
                }
            }
        };
        let alias = self.lateral(b, &[(sql, "v")]);
        self.bind_result(b, f, Term::One(format!("{alias}.v"), ty))
    }

    // ------------------------------------------------------------------
    // PostGIS
    // ------------------------------------------------------------------

    /// `(geom-near $ :attr "WKT" k)` and `(geom-within $ :attr "WKT" radius)`
    /// bind `[[?e ?distance]]`; `geom-contains` and `geom-intersects` bind
    /// `[[?e]]`.  The geometries are in a table per attribute that
    /// mentat.attach_geometry_attribute made.
    fn geom(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        let op = f.operator.0.as_str();
        self.default_store_only(f, "mentat.attach_geometry_attribute")?;
        let measured = matches!(op, "geom-near" | "geom-within");
        let n = if measured { 4 } else { 3 };
        arity(
            f,
            n,
            n,
            &format!("[({op} $ :place/loc \"POINT(0 0)\" ...) [[?e ...]]]"),
        )?;
        let attr = self.attr_arg(f, 1)?;
        let wkt = self.text_arg(b, f, 2)?;
        self.current_only(f)?;
        let table = format!("attr_{}_geom", attr.entid);
        let st = |name: &str| ext_qualified("postgis", name);
        // PostGIS compares geometries of one SRID only: the column's.
        let srid = Spi::connect(|client| {
            let sql = format!(
                "SELECT srid FROM {} WHERE f_table_schema::pg_catalog.text = 'mentat' \
                 AND f_table_name::pg_catalog.text = '{table}' AND f_geometry_column::pg_catalog.text = 'geom'",
                st("geometry_columns")
            );
            client.select(&sql, Some(1), &[])?.first().get_one::<i32>()
        })
        .ok()
        .flatten()
        .unwrap_or(0);
        let wkt = self.params.bind(wkt);
        let shape = format!("{}({wkt}, {srid})", st("ST_GeomFromText"));
        let distance = format!("{}(geom, {shape})", st("ST_Distance"));
        let rest = match op {
            "geom-near" => {
                let k = self.count_arg(b, f, 3)?;
                let knn = ext_operator("postgis", "<->");
                format!("ORDER BY geom {knn} {shape} LIMIT {}", self.params.bind(k))
            }
            "geom-within" => {
                let radius = self.number_arg(b, f, 3)?;
                if !radius.is_finite() || radius <= 0.0 {
                    return Err(format!(
                        ":db.error/fn-arg geom-within radius must be > 0, got {radius}."
                    )
                    .into());
                }
                let radius = self.params.bind(radius);
                format!("WHERE {}(geom, {shape}, {radius})", st("ST_DWithin"))
            }
            "geom-contains" => format!("WHERE {}(geom, {shape})", st("ST_Contains")),
            _ => format!("WHERE {}(geom, {shape})", st("ST_Intersects")),
        };
        let d = self.alias('t');
        b.from.push(format!(
            "(SELECT e, {distance} AS score FROM mentat.{table} {rest}) AS {d}"
        ));
        if measured {
            return self.ranked(b, f, &d);
        }
        self.relation(b, f, vec![Term::One(format!("{d}.e"), Ty::Ref)], None)
    }

    // ------------------------------------------------------------------
    // pg_gaps
    // ------------------------------------------------------------------

    /// `(gaps-marginals "model" :attr) [[?e ?value ?p ?component]]`: one row
    /// per value of each missing `:attr`, with its posterior probability.
    /// `gaps-impute`: one row per missing value, its value in the most
    /// probable completion of its component.
    ///
    /// The model's column is the one whose comment is the ident, which
    /// mentat.create_gaps_view writes, so two views in one model that share a
    /// column name don't mix.
    fn gaps(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        let op = f.operator.0.as_str();
        let func = if op == "gaps-impute" {
            "impute"
        } else {
            "marginals"
        };
        if f.args.len() != 2 {
            return Err(format!(
                ":db.error/fn-arity {op} requires exactly 2 arguments (\"model\" :attr), got {}. \
                 Example: [({op} \"cancer\" :patient/smoker) [[?e ?value ?p]]]",
                f.args.len()
            )
            .into());
        }
        let model = self.text_arg(b, f, 0).map_err(|_| -> Error {
            format!(
                ":db.error/fn-arg {op} first argument must be the pg_gaps model name, a string."
            )
            .into()
        })?;
        let FnArg::IdentOrKeyword(ident) = &f.args[1] else {
            return Err(format!(
                ":db.error/fn-arg {op} second argument must be a keyword attribute \
                 (e.g. :patient/smoker)."
            )
            .into());
        };
        if !matches!(f.binding, Binding::BindRel(_)) {
            return Err(format!(
                ":db.error/fn-binding {op} requires a relation binding [[?e ?value ?p]]."
            )
            .into());
        }
        let Some(gaps) = crate::functions::virtual_tables::extension_schema("pg_gaps") else {
            return Err(format!(
                ":db.error/missing-extension {op} needs pg_gaps, which is not installed in this \
                 database. pg_gaps is an OPTIONAL probabilistic-inference extension for \
                 pg_mentat (PostgreSQL 17+); install it per \
                 https://codeberg.org/gregburd/pg_gaps and run CREATE EXTENSION pg_gaps."
            )
            .into());
        };
        let ty = self.attr(&ident.to_string())?.ty;
        let model = self.params.bind(model);
        let ident = self.params.bind(ident.to_string());
        let g = self.alias('t');
        b.from.push(format!(
            "(SELECT (g.entity OPERATOR(pg_catalog.->>) 'e'::pg_catalog.text)::BIGINT AS e, g.value, g.probability, \
             g.component::BIGINT AS component \
             FROM {gaps}.{func}({model}, NULL::pg_catalog.regclass, NULL::pg_catalog.jsonb) g \
             JOIN pg_catalog.pg_attribute ga ON ga.attrelid = g.rel::pg_catalog.oid AND ga.attname = g.attname \
             AND pg_catalog.col_description(ga.attrelid, ga.attnum) = {ident}) AS {g}"
        ));
        // The view writes a value as text: a ref as its ident, or as its
        // entity id if it has none.
        let value = match ty {
            Ty::Str => Term::One(format!("{g}.value"), ty),
            Ty::Kw => Term::One(format!("pg_catalog.substr({g}.value, 2)"), ty),
            Ty::Ref => {
                let named = format!("{g}.value LIKE ':%'");
                let columns: Vec<(String, &str)> = std::iter::once((
                    format!(
                        "CASE WHEN {named} THEN {} ELSE {} END::SMALLINT",
                        Ty::Kw.tag(),
                        Ty::Ref.tag()
                    ),
                    TAG,
                ))
                .chain(Ty::ALL.into_iter().map(|t| {
                    let x = match t {
                        Ty::Kw => {
                            format!("CASE WHEN {named} THEN pg_catalog.substr({g}.value, 2) END")
                        }
                        Ty::Ref => format!("CASE WHEN NOT {named} THEN {g}.value::BIGINT END"),
                        _ => format!("NULL::{}", t.sql()),
                    };
                    (x, t.col())
                }))
                .collect();
                let v = self.lateral(b, &columns);
                Term::Mixed {
                    prefix: format!("{v}."),
                    number: false,
                }
            }
            _ => Term::One(format!("({g}.value)::{}", ty.sql()), ty),
        };
        let columns = vec![
            Term::One(format!("{g}.e"), Ty::Ref),
            value,
            Term::One(format!("{g}.probability"), Ty::Double),
            Term::One(format!("{g}.component"), Ty::Long),
        ];
        self.relation(b, f, columns, None)
    }
}
