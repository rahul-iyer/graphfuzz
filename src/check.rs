//! Runs a generated case on the reference engine and on each engine under test, and decides what the
//! answers mean.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::ast::*;
use crate::engine::{Engine, Outcome, Variant};
use crate::generate::Generated;
use crate::plan::Plan;
use crate::profile::Profile;
use crate::render;
use crate::rewrite::{self, Context, Rewrite, counted, ordered};
use crate::rng::Rng;
use crate::schema::Schema;
use crate::truth::{Answer, Graph, Semantics, Stop};
use crate::value::{Row, Val, multiset, same_rows, sequence};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ErrorKind {
    NotImplemented,
    Parser,
    Binder,
    Runtime,
    Internal,
}

/// What one engine's answer to a case means, judged against the reference engine.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Verdict {
    /// The engine and the reference returned the same rows.
    Agree,
    BothReject {
        target: String,
        reference: String,
    },
    /// The rows differ: a correctness bug in one of the engines.
    /// The first 20 rows of each side, and how many each returned.
    Mismatch {
        target: Vec<String>,
        reference: Vec<String>,
        target_rows: usize,
        reference_rows: usize,
        /// A known way to read the query that explains the engine's rows, or whose answer the fixture says is wrong.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<String>,
    },
    /// The rows differ, and the fixture itself says the engine is right and the reference wrong.
    ReferenceWrong {
        target_rows: usize,
        reference_rows: usize,
    },
    /// The rows differ, but the query has several right answers: an engine may choose among tied paths or rows.
    Ambiguous,
    /// The rows differ only by match mode: the reference returns the engine's rows once every MATCH may
    /// repeat edges (REPEATABLE ELEMENTS). One known difference, kept apart from wrong answers.
    MatchMode {
        target_rows: usize,
        reference_rows: usize,
    },
    /// The engine rejected what the reference ran.
    TargetRejects {
        kind: ErrorKind,
        message: String,
    },
    /// The reference rejected what the engine ran.
    ReferenceRejects {
        message: String,
    },
    /// The reference cannot express the case; the engine ran it and passed its own checks.
    TargetOnlyOk,
    TargetOnlyError {
        kind: ErrorKind,
        message: String,
    },
    /// The engine contradicts itself or its data: an oracle that needs no other engine failed.
    Metamorphic {
        oracle: String,
        /// The rewrite, setting or reading the answer contradicts, in the engine's dialect.
        variant: String,
        detail: String,
        /// What the oracle expects and what the engine gave: the first 20 rows of each.
        #[serde(default)]
        expected: Vec<String>,
        #[serde(default)]
        actual: Vec<String>,
    },
    Crash(String),
    Timeout,
    /// The reference passed its own checks; it has no other engine to agree with.
    SelfChecked,
    /// Not checked, and why.
    Skipped(String),
    /// The engine's dialect lacks these features of the case.
    Unsupported(Vec<String>),
}

impl Verdict {
    pub fn name(&self) -> &'static str {
        match self {
            Verdict::Agree => "agree",
            Verdict::BothReject { .. } => "both_reject",
            Verdict::Mismatch { .. } => "mismatch",
            Verdict::MatchMode { .. } => "match_mode",
            Verdict::ReferenceWrong { .. } => "reference_wrong",
            Verdict::Ambiguous => "ambiguous",
            Verdict::TargetRejects { kind: ErrorKind::Internal, .. } | Verdict::TargetOnlyError { kind: ErrorKind::Internal, .. } => "internal_error",
            Verdict::TargetRejects { .. } => "rejects",
            Verdict::ReferenceRejects { .. } => "reference_rejects",
            Verdict::TargetOnlyOk => "unchecked_ok",
            Verdict::TargetOnlyError { .. } => "unchecked_error",
            Verdict::Metamorphic { oracle, .. } if oracle.starts_with("internal_error") => "internal_error",
            Verdict::Metamorphic { .. } => "metamorphic",
            Verdict::Crash(_) => "crash",
            Verdict::Timeout => "timeout",
            Verdict::SelfChecked => "self_checked",
            Verdict::Skipped(_) => "skipped",
            Verdict::Unsupported(_) => "unsupported",
        }
    }

    /// Whether the engine is at fault: a wrong answer, a contradiction, a crash, a hang or an internal error.
    pub fn is_bug(&self) -> bool {
        matches!(self.name(), "mismatch" | "metamorphic" | "internal_error" | "crash" | "timeout")
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Reduced {
    pub query: String,
    pub features: Vec<String>,
}

#[derive(Serialize, Clone)]
pub struct CaseResult {
    pub id: usize,
    pub phase: String,
    pub tags: BTreeSet<&'static str>,
    pub mutation: bool,
    /// The case in GQL, whatever engines ran it.
    pub gql: String,
    /// The text each engine was sent, by engine name.
    pub queries: BTreeMap<String, String>,
    pub verdicts: BTreeMap<String, Verdict>,
    /// The smallest query found that fails the same way, by engine name.
    pub reduced: BTreeMap<String, Reduced>,
    /// How many rows the reference returned, for a query it answered.
    pub rows: Option<usize>,
    /// How many bindings the query's clauses produce on the reference, below its RETURN: zero means the
    /// patterns matched nothing, however many rows an aggregate then returns.
    pub bindings: Option<u64>,
    /// The engines whose answer is the one computed from the fixture.
    pub verified: BTreeSet<String>,
}

pub fn classify(message: &str) -> ErrorKind {
    let lower = message.to_lowercase();
    let any = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if message.contains("INTERNAL Error") || any(&["internal error", "assertion"]) {
        ErrorKind::Internal
    } else if any(&["not implemented", "not supported", "unsupported"]) {
        ErrorKind::NotImplemented
    } else if any(&[
        "invalid input",
        "mismatched input",
        "no viable alternative",
        "extraneous input",
        "syntax error at or near",
        "parser error",
        "parser exception",
    ]) {
        ErrorKind::Parser
    } else if any(&["binder", "type mismatch", "not defined", "semanticerror", "statement.syntaxerror"]) {
        // Neo4j files type and scoping errors under SyntaxError; only "Invalid input" is a syntax error.
        ErrorKind::Binder
    } else {
        ErrorKind::Runtime
    }
}

/// An error message without the parts that vary between occurrences: positions, numbers, and quoted names.
pub fn signature(message: &str) -> String {
    let first = message.lines().next().unwrap_or("");
    let mut result = String::new();
    let mut chars = first.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if let Some(open) = quote {
            if c == open {
                quote = None;
                result.push('…');
                result.push(c);
            }
            continue;
        }
        match c {
            '\'' | '`' | '"' => {
                quote = Some(c);
                result.push(c);
            }
            '0'..='9' => {
                while chars.peek().is_some_and(|next| next.is_ascii_digit()) {
                    chars.next();
                }
                result.push('#');
            }
            _ => result.push(c),
        }
    }
    let result = match result.find(" (line #, column #)") {
        Some(position) => format!("{}{}", &result[..position], &result[position + " (line #, column #)".len()..]),
        None => result,
    };
    result.chars().take(180).collect()
}

/// Whether two verdicts are the same failure: the same kind, error message, or broken rewrite.
pub fn same_failure(left: &Verdict, right: &Verdict) -> bool {
    match (left, right) {
        (Verdict::TargetRejects { message: a, .. }, Verdict::TargetRejects { message: b, .. })
        | (Verdict::TargetOnlyError { message: a, .. }, Verdict::TargetOnlyError { message: b, .. }) => signature(a) == signature(b),
        (Verdict::Metamorphic { oracle: a, expected: b, actual: c, .. }, Verdict::Metamorphic { oracle: d, expected: e, actual: f, .. }) => {
            a == d && (a.contains('@') || mismatch_shape(c.len(), b.len()) == mismatch_shape(f.len(), e.len()))
        }
        // A smaller query must differ the same way, or reduction swaps a subtle bug for a louder one.
        (
            Verdict::Mismatch { target_rows: a, reference_rows: b, cause: left, .. },
            Verdict::Mismatch { target_rows: c, reference_rows: d, cause: right, .. },
        ) => left == right && mismatch_shape(*a, *b) == mismatch_shape(*c, *d),
        (Verdict::MatchMode { .. }, Verdict::MatchMode { .. }) | (Verdict::Timeout, Verdict::Timeout) | (Verdict::Crash(_), Verdict::Crash(_)) => true,
        _ => false,
    }
}

/// Which side returned no rows, and which returned more.
fn mismatch_shape(target: usize, reference: usize) -> (bool, bool, std::cmp::Ordering) {
    (target == 0, reference == 0, target.cmp(&reference))
}

/// The query with every MATCH that names no match mode set to REPEATABLE ELEMENTS; None if none changes.
pub fn repeatable(original: &Query) -> Option<Query> {
    fn linear(linear: &mut Linear) -> bool {
        let mut changed = false;
        for clause in &mut linear.clauses {
            match clause {
                // Only a pattern of two edges or more, or a quantified one, can use an edge twice.
                Clause::Match { mode: mode @ None, paths, .. }
                    if paths.iter().map(|path| path.hops.len()).sum::<usize>() > 1
                        || paths.iter().any(|path| path.hops.iter().any(|(edge, _)| edge.quant.is_some())) =>
                {
                    *mode = Some(MatchMode::RepeatableElements);
                    changed = true;
                }
                Clause::Call { body, .. } => changed |= query(body),
                _ => {}
            }
        }
        changed
    }
    fn query(whole: &mut Query) -> bool {
        match whole {
            Query::Linear(part) => linear(part),
            Query::Composite(left, _, right) => query(left) | query(right),
            Query::Next(parts) => parts.iter_mut().fold(false, |changed, part| linear(part) | changed),
        }
    }
    let mut variant = original.clone();
    query(&mut variant).then_some(variant)
}

/// The queries that read back the whole graph: each node type's nodes, then each directed edge type's edges with
/// the ids of the nodes they join.
pub fn digest_queries(schema: &Schema) -> Vec<Query> {
    let node = |var: &str, label: &str| NodePat { var: Some(var.to_string()), label: Some(LabelExpr::Name(label.to_string())), ..Default::default() };
    let prop = |var: &str, name: &str| Expr::Prop(var.to_string(), name.to_string());
    let read = |path: PathPat, items: Vec<Expr>| {
        let clauses = vec![Clause::Match { optional: false, mode: None, paths: vec![path], filter: None }];
        Query::Linear(Linear { clauses, tail: Tail::Return(Return::of(items)) })
    };
    let mut queries: Vec<Query> =
        schema.nodes.iter().map(|ty| read(PathPat::node(node("n", ty.label)), ty.props.iter().map(|own| prop("n", own.name)).collect())).collect();
    for ty in schema.edges.iter().filter(|edge| !edge.undirected) {
        let mut items = vec![prop("a", "id"), prop("b", "id")];
        items.extend(ty.props.iter().map(|own| prop("e", own.name)));
        // Some engines find parallel edges only once unless the query uses the edge.
        if ty.props.is_empty() {
            items.push(Expr::Func("element_id".to_string(), vec![Expr::Var("e".to_string())]).null_test());
        }
        let hops = vec![(any_edge(Some("e"), ty.label), node("b", ty.target))];
        queries.push(read(PathPat { hops, ..PathPat::node(node("a", ty.source)) }, items));
    }
    queries
}

fn any_edge(var: Option<&str>, label: &str) -> EdgePat {
    let label = Some(LabelExpr::Name(label.to_string()));
    EdgePat { var: var.map(String::from), label, dir: Dir::Right, quant: None, props: vec![], filter: None }
}

/// Each directed edge type's edges counted without looking at the nodes they join: more than its digest has
/// means some edge lost a node.
fn edge_counts(schema: &Schema) -> Vec<Query> {
    let count = |label: &str| {
        let hops = vec![(any_edge(Some("e"), label), NodePat::default())];
        let paths = vec![PathPat { hops, ..PathPat::node(NodePat::default()) }];
        // count(e) and not count(*), for engines that find parallel edges only once unless the query uses the edge.
        let counted = Expr::agg("count", Some(Expr::Var("e".to_string())));
        let clauses = vec![Clause::Match { optional: false, mode: None, paths, filter: None }];
        Query::Linear(Linear { clauses, tail: Tail::Return(Return::of(vec![counted])) })
    };
    schema.edges.iter().filter(|edge| !edge.undirected).map(|edge| count(edge.label)).collect()
}

/// What the digest queries should return over a graph; None if that is not known.
pub fn expected_digests(graph: &Graph, schema: &Schema) -> Option<Vec<Vec<Row>>> {
    digest_queries(schema).iter().map(|query| graph.answer(query, true).ok().map(|answer| answer.rows)).collect()
}

/// How an oracle's rewrites have fared on one engine.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct OracleStats {
    /// Queries it checked, and those it could not because the engine rejected the rewrite.
    pub checked: usize,
    pub rejected: usize,
    /// Of the rewrites whose plan was compared with the original's, those planned the same way: they collapse to
    /// the same work and test little.
    pub planned: usize,
    pub collapsed: usize,
}

impl OracleStats {
    /// How readily to run the oracle: fully until its collapse rate is known, then less the more it collapses.
    fn weight(&self) -> f64 {
        if self.planned < 15 { 1.0 } else { (1.0 - self.collapsed as f64 / self.planned as f64).max(0.15) }
    }
}

/// One engine and how to talk to it.
pub struct Slot {
    pub name: String,
    pub engine: Box<dyn Engine>,
    pub profile: Profile,
    pub metamorphic: bool,
    /// Whether it holds the graph with an undirected edge type, for GQL-only exploration.
    pub undirected_graph: bool,
    /// Planner and runtime settings every query is also run under, by name.
    pub variants: Vec<(String, Variant)>,
    /// Whether a MATCH that names no match mode keeps its edges distinct, as Cypher does.
    pub different_edges: bool,
    /// Measure plans: which rewrites collapse, and which queries are planned a new way.
    pub plans: bool,
    /// How many rewrites of one query to run; 0 for all of them.
    pub rewrites: usize,
    pub oracles: BTreeMap<String, OracleStats>,
    /// Decides which rewrites run; its own stream, so it does not change what is generated.
    pub rng: Rng,
    /// For a run on a budget: when this phase of it ends. Queries with too many matches to judge are not run, as
    /// waiting for their timeouts would take the time of hundreds of others.
    pub deadline: Option<Instant>,
}

/// The query text with a variant's options after the dialect's prefix: `CYPHER 25 planner=dp MATCH ...`.
pub fn with_options(text: &str, prefix: &str, options: &str) -> String {
    match text.strip_prefix(prefix) {
        Some(rest) if !options.is_empty() => format!("{prefix}{options} {rest}"),
        _ => text.to_string(),
    }
}

fn first_error(outcomes: &[Outcome]) -> Option<&str> {
    match outcomes.last() {
        Some(Outcome::Error(message)) => Some(message),
        _ => None,
    }
}

fn shown(rows: &[Row], ordered: bool) -> Vec<String> {
    let keys = if ordered { sequence(rows) } else { multiset(rows) };
    keys.into_iter().take(20).collect()
}

/// A failure of the engine to run a rewrite of a query it ran: worth reporting if it crashed, hung or failed an
/// assertion, while a plain rejection may be a feature it lacks.
fn severe(outcome: &Outcome) -> Option<String> {
    match outcome {
        Outcome::Crash(detail) => Some(format!("crash: {detail}")),
        Outcome::Timeout => Some("timeout".to_string()),
        Outcome::Error(message) if classify(message) == ErrorKind::Internal => Some(message.clone()),
        _ => None,
    }
}

/// What a case is checked for: everything, or while reducing, only the oracle that failed.
type Focus<'a> = Option<&'a str>;

/// How long one engine's variants and rewrites of one query may take together, and those of a query a person or an
/// agent chose.
const CASE_LIMIT: Duration = Duration::from_secs(5);
const THOROUGH_LIMIT: Duration = Duration::from_secs(60);

/// The focus of a query the engine rejects, or dies of: whether it runs at all.
const REJECTION: &str = "rejection";
/// The focus of an answer that differs from the reference's.
const DIFFERENCE: &str = "difference";

impl Slot {
    fn semantics(&self) -> Semantics {
        Semantics::from(self.different_edges)
    }

    fn text(&self, query: &Query) -> String {
        render::render(query, &self.profile)
    }

    /// The plan of a query, for the statistics; None if the engine shows none.
    pub fn plan(&mut self, query: &Query) -> Option<Plan> {
        let text = self.text(query);
        self.engine.plan(&text).ok().flatten()
    }

    /// Checks an engine's answer to a read query against its data, its other settings, and rewrites of the query;
    /// the first that disagrees is the failure.
    fn metamorphic(&mut self, generated: &Generated, rows: &[Row], schema: &Schema, truth: Result<&Answer, Stop>, focus: Focus) -> Option<Verdict> {
        if !self.metamorphic {
            return None;
        }
        let query = &generated.query;
        let is_ordered = ordered(query);
        let wants = |oracle: &str| {
            focus.is_none_or(|name| {
                let name = name.strip_prefix("internal_error:").unwrap_or(name);
                name == oracle || name.split_once('@').is_some_and(|(name, _)| name == oracle)
            })
        };
        let graph = schema.graph.as_ref();
        // One slow query must not take the run's time for itself.
        let started = Instant::now();
        let deadline = self.deadline;
        let slow = || {
            let limit = if generated.thorough { THOROUGH_LIMIT } else { CASE_LIMIT };
            focus.is_none() && (started.elapsed() > limit || deadline.is_some_and(|deadline| Instant::now() > deadline))
        };

        // A difference with a name is reported only if nothing else is wrong: it would hide every bug behind it.
        let mut named: Option<Verdict> = None;

        // Ground truth: the answer computed from the fixture itself, under this engine's match mode.
        match truth {
            Ok(answer) => {
                self.oracles.entry("ground_truth".to_string()).or_default().checked += 1;
                if !same_rows(&answer.rows, rows, is_ordered && answer.ordered) {
                    let cause = graph.and_then(|graph| self.known_reading(&[(query, rows)], graph));
                    let oracle = cause.map(|cause| format!("ground_truth@{cause}")).unwrap_or_else(|| "ground_truth".to_string());
                    if wants(&oracle) {
                        let verdict = Verdict::Metamorphic {
                            oracle,
                            variant: self.text(query),
                            detail: format!("{} rows, where the fixture has {}", rows.len(), answer.rows.len()),
                            expected: shown(&answer.rows, is_ordered),
                            actual: shown(rows, is_ordered),
                        };
                        if cause.is_none() || focus.is_some() {
                            return Some(verdict);
                        }
                        named = Some(verdict);
                    }
                }
            }
            // The RETURN is not modelled; the bindings below it may be.
            Err(Stop::Unmodelled | Stop::TooMuch) => {
                if let (Query::Linear(linear), Some(graph)) = (query, graph)
                    && !linear.clauses.is_empty()
                    && wants("ground_truth_count")
                    && let Some(expected) = graph.count(&linear.clauses, self.semantics())
                {
                    let variant = counted(&linear.clauses);
                    if let Outcome::Rows { rows: actual, .. } = self.engine.read(&self.text(&variant)).ok()? {
                        self.oracles.entry("ground_truth_count".to_string()).or_default().checked += 1;
                        let expected = vec![vec![Val::int(expected as i128)]];
                        if !same_rows(&expected, &actual, false) {
                            return Some(Verdict::Metamorphic {
                                oracle: "ground_truth_count".to_string(),
                                variant: self.text(&variant),
                                detail: "count(*) of the bindings differs from the fixture's".to_string(),
                                expected: shown(&expected, false),
                                actual: shown(&actual, false),
                            });
                        }
                    }
                }
            }
            // Another run of the same query may choose otherwise, so no comparison below means anything.
            Err(Stop::Ambiguous) => return None,
        }

        // The same query under other planner and runtime settings.
        let text = self.text(query);
        for (name, variant) in self.variants.clone() {
            let oracle = format!("plan:{name}");
            if slow() || !wants(&oracle) {
                continue;
            }
            let changed = with_options(&text, &self.profile.prefix, &variant.options);
            let Ok(outcome) = self.engine.read_with(&variant.before, &changed, &variant.after) else { continue };
            let mut statements = variant.before.clone();
            statements.push(changed);
            let statements = statements.join(";\n");
            if matches!(outcome, Outcome::Timeout) && truth.err() == Some(Stop::TooMuch) {
                continue;
            }
            if let Some(verdict) = self.compared(&oracle, statements, &outcome, |other| same_rows(rows, other, is_ordered).then_some(()), rows, is_ordered) {
                return Some(verdict);
            }
        }

        // Rewrites, the ones that lead to other plans more often than those that do not.
        let context = Context { schema, different_edges: self.different_edges, partition: generated.partition.as_ref() };
        let mut below: Option<Option<Vec<Row>>> = None;
        let mut own_plan: Option<Option<Plan>> = None;
        let mut candidates = rewrite::rewrites(query, &context);
        candidates.retain(|rewrite| wants(rewrite.oracle));
        if focus.is_none() && !generated.thorough && self.rewrites > 0 && candidates.len() > self.rewrites {
            // Drawn without replacement, by weight: the largest of u^(1/weight).
            let mut drawn: Vec<(f64, Rewrite)> = candidates
                .into_iter()
                .map(|rewrite| {
                    let weight = self.oracles.get(rewrite.oracle).copied().unwrap_or_default().weight();
                    ((self.rng.range(1, 1 << 30) as f64 / (1u64 << 30) as f64).powf(1.0 / weight), rewrite)
                })
                .collect();
            drawn.sort_by(|(a, _), (b, _)| b.total_cmp(a));
            candidates = drawn.into_iter().take(self.rewrites).map(|(_, rewrite)| rewrite).collect();
        }
        for rewrite in candidates {
            if slow() {
                break;
            }
            let original = if rewrite.counted {
                let Query::Linear(linear) = query else { continue };
                let whole = self.text(&counted(&linear.clauses));
                match below.get_or_insert_with(|| self.engine.read(&whole).ok().and_then(|outcome| outcome.rows().cloned())) {
                    Some(rows) => rows.clone(),
                    None => continue,
                }
            } else {
                rows.to_vec()
            };
            let mut by_part = Vec::new();
            let mut complete = true;
            let texts: Vec<String> = rewrite.parts.iter().map(|part| self.text(part)).collect();
            for (part, text) in rewrite.parts.iter().zip(&texts) {
                let Ok(outcome) = self.engine.read(text) else { continue };
                let fair = matches!(outcome, Outcome::Timeout) && graph.is_some_and(|graph| graph.answer(part, self.semantics()).err() == Some(Stop::TooMuch));
                if let Some(error) = severe(&outcome).filter(|_| !fair) {
                    return Some(Verdict::Metamorphic {
                        oracle: format!("internal_error:{}", rewrite.oracle),
                        variant: text.clone(),
                        detail: error,
                        expected: vec![],
                        actual: vec![],
                    });
                }
                match outcome {
                    Outcome::Rows { rows, .. } => by_part.push(rows),
                    _ => complete = false,
                }
            }
            let stats = self.oracles.entry(rewrite.oracle.to_string()).or_default();
            if !complete {
                stats.rejected += 1;
                continue;
            }
            stats.checked += 1;
            if self.plans && focus.is_none() && rewrite.parts.len() == 1 && !rewrite.counted && self.rng.chance(0.1) {
                let own = own_plan.get_or_insert_with(|| self.engine.plan(&text).ok().flatten()).clone();
                if let (Some(own), Ok(Some(other))) = (own, self.engine.plan(&texts[0])) {
                    let stats = self.oracles.entry(rewrite.oracle.to_string()).or_default();
                    stats.planned += 1;
                    stats.collapsed += usize::from(own.shape() == other.shape());
                }
            }
            let derived = by_part.concat();
            if rewrite.relation.holds(&original, &derived) == Some(false) {
                // Two queries that differ only under the engine's own reading of MATCH show that reading again.
                let whole = if let (true, Query::Linear(linear)) = (rewrite.counted, query) { counted(&linear.clauses) } else { query.clone() };
                let mut answers: Vec<(&Query, &[Row])> = vec![(&whole, &original)];
                answers.extend(rewrite.parts.iter().zip(by_part.iter().map(Vec::as_slice)));
                // What the fixture says about each query: which of them is wrong, or that one has several right answers.
                let judged: Vec<Option<bool>> = match graph {
                    Some(graph) => {
                        let truths: Vec<_> = answers.iter().map(|(query, _)| graph.answer(query, self.semantics())).collect();
                        if truths.iter().any(|truth| matches!(truth, Err(Stop::Ambiguous))) {
                            continue;
                        }
                        truths.iter().zip(&answers).map(|(truth, (_, rows))| truth.as_ref().ok().map(|answer| same_rows(&answer.rows, rows, false))).collect()
                    }
                    None => vec![None; answers.len()],
                };
                let blame = match (judged[0], judged[1..].contains(&Some(false))) {
                    (Some(false), true) => "; the fixture contradicts both",
                    (Some(false), false) => "; by the fixture the query's own answer is wrong",
                    (_, true) => "; by the fixture the rewrite's answer is wrong",
                    _ => "",
                };
                let cause = graph.and_then(|graph| self.known_reading(&answers, graph));
                let verdict = Verdict::Metamorphic {
                    oracle: cause.map(|cause| format!("{}@{cause}", rewrite.oracle)).unwrap_or_else(|| rewrite.oracle.to_string()),
                    variant: texts.join(";\n"),
                    detail: format!("{} rows, and {} from the rewrite, where {:?} should hold{blame}", original.len(), derived.len(), rewrite.relation),
                    expected: shown(&original, is_ordered),
                    actual: shown(&derived, is_ordered),
                };
                if cause.is_none() || focus.is_some() {
                    return Some(verdict);
                }
                named = named.or(Some(verdict));
            }
        }
        named
    }

    /// A verdict on another way to run the same query, unless its rows are the same.
    fn compared(
        &mut self,
        oracle: &str,
        variant: String,
        outcome: &Outcome,
        same: impl Fn(&[Row]) -> Option<()>,
        rows: &[Row],
        ordered: bool,
    ) -> Option<Verdict> {
        if let Some(error) = severe(outcome) {
            return Some(Verdict::Metamorphic { oracle: format!("internal_error:{oracle}"), variant, detail: error, expected: vec![], actual: vec![] });
        }
        let stats = self.oracles.entry(oracle.to_string()).or_default();
        let Outcome::Rows { rows: other, .. } = outcome else {
            stats.rejected += 1;
            return None;
        };
        stats.checked += 1;
        if same(other).is_some() {
            return None;
        }
        Some(Verdict::Metamorphic {
            oracle: oracle.to_string(),
            variant,
            detail: format!("{} rows by default, {} here", rows.len(), other.len()),
            expected: shown(rows, ordered),
            actual: shown(other, ordered),
        })
    }

    /// The name of one reading of MATCH under which all of the engine's answers are right, though the standard's
    /// reading gives others.
    fn known_reading(&self, answers: &[(&Query, &[Row])], graph: &Graph) -> Option<&'static str> {
        let base = self.semantics();
        let right = |query: &Query, rows: &[Row], reading: Semantics| graph.answer(query, reading).is_ok_and(|answer| same_rows(&answer.rows, rows, false));
        // Right but for the order of the rows, which no reading changes.
        if answers.iter().all(|(query, rows)| right(query, rows, base)) {
            return None;
        }
        let other = Semantics { different_edges: !base.different_edges, ..base };
        let no_keys = Semantics { constants_are_no_keys: true, ..base };
        let trails = Semantics { trails: true, different_edges: false, ..base };
        // Whether a WITH * uses an edge is up to the engine, so each answer may be read either way.
        let once = |reading: Semantics| vec![Semantics { parallel_once: true, ..reading }, reading];
        [
            ("self_loop_counted_twice", vec![Semantics { loops_twice: true, ..base }]),
            ("other_match_mode", vec![other]),
            ("edges_distinct_within_a_path", vec![trails]),
            ("edges_distinct_within_a_path_and_self_loop_counted_twice", vec![Semantics { loops_twice: true, ..trails }]),
            ("parallel_edges_once_unless_used", once(base)),
            ("parallel_edges_once_unless_used_in_the_other_match_mode", once(other)),
            ("constants_are_not_grouping_keys", vec![no_keys, base]),
            ("lists_are_collected_as_sql_arrays", vec![Semantics { sql_arrays: true, ..base }]),
            (
                "lists_are_collected_as_sql_arrays_and_constants_are_not_grouping_keys",
                vec![Semantics { sql_arrays: true, ..no_keys }, Semantics { sql_arrays: true, ..base }],
            ),
        ]
        .into_iter()
        .find(|(_, readings)| answers.iter().all(|(query, rows)| readings.iter().any(|reading| right(query, rows, *reading))))
        .map(|(name, _)| name)
        .or_else(|| {
            let any_order = |query: &Query, rows: &[Row]| right(query, rows, base) || reordered(rows).iter().any(|rows| right(query, rows, base));
            answers.iter().all(|(query, rows)| any_order(query, rows)).then_some("columns_in_another_order")
        })
    }

    /// The graph the modifications should leave, one after another.
    fn left_by(&self, generated: &Generated, graph: &Graph) -> Option<Graph> {
        let mut left = graph.clone();
        for query in generated.all() {
            left = left.apply(query, self.semantics()).ok()?;
        }
        Some(left)
    }

    /// Checks what a transaction of data modifications showed against the fixture: the graph it left inside, what
    /// others saw of it, and that a rollback undid it.
    fn writes(&mut self, generated: &Generated, trial: &Judged, schema: &Schema, focus: Focus) -> Result<Option<Verdict>> {
        let wants = |oracle: &str| focus.is_none_or(|name| name == oracle);
        let (Some(graph), true) = (&schema.graph, self.metamorphic) else { return Ok(None) };
        let Some(initial) = expected_digests(graph, schema) else { return Ok(None) };
        let names: Vec<String> = digest_queries(schema).iter().chain(&edge_counts(schema)).map(|query| self.text(query)).collect();
        let texts: Vec<String> = generated.all().map(|query| self.text(query)).collect();
        let failure = |oracle: &str, index: usize, detail: &str, expected: &[Row], actual: &[Row]| Verdict::Metamorphic {
            oracle: oracle.to_string(),
            variant: format!("{};\n{}", texts.join(";\n"), names[index]),
            detail: detail.to_string(),
            expected: shown(expected, false),
            actual: shown(actual, false),
        };
        let left = self.left_by(generated, graph);
        if let Some(expected) = left.as_ref().and_then(|graph| expected_digests(graph, schema))
            && wants("write_effect")
        {
            self.oracles.entry("write_effect".to_string()).or_default().checked += 1;
            for (index, (expected, actual)) in expected.iter().zip(&trial.inside).enumerate() {
                if let Some(actual) = actual.rows()
                    && !same_rows(expected, actual, false)
                {
                    return Ok(Some(failure("write_effect", index, "the graph after the modification is not the one it should leave", expected, actual)));
                }
            }
        }
        // A plain DELETE of a node with edges may fail only at the commit, as in Neo4j, and leave the edges until then.
        let detaches = |query: &Query| !format!("{query:?}").contains("Delete { detach: false");
        if wants("dangling_edge") && (left.is_some() || generated.all().all(detaches)) {
            self.oracles.entry("dangling_edge".to_string()).or_default().checked += 1;
            let first_edge = schema.nodes.len();
            let edges = initial.len() - first_edge;
            for index in 0..edges {
                let (Some(joined), Some(counted)) =
                    (trial.inside.get(first_edge + index).and_then(Outcome::rows), trial.inside.get(initial.len() + index).and_then(Outcome::rows))
                else {
                    continue;
                };
                let expected = vec![vec![Val::int(joined.len() as i128)]];
                if !same_rows(&expected, counted, false) {
                    return Ok(Some(failure(
                        "dangling_edge",
                        initial.len() + index,
                        "edges counted alone and edges joined with their nodes differ",
                        &expected,
                        counted,
                    )));
                }
            }
        }
        if wants("isolation") {
            self.oracles.entry("isolation".to_string()).or_default().checked += 1;
            for (index, seen) in &trial.outside {
                if let Some(seen) = seen.rows()
                    && !same_rows(&initial[*index], seen, false)
                {
                    let detail = "another session saw a transaction that had not committed";
                    return Ok(Some(failure("isolation", *index, detail, &initial[*index], seen)));
                }
            }
        }
        if wants("rollback") {
            self.oracles.entry("rollback".to_string()).or_default().checked += 1;
            for &index in &trial.changed {
                let expected = &initial[index];
                let outcome = self.engine.read(&names[index])?;
                if let Some(rows) = outcome.rows()
                    && !same_rows(expected, rows, false)
                {
                    return Ok(Some(failure("rollback", index, "the graph after ROLLBACK is not the one before the transaction", expected, rows)));
                }
            }
        }
        Ok(None)
    }
}

/// What an engine made of a case.
struct Judged {
    /// The query's outcome, or each modification's up to the first that failed.
    outcomes: Vec<Outcome>,
    inside: Vec<Outcome>,
    /// What another session read, by the digest query's position.
    outside: Vec<(usize, Outcome)>,
    /// The digest queries that show what the modifications changed, for reading again after the rollback.
    changed: Vec<usize>,
}

pub struct Checker<'a> {
    pub slots: &'a mut [Slot],
    pub reference: Option<usize>,
    pub schema: &'a Schema,
}

impl Checker<'_> {
    /// Runs a case on one engine. Reading the whole graph back takes a query per type, so other sessions and the
    /// graph after the rollback are mostly read only where the modifications should have changed something.
    fn run(&mut self, index: usize, generated: &Generated, focus: Focus) -> Result<Judged> {
        let schema = self.schema;
        let slot = &mut self.slots[index];
        if !generated.mutation {
            let text = slot.text(&generated.query);
            return Ok(Judged { outcomes: vec![slot.engine.read(&text)?], inside: vec![], outside: vec![], changed: vec![] });
        }
        let steps: Vec<String> = generated.all().map(|query| slot.text(query)).collect();
        let digests: Vec<String> = digest_queries(schema).iter().map(|query| slot.text(query)).collect();
        let mut changed: Vec<usize> = (0..digests.len()).collect();
        if focus.is_none()
            && slot.rng.chance(0.8)
            && let Some(graph) = &schema.graph
            && let Some(before) = expected_digests(graph, schema)
            && let Some(after) = slot.left_by(generated, graph).and_then(|graph| expected_digests(&graph, schema))
        {
            changed.retain(|digest| before[*digest] != after[*digest]);
        }
        let inside: Vec<String> = match focus {
            Some(REJECTION | "isolation" | "rollback") => vec![],
            _ => digests.iter().cloned().chain(edge_counts(schema).iter().map(|query| slot.text(query))).collect(),
        };
        let outside: Vec<String> = match focus {
            None | Some("isolation") if slot.metamorphic => changed.iter().map(|digest| digests[*digest].clone()).collect(),
            _ => vec![],
        };
        let trial = slot.engine.rolled_back(&steps, &inside, &outside)?;
        Ok(Judged { outcomes: trial.steps, inside: trial.inside, outside: changed.iter().copied().zip(trial.outside).collect(), changed })
    }

    fn sent(&self, index: usize, generated: &Generated) -> String {
        generated.all().map(|query| self.slots[index].text(query)).collect::<Vec<_>>().join(";\n")
    }

    /// Judges a case on each target engine against the reference.
    pub fn check(&mut self, id: usize, phase: &str, generated: &Generated, targets: &[usize]) -> Result<CaseResult> {
        self.check_for(id, phase, generated, targets, None)
    }

    fn check_for(&mut self, id: usize, phase: &str, generated: &Generated, targets: &[usize], focus: Focus) -> Result<CaseResult> {
        let schema = self.schema;
        let mut result = CaseResult {
            id,
            phase: phase.to_string(),
            tags: generated.tags.clone(),
            mutation: generated.mutation,
            gql: generated.all().map(render::gql).collect::<Vec<_>>().join(";\n"),
            queries: BTreeMap::new(),
            verdicts: BTreeMap::new(),
            reduced: BTreeMap::new(),
            rows: None,
            bindings: None,
            verified: BTreeSet::new(),
        };
        // The right answer under each match mode, computed once.
        let mut truths: BTreeMap<bool, Result<Answer, Stop>> = BTreeMap::new();
        if let (Some(graph), false) = (&schema.graph, generated.mutation) {
            for mode in targets.iter().chain(&self.reference).map(|index| self.slots[*index].different_edges) {
                truths.entry(mode).or_insert_with(|| graph.answer(&generated.query, mode));
            }
            if let (Query::Linear(linear), None) = (&generated.query, focus)
                && !linear.clauses.is_empty()
            {
                result.bindings = graph.count(&linear.clauses, truths.keys().next_back().copied().unwrap_or(true));
            }
        }
        let truth = |mode: bool| truths.get(&mode).map(|truth| truth.as_ref().map_err(|stop| *stop)).unwrap_or(Err(Stop::Unmodelled));

        if focus != Some(REJECTION)
            && !generated.thorough
            && targets.iter().all(|target| self.slots[*target].deadline.is_some() && truth(self.slots[*target].different_edges).err() == Some(Stop::TooMuch))
        {
            for &target in targets {
                result.verdicts.insert(self.slots[target].name.clone(), Verdict::Skipped("more matches than a run on a budget has time for".to_string()));
            }
            return Ok(result);
        }

        // An oracle that failed on one engine alone fails again without the reference.
        let reference = match self.reference {
            Some(index)
                if (focus.is_none_or(|focus| focus == REJECTION || focus == DIFFERENCE) || targets.contains(&index))
                    && self.slots[index].profile.missing(&generated.tags).is_empty()
                    && (!generated.mutation || self.slots[index].engine.transactional()) =>
            {
                result.queries.insert(self.slots[index].name.clone(), self.sent(index, generated));
                let judged = self.run(index, generated, focus)?;
                if let Some(Outcome::Transport(message)) = judged.outcomes.first() {
                    for &target in targets {
                        result.verdicts.insert(self.slots[target].name.clone(), Verdict::Skipped(format!("reference unreachable: {message}")));
                    }
                    return Ok(result);
                }
                let slot = &mut self.slots[index];
                let answered = judged.outcomes.iter().all(|outcome| matches!(outcome, Outcome::Rows { .. } | Outcome::Done));
                if answered {
                    let rows = judged.outcomes.first().and_then(Outcome::rows).cloned().unwrap_or_default();
                    if !generated.mutation {
                        result.rows = Some(rows.len());
                        if result.bindings.is_none()
                            && focus.is_none()
                            && let Query::Linear(linear) = &generated.query
                            && !linear.clauses.is_empty()
                        {
                            let count = slot.text(&counted(&linear.clauses));
                            result.bindings =
                                slot.engine.read(&count)?.rows().and_then(|rows| rows.first()?.first()?.as_int()).and_then(|count| u64::try_from(count).ok());
                        }
                    }
                    // The reference checks itself too, unless it is the engine being judged.
                    if focus.is_none() && slot.metamorphic && !targets.contains(&index) {
                        let truth = truth(slot.different_edges);
                        if truth.is_ok_and(|answer| same_rows(&answer.rows, &rows, false)) {
                            result.verified.insert(slot.name.clone());
                        }
                        let verdict = if generated.mutation {
                            slot.writes(generated, &judged, schema, None)?
                        } else {
                            slot.metamorphic(generated, &rows, schema, truth, None)
                        };
                        result.verdicts.insert(slot.name.clone(), verdict.unwrap_or(Verdict::SelfChecked));
                    }
                }
                Some(judged)
            }
            _ => None,
        };
        for &target in targets {
            let slot = &self.slots[target];
            let missing = slot.profile.missing(&generated.tags);
            let name = slot.name.clone();
            if !missing.is_empty() {
                result.verdicts.insert(name, Verdict::Unsupported(missing.into_iter().map(String::from).collect()));
                continue;
            }
            if generated.mutation && !slot.engine.transactional() {
                result.verdicts.insert(name, Verdict::Skipped("the connector cannot roll data modification back".to_string()));
                continue;
            }
            result.queries.insert(name.clone(), self.sent(target, generated));
            let judged = self.run(target, generated, focus)?;
            let mode = slot_mode(self.slots, target);
            if !generated.mutation
                && let (Ok(answer), Some(rows)) = (truth(mode), judged.outcomes.first().and_then(Outcome::rows))
                && same_rows(&answer.rows, rows, answer.ordered)
            {
                result.verified.insert(name.clone());
            }
            let reference_truth = self.reference.map(|index| truth(slot_mode(self.slots, index))).unwrap_or(Err(Stop::Unmodelled));
            let verdict = self.judge(target, generated, &judged, reference.as_ref(), truth(mode), reference_truth, focus)?;
            result.verdicts.insert(name, verdict);
        }
        Ok(result)
    }

    /// Judges a case on one target for reduction, looking only for the failure being reduced.
    pub fn check_one(&mut self, target: usize, generated: &Generated, failure: &Verdict) -> Result<Verdict> {
        let focus = match failure {
            Verdict::Metamorphic { oracle, .. } => Some(oracle.as_str()),
            // A modification that ran, and a graph that cannot be read after it.
            Verdict::TargetRejects { message, .. } if message.starts_with("digest:") => Some(DIFFERENCE),
            Verdict::TargetRejects { .. } | Verdict::TargetOnlyError { .. } | Verdict::ReferenceRejects { .. } | Verdict::Crash(_) | Verdict::Timeout => {
                Some(REJECTION)
            }
            _ => Some(DIFFERENCE),
        };
        let result = self.check_for(0, "reduce", generated, &[target], focus)?;
        Ok(result.verdicts.get(&self.slots[target].name).cloned().unwrap_or(Verdict::Skipped("no verdict".to_string())))
    }

    #[allow(clippy::too_many_arguments)]
    fn judge(
        &mut self,
        target: usize,
        generated: &Generated,
        judged: &Judged,
        reference: Option<&Judged>,
        truth: Result<&Answer, Stop>,
        reference_truth: Result<&Answer, Stop>,
        focus: Focus,
    ) -> Result<Verdict> {
        let schema = self.schema;
        for outcome in &judged.outcomes {
            match outcome {
                Outcome::Crash(detail) => return Ok(Verdict::Crash(detail.clone())),
                Outcome::Timeout if truth.err() == Some(Stop::TooMuch) => {
                    return Ok(Verdict::Skipped("timed out, on more matches than are fair to ask for".to_string()));
                }
                Outcome::Timeout => return Ok(Verdict::Timeout),
                Outcome::Transport(message) => return Ok(Verdict::Skipped(format!("unreachable: {message}"))),
                _ => {}
            }
        }
        let rows = judged.outcomes.first().and_then(Outcome::rows).cloned();
        let error = first_error(&judged.outcomes).map(String::from);
        // What the engine makes of its own answer, once nothing contradicts it from outside.
        let alone = |slot: &mut Slot, otherwise: Verdict| -> Result<Verdict> {
            let found = match &rows {
                _ if generated.mutation => slot.writes(generated, judged, schema, focus)?,
                Some(rows) => slot.metamorphic(generated, rows, schema, truth, focus),
                None => None,
            };
            Ok(found.unwrap_or(otherwise))
        };
        let Some(reference) = reference else {
            return match error {
                Some(message) => Ok(Verdict::TargetOnlyError { kind: classify(&message), message }),
                None => alone(&mut self.slots[target], Verdict::TargetOnlyOk),
            };
        };
        match (error, first_error(&reference.outcomes).map(String::from)) {
            (Some(target), Some(reference)) => return Ok(Verdict::BothReject { target, reference }),
            (Some(message), None) => return Ok(Verdict::TargetRejects { kind: classify(&message), message }),
            (None, Some(message)) => {
                // The engine's answer still has its data to agree with.
                return Ok(match alone(&mut self.slots[target], Verdict::ReferenceRejects { message })? {
                    found if found.is_bug() => found,
                    otherwise => otherwise,
                });
            }
            (None, None) => {}
        }
        if generated.mutation {
            let mismatch = judged.inside.iter().zip(&reference.inside).find_map(|pair| match pair {
                (Outcome::Error(message), _) => Some(Verdict::TargetRejects { kind: classify(message), message: format!("digest: {message}") }),
                (Outcome::Rows { rows: left, .. }, Outcome::Rows { rows: right, .. }) if !same_rows(left, right, false) => Some(Verdict::Mismatch {
                    target: shown(left, false),
                    reference: shown(right, false),
                    target_rows: left.len(),
                    reference_rows: right.len(),
                    cause: None,
                }),
                _ => None,
            });
            return match alone(&mut self.slots[target], Verdict::Agree)? {
                // The fixture says which engine is wrong, and needs no other engine to show it.
                Verdict::Agree => Ok(mismatch.unwrap_or(Verdict::Agree)),
                found => Ok(found),
            };
        }
        let (Some(left), Some(right)) = (&rows, reference.outcomes.first().and_then(Outcome::rows)) else {
            return alone(&mut self.slots[target], Verdict::Agree);
        };
        let is_ordered = ordered(&generated.query);
        if same_rows(left, right, is_ordered) {
            return alone(&mut self.slots[target], Verdict::Agree);
        }
        if truth.err() == Some(Stop::Ambiguous) || reference_truth.err() == Some(Stop::Ambiguous) {
            return Ok(Verdict::Ambiguous);
        }
        let (target_rows, reference_rows) = (left.len(), right.len());
        let right_answer = |truth: Result<&Answer, Stop>, rows: &[Row]| truth.ok().map(|answer| same_rows(&answer.rows, rows, is_ordered && answer.ordered));
        let (target_right, reference_right) = (right_answer(truth, left), right_answer(reference_truth, right));
        match (target_right, reference_right) {
            // Both right by their own rules: whether one MATCH may use an edge twice.
            (Some(true), Some(true)) => return alone(&mut self.slots[target], Verdict::MatchMode { target_rows, reference_rows }),
            (Some(true), Some(false)) => return alone(&mut self.slots[target], Verdict::ReferenceWrong { target_rows, reference_rows }),
            _ => {}
        }
        // Neo4j never repeats a relationship within one MATCH; engines that do differ from it wherever a pattern
        // can reuse an edge. Where the fixture cannot tell, the reference can.
        if target_right.is_none()
            && let (Some(index), Some(variant)) = (self.reference, repeatable(&generated.query))
        {
            let text = self.slots[index].text(&variant);
            if let Some(again) = self.slots[index].engine.read(&text)?.rows()
                && same_rows(again, left, is_ordered)
            {
                return Ok(Verdict::MatchMode { target_rows, reference_rows });
            }
        }
        let known = schema
            .graph
            .as_ref()
            .filter(|_| target_right == Some(false))
            .and_then(|graph| self.slots[target].known_reading(&[(&generated.query, left)], graph));
        let cause = known.or(if target_right == Some(false) { Some("not_the_fixtures_answer") } else { None });
        Ok(Verdict::Mismatch {
            target: shown(left, is_ordered),
            reference: shown(right, is_ordered),
            target_rows,
            reference_rows,
            cause: cause.map(String::from),
        })
    }
}

/// The rows with their columns in every other order, while there are few enough columns to try.
fn reordered(rows: &[Row]) -> Vec<Vec<Row>> {
    fn orders(columns: usize) -> Vec<Vec<usize>> {
        let Some(last) = columns.checked_sub(1) else { return vec![vec![]] };
        let place = |order: Vec<usize>| {
            (0..columns).map(move |at| {
                let mut order = order.clone();
                order.insert(at, last);
                order
            })
        };
        orders(last).into_iter().flat_map(place).collect()
    }
    let width = rows.first().map_or(0, Vec::len);
    if !(2..=5).contains(&width) || rows.len() > 1000 {
        return vec![];
    }
    let other = orders(width).into_iter().filter(|order| !order.is_sorted());
    other.map(|order| rows.iter().map(|row| order.iter().map(|column| row[*column].clone()).collect()).collect()).collect()
}

fn slot_mode(slots: &[Slot], index: usize) -> bool {
    slots[index].different_edges
}
