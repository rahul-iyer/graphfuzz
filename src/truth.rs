//! The right answer, computed from the fixture graph itself. graphfuzz writes the data and it is small, so
//! brute force answers a query without any engine: this is the reference for GQL features no other engine
//! implements, and it catches bugs that every engine shares.
//!
//! It evaluates whole read queries (patterns with every edge direction, quantifiers, path modes and path
//! searches; OPTIONAL MATCH, LET, FOR, FILTER, paging, CALL, NEXT; EXISTS; aggregates with GROUP BY, DISTINCT,
//! ORDER BY and paging; set operations) and applies data modification, giving the graph it should leave.
//! Expressions follow three-valued logic.
//!
//! It never guesses. What it does not model stops it with `Unmodelled`, and a query with several right answers
//! (an ANY path that is then read, a LIMIT that cuts between tied rows, a SET that depends on row order) stops
//! it with `Ambiguous`: engines may differ on such a query without either being wrong.
//!
//! Rows are distinct assignments of every element of a pattern, named or not. An any-direction edge pattern
//! over a self-loop is one binding, as the path it matches is the same either way.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::ast::*;
use crate::generate::contains_aggregate;
use crate::schema::{Fixture, Schema};
use crate::value::{Row, Val, canonical_temporal};

/// More rows than this, or more partial matches explored, and the query is not evaluated.
const LIMIT: usize = 200_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// Something this does not model, or an evaluation error an engine should raise.
    Unmodelled,
    /// More than one answer is right.
    Ambiguous,
    /// So many matches that an engine may fairly run out of time as well.
    TooMuch,
}

use Stop::{Ambiguous, TooMuch, Unmodelled};

type Res<T> = Result<T, Stop>;

#[derive(Clone, Debug, PartialEq)]
struct Element {
    /// A node's labels, or an edge's one.
    labels: Vec<String>,
    props: BTreeMap<String, Lit>,
    alive: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Edge {
    element: Element,
    source: usize,
    target: usize,
    undirected: bool,
}

/// The fixture as a graph: nodes, edges, and the edges at each node.
#[derive(Clone, Debug)]
pub struct Graph {
    nodes: Vec<Element>,
    edges: Vec<Edge>,
    /// The edges that touch each node, a self-loop once.
    touching: Vec<Vec<usize>>,
    /// The label sets a node may have; an INSERT of another is not modelled.
    node_types: Vec<BTreeSet<String>>,
}

/// What a language leaves open about matching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Semantics {
    /// Whether a MATCH that names no match mode uses no edge twice (Cypher) or may (GQL).
    pub different_edges: bool,
    /// Whether an any-direction edge pattern matches a self-loop once for each direction. Neither language does
    /// that, but some engines do; it names their difference.
    pub loops_twice: bool,
    /// Whether a path uses no edge twice while two paths of one MATCH may share edges. Neither language's rule, but
    /// some engine's.
    pub trails: bool,
    /// Whether an edge pattern whose variable the query never uses matches once however many parallel edges fit, as
    /// FalkorDB documents of itself.
    pub parallel_once: bool,
    /// Whether an aggregation beside constants alone has one group even over no rows, as one with no other columns
    /// does. Cypher makes a constant a grouping key like any column.
    pub constants_are_no_keys: bool,
    /// Whether a collected list keeps NULLs and is NULL over no rows, as SQL's ARRAY_AGG, which some dialects collect
    /// with.
    pub sql_arrays: bool,
}

impl From<bool> for Semantics {
    fn from(different_edges: bool) -> Semantics {
        Semantics { different_edges, loops_twice: false, trails: false, parallel_once: false, constants_are_no_keys: false, sql_arrays: false }
    }
}

/// A query's right answer.
#[derive(Debug, Clone)]
pub struct Answer {
    pub rows: Vec<Row>,
    /// Whether the order of the rows is part of the answer.
    pub ordered: bool,
}

impl Graph {
    /// None if an edge names a node the fixture does not have.
    pub fn new(fixture: &Fixture, schema: &Schema) -> Option<Graph> {
        let props = |props: &[(&'static str, Lit)]| -> BTreeMap<String, Lit> {
            props.iter().filter(|(_, value)| !matches!(value, Lit::Null)).map(|(name, value)| (name.to_string(), value.clone())).collect()
        };
        let types: BTreeMap<&str, Vec<String>> =
            schema.nodes.iter().map(|node| (node.label, std::iter::once(node.label).chain(node.extra.iter().copied()).map(String::from).collect())).collect();
        let mut index = BTreeMap::new();
        let mut nodes = Vec::new();
        for node in &fixture.nodes {
            index.insert((node.label, node.id()), nodes.len());
            nodes.push(Element { labels: types.get(node.label)?.clone(), props: props(&node.props), alive: true });
        }
        let node_types = types.into_values().map(|labels| labels.into_iter().collect()).collect();
        let mut graph = Graph { touching: vec![Vec::new(); nodes.len()], nodes, edges: Vec::new(), node_types };
        for edge in &fixture.edges {
            let element = Element { labels: vec![edge.label.to_string()], props: props(&edge.props), alive: true };
            graph.add_edge(Edge { element, source: *index.get(&edge.source)?, target: *index.get(&edge.target)?, undirected: edge.undirected });
        }
        Some(graph)
    }

    fn add_edge(&mut self, edge: Edge) -> usize {
        let index = self.edges.len();
        self.touching[edge.source].push(index);
        if edge.source != edge.target {
            self.touching[edge.target].push(index);
        }
        self.edges.push(edge);
        index
    }

    /// The query's right answer under an engine's match mode.
    pub fn answer(&self, query: &Query, semantics: impl Into<Semantics>) -> Res<Answer> {
        let semantics = semantics.into();
        let mut eval = Eval::new(self, semantics);
        if semantics.parallel_once {
            let text = format!("{query:?}");
            let mut seen = BTreeSet::new();
            let words = text.split(|c: char| !c.is_alphanumeric() && c != '_');
            eval.used_names = Some(words.filter(|word| !seen.insert(*word)).map(String::from).collect());
        }
        let table = eval.query(query, vec![Env::new()])?;
        let rows = table.rows.iter().map(|row| row.iter().map(|value| eval.output(value)).collect()).collect::<Res<Vec<Row>>>()?;
        Ok(Answer { rows, ordered: table.ordered })
    }

    /// How many rows the clauses produce, before any RETURN; None if that is not known.
    pub fn count(&self, clauses: &[Clause], semantics: impl Into<Semantics>) -> Option<u64> {
        let mut eval = Eval::new(self, semantics.into());
        eval.clauses(clauses, vec![Env::new()]).ok().map(|rows| rows.len() as u64)
    }

    /// The graph a data modification leaves.
    pub fn apply(&self, query: &Query, semantics: impl Into<Semantics>) -> Res<Graph> {
        let mut eval = Eval::new(self, semantics.into());
        eval.query(query, vec![Env::new()])?;
        Ok(eval.graph.into_owned())
    }
}

#[derive(Clone, Debug)]
enum V {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// A number engines may compute with different rounding: decimal arithmetic, sums of doubles, functions.
    /// Compared only where the rounding cannot matter.
    Inexact(f64),
    /// An exact number, as its double.
    Decimal(f64),
    Str(String),
    /// A temporal value of one kind, by its ISO text, which orders as the value does: dates, local datetimes,
    /// and zoned datetimes (all in UTC).
    Temporal(u8, String),
    Node(usize),
    Edge(usize),
    /// A path by its edges.
    Path(Vec<usize>),
    List(Vec<V>),
    Id(usize),
    /// One of several paths of this length, which an engine may choose among.
    SomePath(usize),
    /// One of several values an engine may choose among.
    Some,
}

fn literal(lit: &Lit) -> Res<V> {
    Ok(match lit {
        Lit::Int(value) => V::Int(*value),
        Lit::Float(value) => V::Float(*value),
        Lit::Str(value) => V::Str(value.clone()),
        Lit::Bool(value) => V::Bool(*value),
        Lit::Null => V::Null,
        Lit::Date(text) => V::Temporal(0, canonical_temporal(text).ok_or(Unmodelled)?),
        Lit::LocalDateTime(text) => V::Temporal(1, canonical_temporal(text).ok_or(Unmodelled)?),
        Lit::ZonedDateTime(text) => V::Temporal(2, canonical_temporal(text).ok_or(Unmodelled)?),
        Lit::Decimal(text) => V::Decimal(text.parse().map_err(|_| Unmodelled)?),
        Lit::Duration(_) => return Err(Unmodelled),
    })
}

type Env = BTreeMap<String, V>;

struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<V>>,
    ordered: bool,
}

/// A number as a double, and whether its rounding is an engine's own business.
fn number(value: &V) -> Option<(f64, bool)> {
    match value {
        V::Int(value) => Some((*value as f64, false)),
        V::Float(value) | V::Decimal(value) => Some((*value, false)),
        V::Inexact(value) => Some((*value, true)),
        _ => None,
    }
}

/// How two values compare; None if either is NULL.
fn compare(left: &V, right: &V) -> Res<Option<Ordering>> {
    Ok(match (left, right) {
        (V::Null, _) | (_, V::Null) => None,
        (V::Some | V::SomePath(_), _) | (_, V::Some | V::SomePath(_)) => return Err(Ambiguous),
        (V::Int(a), V::Int(b)) => Some(a.cmp(b)),
        (V::Str(a), V::Str(b)) => Some(a.cmp(b)),
        (V::Bool(a), V::Bool(b)) => Some(a.cmp(b)),
        (V::Temporal(a, x), V::Temporal(b, y)) if a == b => Some(x.cmp(y)),
        _ => {
            let (Some((a, a_loose)), Some((b, b_loose))) = (number(left), number(right)) else { return Err(Unmodelled) };
            // Engines disagree on whether NaN equals itself and where it sorts, and the standard does not say.
            if a.is_nan() || b.is_nan() {
                return Err(Unmodelled);
            }
            // A DECIMAL against a double is compared exactly by some engines and as doubles by others.
            let mixed = matches!(left, V::Decimal(_)) != matches!(right, V::Decimal(_)) && !matches!((left, right), (V::Int(_), _) | (_, V::Int(_)));
            // An integer beyond 2^53 has no double of its own.
            let large = |value: &V| matches!(value, V::Int(value) if value.unsigned_abs() > 1 << 53);
            let near = (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0);
            if near && (a_loose || b_loose || mixed || large(left) || large(right)) {
                return Err(Unmodelled);
            }
            a.partial_cmp(&b)
        }
    })
}

/// The order of ORDER BY: as `compare`, with NULL after everything, as graphfuzz writes its queries.
fn sort_order(left: &V, right: &V) -> Res<Ordering> {
    Ok(match (left, right) {
        (V::Null, V::Null) => Ordering::Equal,
        (V::Null, _) => Ordering::Greater,
        (_, V::Null) => Ordering::Less,
        // Computed the same way from the same rows, so equal inputs give equal results.
        (V::Inexact(a), V::Inexact(b)) if a == b => Ordering::Equal,
        _ => compare(left, right)?.ok_or(Unmodelled)?,
    })
}

/// A text equal for values that DISTINCT and GROUP BY treat as one.
fn key(value: &V) -> Res<String> {
    Ok(match value {
        V::Null => "null".to_string(),
        V::Bool(value) => value.to_string(),
        V::Int(value) => format!("#{value}"),
        V::Float(value) | V::Decimal(value) | V::Inexact(value) => {
            if value.is_nan() {
                return Err(Unmodelled);
            }
            if value.fract() == 0.0 && value.abs() < 9e15 { format!("#{}", *value as i64) } else { format!("#{value:?}") }
        }
        V::Str(text) => format!("{text:?}"),
        V::Temporal(_, text) => format!("t{text}"),
        V::Node(index) => format!("n{index}"),
        V::Edge(index) => format!("e{index}"),
        V::Path(edges) => format!("p{edges:?}"),
        V::Id(index) => format!("i{index}"),
        V::List(items) => format!("[{}]", items.iter().map(key).collect::<Res<Vec<_>>>()?.join(",")),
        V::Some | V::SomePath(_) => return Err(Ambiguous),
    })
}

fn row_key<'v>(row: impl IntoIterator<Item = &'v V>) -> Res<String> {
    Ok(row.into_iter().map(key).collect::<Res<Vec<_>>>()?.join("\u{1}"))
}

fn truth(value: &V) -> Res<Option<bool>> {
    match value {
        V::Bool(value) => Ok(Some(*value)),
        V::Null => Ok(None),
        V::Some => Err(Ambiguous),
        _ => Err(Unmodelled),
    }
}

fn boolean(value: Option<bool>) -> V {
    value.map(V::Bool).unwrap_or(V::Null)
}

fn label_matches(label: &LabelExpr, actual: &[String]) -> bool {
    match label {
        LabelExpr::Name(name) => actual.contains(name),
        LabelExpr::And(left, right) => label_matches(left, actual) && label_matches(right, actual),
        LabelExpr::Or(left, right) => label_matches(left, actual) || label_matches(right, actual),
        LabelExpr::Not(inner) => !label_matches(inner, actual),
        LabelExpr::Wildcard => !actual.is_empty(),
    }
}

/// The labels an INSERT gives a node or an edge.
fn inserted_labels(label: &LabelExpr) -> Res<Vec<String>> {
    match label {
        LabelExpr::Name(name) => Ok(vec![name.clone()]),
        LabelExpr::And(left, right) => {
            let mut labels = inserted_labels(left)?;
            labels.extend(inserted_labels(right)?);
            Ok(labels)
        }
        _ => Err(Unmodelled),
    }
}

/// Sorted rows cut to a page, unless rows that tie across a cut differ: then any of them may be on the page.
fn page<T>(rows: Vec<(Vec<V>, String, T)>, order: &[OrderItem], offset: Option<u32>, limit: Option<u32>) -> Res<Vec<T>> {
    let mut failed = None;
    let mut rows = rows;
    let by_keys = |left: &[V], right: &[V]| -> Res<Ordering> {
        for (item, (a, b)) in order.iter().zip(left.iter().zip(right)) {
            let mut result = sort_order(a, b)?;
            if let (Some(first), true) = (item.nulls, matches!(a, V::Null) != matches!(b, V::Null)) {
                result = if matches!(a, V::Null) == first { Ordering::Less } else { Ordering::Greater };
            } else if item.desc {
                result = result.reverse();
            }
            if result.is_ne() {
                return Ok(result);
            }
        }
        Ok(Ordering::Equal)
    };
    rows.sort_by(|left, right| {
        by_keys(&left.0, &right.0).unwrap_or_else(|stop| {
            failed = Some(stop);
            Ordering::Equal
        })
    });
    if let Some(stop) = failed {
        return Err(stop);
    }
    let start = (offset.unwrap_or(0) as usize).min(rows.len());
    let end = limit.map(|limit| (start + limit as usize).min(rows.len())).unwrap_or(rows.len());
    for cut in [start, end] {
        if cut == 0 || cut == rows.len() || start == end {
            continue;
        }
        let tied = |index: usize| by_keys(&rows[index].0, &rows[cut].0).is_ok_and(Ordering::is_eq);
        let class: Vec<usize> = (0..rows.len()).filter(|index| tied(*index)).collect();
        if class.contains(&(cut - 1)) && class.iter().any(|index| rows[*index].1 != rows[cut].1) {
            return Err(Ambiguous);
        }
    }
    Ok(rows.into_iter().skip(start).take(end - start).map(|(_, _, row)| row).collect())
}

struct Eval<'g> {
    /// Copied only when a clause modifies it.
    graph: Cow<'g, Graph>,
    different_edges: bool,
    loops_twice: bool,
    trails: bool,
    constants_are_no_keys: bool,
    sql_arrays: bool,
    /// With `parallel_once`, the names the query uses more than once.
    used_names: Option<BTreeSet<String>>,
    work: usize,
    /// The variables of the patterns being matched, some not bound yet.
    matching: Vec<String>,
}

/// A partial match of one path: the bindings so far, the edges the MATCH has used, the path's elements, and
/// where in the pattern it stands: the hop, and how many edges of that hop it has taken.
#[derive(Clone)]
struct State {
    env: Env,
    used: Vec<usize>,
    nodes: Vec<usize>,
    edges: Vec<usize>,
    hop: usize,
    taken: u32,
    /// The edges of the current hop, for a quantified edge's variable.
    group: Vec<usize>,
}

impl<'g> Eval<'g> {
    fn new(graph: &'g Graph, semantics: Semantics) -> Eval<'g> {
        Eval {
            graph: Cow::Borrowed(graph),
            different_edges: semantics.different_edges,
            loops_twice: semantics.loops_twice,
            trails: semantics.trails,
            constants_are_no_keys: semantics.constants_are_no_keys,
            sql_arrays: semantics.sql_arrays,
            used_names: None,
            work: 0,
            matching: Vec::new(),
        }
    }

    fn tick(&mut self, amount: usize) -> Res<()> {
        self.work += amount;
        if self.work > LIMIT { Err(TooMuch) } else { Ok(()) }
    }

    fn element(&self, value: &V) -> Res<&Element> {
        let element = match value {
            V::Node(index) => &self.graph.nodes[*index],
            V::Edge(index) => &self.graph.edges[*index].element,
            V::Some => return Err(Ambiguous),
            _ => return Err(Unmodelled),
        };
        // Reading what was deleted: engines differ.
        if element.alive { Ok(element) } else { Err(Unmodelled) }
    }

    /// A value as engines return it.
    fn output(&self, value: &V) -> Res<Val> {
        let props = |element: &Element| -> Res<Vec<(String, Val)>> {
            element.props.iter().map(|(name, value)| Ok((name.clone(), self.output(&literal(value)?)?))).collect()
        };
        Ok(match value {
            V::Null => Val::Null,
            V::Bool(value) => Val::Bool(*value),
            V::Int(value) => Val::int(*value as i128),
            V::Float(value) | V::Decimal(value) | V::Inexact(value) => Val::Num(*value),
            V::Str(text) | V::Temporal(_, text) => Val::Str(text.clone()),
            V::Node(_) => {
                let element = self.element(value)?;
                Val::node(element.labels.clone(), props(element)?)
            }
            V::Edge(_) => {
                let element = self.element(value)?;
                Val::relationship(&element.labels[0], props(element)?)
            }
            V::Path(edges) => Val::path(edges.iter().map(|edge| self.output(&V::Edge(*edge))).collect::<Res<_>>()?),
            V::List(items) => Val::List(items.iter().map(|item| self.output(item)).collect::<Res<_>>()?),
            V::Id(_) => return Err(Unmodelled),
            V::Some | V::SomePath(_) => return Err(Ambiguous),
        })
    }

    // ---------------------------------------------------------------- expressions

    fn eval(&mut self, expr: &Expr, env: &Env) -> Res<V> {
        Ok(match expr {
            Expr::Lit(lit) => literal(lit)?,
            Expr::Var(name) => env.get(name).cloned().ok_or(Unmodelled)?,
            Expr::Prop(var, prop) => match env.get(var).ok_or(Unmodelled)? {
                V::Null => V::Null,
                other => self.element(other)?.props.get(prop).map(literal).transpose()?.unwrap_or(V::Null),
            },
            Expr::Bin(op, left, right) => {
                let (a, b) = (self.eval(left, env)?, self.eval(right, env)?);
                self.binary(*op, a, b)?
            }
            Expr::Not(inner) => boolean(truth(&self.eval(inner, env)?)?.map(|value| !value)),
            Expr::Neg(inner) => match self.eval(inner, env)? {
                V::Null => V::Null,
                V::Int(value) => V::Int(value.checked_neg().ok_or(Unmodelled)?),
                V::Float(value) => V::Float(-value),
                V::Decimal(value) => V::Decimal(-value),
                V::Inexact(value) => V::Inexact(-value),
                _ => return Err(Unmodelled),
            },
            Expr::IsNull(inner, negated) => match self.eval(inner, env)? {
                V::Some => return Err(Ambiguous),
                value => V::Bool(matches!(value, V::Null) != *negated),
            },
            Expr::Func(name, args) => {
                let args = args.iter().map(|arg| self.eval(arg, env)).collect::<Res<Vec<V>>>()?;
                self.function(name, args)?
            }
            Expr::Case(arms, otherwise) => {
                for (when, then) in arms {
                    if truth(&self.eval(when, env)?)? == Some(true) {
                        return self.eval(then, env);
                    }
                }
                match otherwise {
                    Some(otherwise) => self.eval(otherwise, env)?,
                    None => V::Null,
                }
            }
            Expr::SimpleCase(operand, arms, otherwise) => {
                let operand = self.eval(operand, env)?;
                for (when, then) in arms {
                    let when = self.eval(when, env)?;
                    if compare(&operand, &when)? == Some(Ordering::Equal) {
                        return self.eval(then, env);
                    }
                }
                match otherwise {
                    Some(otherwise) => self.eval(otherwise, env)?,
                    None => V::Null,
                }
            }
            Expr::List(items) => V::List(items.iter().map(|item| self.eval(item, env)).collect::<Res<_>>()?),
            Expr::Cast(inner, ty) if ty == "STRING" => match self.eval(inner, env)? {
                V::Null => V::Null,
                V::Int(value) => V::Str(value.to_string()),
                V::Str(text) => V::Str(text),
                _ => return Err(Unmodelled),
            },
            Expr::Labeled(var, label, negated) => match env.get(var).ok_or(Unmodelled)? {
                V::Null => V::Null,
                other => V::Bool(label_matches(label, &self.element(other)?.labels) != *negated),
            },
            Expr::Typed(inner, ty, negated) => {
                let value = self.eval(inner, env)?;
                let fits = match (&value, ty.as_str()) {
                    // NULL belongs to every nullable type.
                    (V::Null, _) => true,
                    (V::Decimal(_) | V::Some | V::SomePath(_), _) => return Err(Unmodelled),
                    (value, "INTEGER" | "INT" | "INT64") => matches!(value, V::Int(_)),
                    (value, "FLOAT" | "FLOAT64" | "DOUBLE") => matches!(value, V::Float(_) | V::Inexact(_)),
                    (value, "STRING") => matches!(value, V::Str(_)),
                    (value, "BOOL" | "BOOLEAN") => matches!(value, V::Bool(_)),
                    (value, "DATE") => matches!(value, V::Temporal(0, _)),
                    _ => return Err(Unmodelled),
                };
                V::Bool(fits != *negated)
            }
            Expr::Normalized(inner, negated) => match self.eval(inner, env)? {
                V::Null => V::Null,
                // ASCII text is its own normal form.
                V::Str(text) if text.is_ascii() => V::Bool(!negated),
                _ => return Err(Unmodelled),
            },
            Expr::Directed(var, negated) => match env.get(var).ok_or(Unmodelled)? {
                V::Null => V::Null,
                V::Edge(index) => V::Bool(self.graph.edges[*index].undirected == *negated),
                _ => return Err(Unmodelled),
            },
            Expr::SourceOf(node, edge, negated) | Expr::DestinationOf(node, edge, negated) => match (env.get(node), env.get(edge)) {
                (Some(V::Null), _) | (_, Some(V::Null)) => V::Null,
                (Some(V::Node(node)), Some(V::Edge(edge))) => {
                    let edge = &self.graph.edges[*edge];
                    let end = if matches!(expr, Expr::SourceOf(..)) { edge.source } else { edge.target };
                    V::Bool((!edge.undirected && end == *node) != *negated)
                }
                _ => return Err(Unmodelled),
            },
            Expr::AllDifferent(vars) | Expr::Same(vars) => {
                let mut elements = Vec::new();
                for var in vars {
                    match env.get(var).ok_or(Unmodelled)? {
                        V::Null => return Err(Unmodelled),
                        value => elements.push(key(value)?),
                    }
                }
                let distinct = elements.iter().collect::<BTreeSet<_>>().len();
                V::Bool(if matches!(expr, Expr::Same(_)) { distinct == 1 } else { distinct == elements.len() })
            }
            Expr::PropertyExists(var, prop) => match env.get(var).ok_or(Unmodelled)? {
                V::Null => V::Null,
                other => V::Bool(self.element(other)?.props.contains_key(prop)),
            },
            Expr::Exists(body) => {
                let (paths, filter) = match body.as_ref() {
                    ExistsBody::Pattern(paths, filter) | ExistsBody::Match(paths, filter) => (paths, filter),
                };
                // About a variable the enclosing pattern has yet to bind, not one of its own.
                if Eval::new_vars(paths, env).iter().any(|var| self.matching.contains(var)) {
                    return Err(Unmodelled);
                }
                let matched = self.matches(paths, filter, None, env)?;
                V::Bool(!matched.is_empty())
            }
            Expr::Param(_) | Expr::Agg { .. } | Expr::Index(..) | Expr::Record(_) | Expr::Cast(..) => return Err(Unmodelled),
        })
    }

    fn binary(&self, op: BinOp, a: V, b: V) -> Res<V> {
        Ok(match op {
            BinOp::And | BinOp::Or | BinOp::Xor => {
                let (a, b) = (truth(&a)?, truth(&b)?);
                boolean(match op {
                    BinOp::And => match (a, b) {
                        (Some(false), _) | (_, Some(false)) => Some(false),
                        (Some(true), Some(true)) => Some(true),
                        _ => None,
                    },
                    BinOp::Or => match (a, b) {
                        (Some(true), _) | (_, Some(true)) => Some(true),
                        (Some(false), Some(false)) => Some(false),
                        _ => None,
                    },
                    _ => a.zip(b).map(|(a, b)| a != b),
                })
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let order = match (&a, &b) {
                    // Elements compare by identity, and only for equality.
                    (V::Node(x), V::Node(y)) | (V::Edge(x), V::Edge(y)) | (V::Id(x), V::Id(y)) if matches!(op, BinOp::Eq | BinOp::Ne) => Some(x.cmp(y)),
                    _ => compare(&a, &b)?,
                };
                boolean(order.map(|order| match op {
                    BinOp::Eq => order == Ordering::Equal,
                    BinOp::Ne => order != Ordering::Equal,
                    BinOp::Lt => order == Ordering::Less,
                    BinOp::Le => order != Ordering::Greater,
                    BinOp::Gt => order == Ordering::Greater,
                    _ => order != Ordering::Less,
                }))
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul => match (&a, &b) {
                (V::Null, _) | (_, V::Null) => V::Null,
                (V::Int(x), V::Int(y)) => V::Int(
                    match op {
                        BinOp::Add => x.checked_add(*y),
                        BinOp::Sub => x.checked_sub(*y),
                        _ => x.checked_mul(*y),
                    }
                    .ok_or(Unmodelled)?,
                ),
                _ => {
                    let (Some((x, x_loose)), Some((y, y_loose))) = (number(&a), number(&b)) else { return Err(Unmodelled) };
                    let result = match op {
                        BinOp::Add => x + y,
                        BinOp::Sub => x - y,
                        _ => x * y,
                    };
                    let decimal = matches!(a, V::Decimal(_)) || matches!(b, V::Decimal(_));
                    // Some engines raise an error where a double overflows.
                    if result.is_infinite() && x.is_finite() && y.is_finite() {
                        return Err(Unmodelled);
                    }
                    if x_loose || y_loose || decimal { V::Inexact(result) } else { V::Float(result) }
                }
            },
            BinOp::Concat => match (a, b) {
                (V::Null, _) | (_, V::Null) => V::Null,
                (V::Str(x), V::Str(y)) => V::Str(x + &y),
                _ => return Err(Unmodelled),
            },
            BinOp::Div => match (&a, &b) {
                (V::Null, _) | (_, V::Null) => V::Null,
                // Integer division and its rounding differ between languages.
                (V::Int(_) | V::Decimal(_), _) | (_, V::Decimal(_)) => return Err(Unmodelled),
                _ => match (number(&a), number(&b)) {
                    (Some((x, x_loose)), Some((y, y_loose))) if y != 0.0 => {
                        if x_loose || y_loose {
                            V::Inexact(x / y)
                        } else {
                            V::Float(x / y)
                        }
                    }
                    _ => return Err(Unmodelled),
                },
            },
        })
    }

    fn function(&self, name: &str, args: Vec<V>) -> Res<V> {
        if args.iter().any(|arg| matches!(arg, V::Some)) {
            return Err(Ambiguous);
        }
        match (name, args.as_slice()) {
            ("coalesce", args) => return Ok(args.iter().find(|arg| !matches!(arg, V::Null)).cloned().unwrap_or(V::Null)),
            ("nullif", [a, b]) => return Ok(if compare(a, b)? == Some(Ordering::Equal) { V::Null } else { a.clone() }),
            _ => {}
        }
        if args.iter().any(|arg| matches!(arg, V::Null)) {
            return Ok(V::Null);
        }
        // Case mapping of other scripts depends on an engine's Unicode tables.
        let ascii = |text: &String| if text.is_ascii() { Ok(()) } else { Err(Unmodelled) };
        Ok(match (name, args.as_slice()) {
            ("abs", [V::Int(value)]) => V::Int(value.checked_abs().ok_or(Unmodelled)?),
            ("abs", [V::Float(value)]) => V::Float(value.abs()),
            ("abs", [V::Decimal(value)]) => V::Decimal(value.abs()),
            ("abs", [V::Inexact(value)]) => V::Inexact(value.abs()),
            ("ceil", [V::Float(value)]) => V::Float(value.ceil()),
            ("floor", [V::Float(value)]) => V::Float(value.floor()),
            ("ceil" | "floor", [V::Inexact(value)]) if (value - value.round()).abs() > 1e-9 => {
                V::Inexact(if name == "ceil" { value.ceil() } else { value.floor() })
            }
            ("sqrt", [V::Float(value)]) if *value >= 0.0 => V::Float(value.sqrt()),
            ("sqrt" | "sin" | "cos" | "exp" | "ln" | "log10" | "power", args) => {
                let numbers: Vec<f64> = args.iter().map(|arg| number(arg).map(|(value, _)| value).ok_or(Unmodelled)).collect::<Res<_>>()?;
                let result = match (name, numbers.as_slice()) {
                    ("sqrt", [x]) => x.sqrt(),
                    ("sin", [x]) if x.abs() < 1e6 => x.sin(),
                    ("cos", [x]) if x.abs() < 1e6 => x.cos(),
                    ("exp", [x]) => x.exp(),
                    ("ln", [x]) if *x > 0.0 => x.ln(),
                    ("log10", [x]) if *x > 0.0 => x.log10(),
                    ("power", [x, y]) => x.powf(*y),
                    _ => return Err(Unmodelled),
                };
                // Out of a function's domain or range, engines raise errors or return NaN and infinities.
                if !result.is_finite() {
                    return Err(Unmodelled);
                }
                V::Inexact(result)
            }
            ("mod", [V::Int(a), V::Int(b)]) => V::Int(a.checked_rem(*b).ok_or(Unmodelled)?),
            ("upper", [V::Str(text)]) => {
                ascii(text)?;
                V::Str(text.to_ascii_uppercase())
            }
            ("lower", [V::Str(text)]) => {
                ascii(text)?;
                V::Str(text.to_ascii_lowercase())
            }
            ("trim", [V::Str(text)]) => {
                // GQL trims spaces and Cypher all white space.
                if text.chars().any(|c| c.is_whitespace() && c != ' ') {
                    return Err(Unmodelled);
                }
                V::Str(text.trim_matches(' ').to_string())
            }
            ("left", [V::Str(text), V::Int(count)]) if *count >= 0 => V::Str(text.chars().take(*count as usize).collect()),
            ("right", [V::Str(text), V::Int(count)]) if *count >= 0 => {
                let length = text.chars().count();
                V::Str(text.chars().skip(length.saturating_sub(*count as usize)).collect())
            }
            ("char_length" | "size", [V::Str(text)]) => V::Int(text.chars().count() as i64),
            ("size", [V::List(items)]) => V::Int(items.len() as i64),
            ("path_length", [V::Path(edges)]) => V::Int(edges.len() as i64),
            ("path_length", [V::SomePath(length)]) => V::Int(*length as i64),
            ("element_id", [V::Node(index)]) => V::Id(*index),
            // Counted from the other end, so no edge has a node's id.
            ("element_id", [V::Edge(index)]) => V::Id(usize::MAX - index),
            _ => return Err(Unmodelled),
        })
    }

    /// Whether a condition holds: true, not false or unknown.
    fn holds(&mut self, condition: &Expr, env: &Env) -> Res<bool> {
        Ok(truth(&self.eval(condition, env)?)? == Some(true))
    }

    // ---------------------------------------------------------------- patterns

    /// Whether an element fits its pattern's label, property map, and WHERE, with its variable bound.
    fn fits(&mut self, element: &V, label: &Option<LabelExpr>, props: &[(String, Expr)], filter: &Option<Expr>, env: &Env) -> Res<bool> {
        if let Some(label) = label
            && !label_matches(label, &self.element(element)?.labels)
        {
            return Ok(false);
        }
        for (prop, expected) in props {
            let actual = self.element(element)?.props.get(prop).map(literal).transpose()?.unwrap_or(V::Null);
            let expected = self.eval(expected, env)?;
            if compare(&actual, &expected)? != Some(Ordering::Equal) {
                return Ok(false);
            }
        }
        match filter {
            Some(filter) => self.holds(filter, env),
            None => Ok(true),
        }
    }

    /// Binds a node pattern to `node`, if it fits and agrees with what its variable is bound to.
    fn node(&mut self, pattern: &NodePat, node: usize, env: &Env) -> Res<Option<Env>> {
        let mut env = env.clone();
        if let Some(var) = &pattern.var {
            match env.get(var) {
                Some(V::Node(bound)) if *bound != node => return Ok(None),
                Some(V::Node(_)) => {}
                // Bound to NULL by an OPTIONAL MATCH: nothing matches it.
                Some(V::Null) => return Ok(None),
                Some(V::Some) => return Err(Ambiguous),
                Some(_) => return Err(Unmodelled),
                None => {
                    env.insert(var.clone(), V::Node(node));
                }
            }
        }
        Ok(if self.fits(&V::Node(node), &pattern.label, &pattern.props, &pattern.filter, &env)? { Some(env) } else { None })
    }

    /// The edges a step in this direction can take from a node, and the node each leads to.
    fn steps(&self, from: usize, dir: Dir) -> Vec<(usize, usize)> {
        let mut steps = Vec::new();
        for &index in &self.graph.touching[from] {
            let edge = &self.graph.edges[index];
            if !edge.element.alive {
                continue;
            }
            let other = if edge.source == from { edge.target } else { edge.source };
            let taken = if edge.undirected {
                matches!(dir, Dir::Undirected | Dir::Any | Dir::LeftOrUndirected | Dir::UndirectedOrRight)
            } else {
                let right = edge.source == from && matches!(dir, Dir::Right | Dir::Any | Dir::LeftOrRight | Dir::UndirectedOrRight);
                let left = edge.target == from && matches!(dir, Dir::Left | Dir::Any | Dir::LeftOrRight | Dir::LeftOrUndirected);
                right || left
            };
            // A self-loop is one step either way, not two.
            if taken {
                steps.push((index, other));
                if self.loops_twice && edge.source == edge.target && matches!(dir, Dir::Any | Dir::LeftOrRight | Dir::Undirected) {
                    steps.push((index, other));
                }
            }
        }
        steps
    }

    /// Every match of a path pattern, by walking all of its partial matches one edge at a time.
    fn path(&mut self, path: &PathPat, env: &Env, used: &[usize], alone: bool) -> Res<Vec<(Env, Vec<usize>)>> {
        let starts: Vec<usize> = match path.start.var.as_ref().and_then(|var| env.get(var)) {
            Some(V::Node(node)) => vec![*node],
            Some(V::Null) => vec![],
            Some(V::Some) => return Err(Ambiguous),
            Some(_) => return Err(Unmodelled),
            None => (0..self.graph.nodes.len()).filter(|node| self.graph.nodes[*node].alive).collect(),
        };
        let bounds: Vec<(u32, Option<u32>)> = path
            .hops
            .iter()
            .map(|(edge, _)| match edge.quant {
                None => Ok((1, Some(1))),
                Some(Quant::Fixed(count)) => Ok((count, Some(count))),
                Some(Quant::Range(low, high)) if low <= high => Ok((low, Some(high))),
                Some(Quant::Range(..)) => Err(Unmodelled),
                Some(Quant::Plus) => Ok((1, None)),
                Some(Quant::Star) => Ok((0, None)),
            })
            .collect::<Res<_>>()?;
        for (edge, _) in &path.hops {
            if edge.var.as_ref().is_some_and(|var| env.contains_key(var)) {
                // An edge variable bound twice: engines differ on what that means.
                return Err(Unmodelled);
            }
        }
        // How many lengths of path to one end can matter: all of them, or a search's shortest few.
        let lengths = match path.search {
            None | Some(PathSearch::All) => None,
            Some(PathSearch::AnyShortest | PathSearch::AllShortest) => Some(1),
            Some(PathSearch::Any(count) | PathSearch::ShortestK(count) | PathSearch::ShortestKGroups(count)) => Some(count as usize),
        };
        let walk = matches!(path.mode, None | Some(PathMode::Walk)) && !self.different_edges && !self.trails;
        if walk && bounds.iter().any(|(_, high)| high.is_none()) {
            // Endless walks: only a search bounds them, and only where no step depends on the ones before.
            let mut vars: Vec<&String> = path.hops.iter().filter_map(|(_, node)| node.var.as_ref()).chain(&path.start.var).collect();
            let named = vars.len();
            vars.sort();
            vars.dedup();
            if lengths.is_none() || vars.len() != named {
                return Err(Unmodelled);
            }
        }
        let mut found = Vec::new();
        for start in starts {
            let Some(env) = self.node(&path.start, start, env)? else { continue };
            let mut level = vec![State { env, used: used.to_vec(), nodes: vec![start], edges: vec![], hop: 0, taken: 0, group: vec![] }];
            let mut matched: Vec<State> = Vec::new();
            // The lengths at which each place in the pattern was reached, to stop walks a search cannot choose.
            let mut reached: HashMap<(usize, u32, usize), Vec<usize>> = HashMap::new();
            let mut length = 0;
            while !level.is_empty() {
                // Every state, and those it becomes by finishing its hop here.
                let mut standing = level;
                let mut next = 0;
                while next < standing.len() {
                    let state = standing[next].clone();
                    next += 1;
                    self.tick(1)?;
                    if state.hop == path.hops.len() {
                        matched.push(state);
                        continue;
                    }
                    let (edge, node) = &path.hops[state.hop];
                    if state.taken >= bounds[state.hop].0 {
                        let mut moved = state;
                        if let Some(var) = &edge.var {
                            let group: Vec<V> = moved.group.iter().map(|edge| V::Edge(*edge)).collect();
                            moved.env.insert(var.clone(), if edge.quant.is_some() { V::List(group) } else { group[0].clone() });
                        }
                        if let Some(env) = self.node(node, *moved.nodes.last().unwrap(), &moved.env)? {
                            standing.push(State { env, hop: moved.hop + 1, taken: 0, group: vec![], ..moved });
                        }
                    }
                }
                let mut ahead = Vec::new();
                for state in standing {
                    if state.hop == path.hops.len() || bounds[state.hop].1.is_some_and(|high| state.taken >= high) {
                        continue;
                    }
                    let at = *state.nodes.last().unwrap();
                    if let (Some(lengths), true) = (lengths, walk) {
                        let (low, high) = bounds[state.hop];
                        let place = (state.hop, if high.is_none() { state.taken.min(low) } else { state.taken }, at);
                        let seen = reached.entry(place).or_default();
                        if !seen.contains(&length) {
                            if seen.len() >= lengths {
                                continue;
                            }
                            seen.push(length);
                        }
                    }
                    let edge = &path.hops[state.hop].0;
                    // A SIMPLE path that came back to its start ends there.
                    if matches!(path.mode, Some(PathMode::Simple)) && state.nodes.len() > 1 && state.nodes[0] == at {
                        continue;
                    }
                    let once = matches!(bounds[state.hop], (1, Some(1)))
                        && self.used_names.as_ref().is_some_and(|names| edge.var.as_ref().is_none_or(|var| !names.contains(var)));
                    let mut ends = BTreeSet::new();
                    for (taken, to) in self.steps(at, edge.dir) {
                        self.tick(1)?;
                        let allowed = match path.mode {
                            None | Some(PathMode::Walk) => true,
                            Some(PathMode::Trail) => !state.edges.contains(&taken),
                            Some(PathMode::Acyclic) => !state.nodes.contains(&to),
                            Some(PathMode::Simple) => !state.nodes[1..].contains(&to),
                        };
                        if !allowed || (self.different_edges && state.used.contains(&taken)) || (self.trails && state.edges.contains(&taken)) {
                            continue;
                        }
                        let mut env = state.env.clone();
                        if let Some(var) = &edge.var {
                            env.insert(var.clone(), V::Edge(taken));
                        }
                        if !self.fits(&V::Edge(taken), &edge.label, &edge.props, &edge.filter, &env)? {
                            continue;
                        }
                        if once && !ends.insert(to) {
                            continue;
                        }
                        let mut moved = state.clone();
                        moved.used.push(taken);
                        moved.edges.push(taken);
                        moved.nodes.push(to);
                        moved.group.push(taken);
                        moved.taken += 1;
                        ahead.push(moved);
                    }
                }
                self.tick(ahead.len())?;
                level = ahead;
                length += 1;
            }
            found.extend(self.select(path, matched, alone)?);
        }
        Ok(found
            .into_iter()
            .map(|mut state| {
                if let Some(var) = &path.var
                    && !state.env.contains_key(var)
                {
                    state.env.insert(var.clone(), V::Path(state.edges));
                }
                (state.env, state.used)
            })
            .collect())
    }

    /// The matches from one start that a path search keeps: some or all of the shortest to each end.
    fn select(&self, path: &PathPat, matched: Vec<State>, alone: bool) -> Res<Vec<State>> {
        let Some(search) = path.search.filter(|search| !matches!(search, PathSearch::All)) else { return Ok(matched) };
        // Whether a search picks its paths before or after those using another path's edges are ruled out is not
        // settled where a MATCH uses no edge twice; Neo4j does not allow the combination.
        if self.different_edges && !alone {
            return Err(Unmodelled);
        }
        let mut by_end: BTreeMap<usize, Vec<State>> = BTreeMap::new();
        for state in matched {
            by_end.entry(*state.nodes.last().unwrap()).or_default().push(state);
        }
        let mut kept = Vec::new();
        for (_, mut states) in by_end {
            states.sort_by_key(|state| state.edges.len());
            let (count, shortest) = match search {
                PathSearch::AllShortest | PathSearch::ShortestKGroups(_) => {
                    let groups = if let PathSearch::ShortestKGroups(count) = search { count as usize } else { 1 };
                    let mut lengths: Vec<usize> = states.iter().map(|state| state.edges.len()).collect();
                    lengths.dedup();
                    lengths.truncate(groups);
                    states.retain(|state| lengths.contains(&state.edges.len()));
                    kept.extend(states);
                    continue;
                }
                PathSearch::AnyShortest => (1, true),
                PathSearch::ShortestK(count) => (count as usize, true),
                PathSearch::Any(count) => (count as usize, false),
                PathSearch::All => unreachable!(),
            };
            if states.len() <= count {
                kept.extend(states);
                continue;
            }
            if count == 0 {
                continue;
            }
            // The engine chooses among those that tie with the last one kept: what they differ in is unknown.
            let last = states[count - 1].edges.len();
            let tied: Vec<bool> = states.iter().map(|state| !shortest || state.edges.len() == last).collect();
            let choices: Vec<State> = states.iter().zip(&tied).filter(|(_, tied)| **tied).map(|(state, _)| state.clone()).collect();
            let certain = states.iter().zip(&tied).filter(|(_, tied)| !**tied).filter(|(state, _)| state.edges.len() < last).count();
            if choices.len() > count - certain {
                let same_length = choices.iter().all(|state| state.edges.len() == choices[0].edges.len());
                for (index, state) in states.iter_mut().enumerate().take(count) {
                    if !tied[index] {
                        continue;
                    }
                    for (var, value) in state.env.iter_mut() {
                        let mine = key(value).ok();
                        if mine.is_none() || choices.iter().any(|other| key(&other.env[var]).ok() != mine) {
                            *value = V::Some;
                        }
                    }
                    if let Some(var) = &path.var {
                        state.env.insert(var.clone(), if same_length { V::SomePath(state.edges.len()) } else { V::Some });
                    }
                }
            }
            kept.extend(states.into_iter().take(count));
        }
        Ok(kept)
    }

    /// The rows one MATCH makes of an input row.
    fn matches(&mut self, paths: &[PathPat], filter: &Option<Expr>, mode: Option<MatchMode>, env: &Env) -> Res<Vec<Env>> {
        let saved = self.different_edges;
        self.different_edges = match mode {
            Some(MatchMode::DifferentEdges) => true,
            Some(MatchMode::RepeatableElements) => false,
            None => saved,
        };
        let outer = self.matching.len();
        self.matching.extend(Eval::new_vars(paths, env));
        let result = self.pattern(paths, filter, env);
        self.matching.truncate(outer);
        self.different_edges = saved;
        result
    }

    fn pattern(&mut self, paths: &[PathPat], filter: &Option<Expr>, env: &Env) -> Res<Vec<Env>> {
        let mut bindings = vec![(env.clone(), Vec::new())];
        for path in paths {
            let mut next = Vec::new();
            for (env, used) in &bindings {
                next.extend(self.path(path, env, used, paths.len() == 1)?);
            }
            bindings = next;
        }
        let mut rows = Vec::new();
        for (bound, _) in bindings {
            if match filter {
                Some(filter) => self.holds(filter, &bound)?,
                None => true,
            } {
                rows.push(bound);
            }
        }
        Ok(rows)
    }

    /// The variables a MATCH binds that are not bound yet, for the NULL row of an OPTIONAL MATCH.
    fn new_vars(paths: &[PathPat], env: &Env) -> Vec<String> {
        let mut vars = Vec::new();
        for path in paths {
            vars.extend(path.var.clone());
            vars.extend(path.start.var.clone());
            for (edge, node) in &path.hops {
                vars.extend(edge.var.clone());
                vars.extend(node.var.clone());
            }
        }
        vars.retain(|var| !env.contains_key(var));
        vars
    }

    // ---------------------------------------------------------------- statements

    fn clauses(&mut self, clauses: &[Clause], rows: Vec<Env>) -> Res<Vec<Env>> {
        let mut rows = rows;
        for clause in clauses {
            self.tick(rows.len())?;
            rows = self.clause(clause, rows)?;
        }
        Ok(rows)
    }

    fn clause(&mut self, clause: &Clause, rows: Vec<Env>) -> Res<Vec<Env>> {
        let mut result = Vec::new();
        match clause {
            Clause::Match { optional, mode, paths, filter } => {
                for env in rows {
                    let matched = self.matches(paths, filter, *mode, &env)?;
                    if matched.is_empty() && *optional {
                        let mut empty = env.clone();
                        for var in Eval::new_vars(paths, &env) {
                            empty.insert(var, V::Null);
                        }
                        result.push(empty);
                    }
                    self.tick(matched.len())?;
                    result.extend(matched);
                }
            }
            Clause::Filter(condition) => {
                for env in rows {
                    if self.holds(condition, &env)? {
                        result.push(env);
                    }
                }
            }
            Clause::Let(bindings) => {
                for mut env in rows {
                    for (name, expr) in bindings {
                        if contains_aggregate(expr) {
                            return Err(Unmodelled);
                        }
                        let value = self.eval(expr, &env)?;
                        env.insert(name.clone(), value);
                    }
                    result.push(env);
                }
            }
            Clause::For { var, list, position } => {
                for env in rows {
                    let items = match self.eval(list, &env)? {
                        V::List(items) => items,
                        _ => return Err(Unmodelled),
                    };
                    for (index, item) in items.into_iter().enumerate() {
                        let mut env = env.clone();
                        env.insert(var.clone(), item);
                        if let Some((offset, name)) = position {
                            env.insert(name.clone(), V::Int(index as i64 + i64::from(!*offset)));
                        }
                        result.push(env);
                    }
                }
            }
            Clause::OrderPage { offset: None, limit: None, .. } => result = rows,
            Clause::OrderPage { order, offset, limit } => {
                let mut keyed = Vec::new();
                for env in rows {
                    let keys = order.iter().map(|item| self.eval(&item.expr, &env)).collect::<Res<Vec<V>>>()?;
                    keyed.push((keys, row_key(env.values())?, env));
                }
                result = page(keyed, order, *offset, *limit)?;
            }
            Clause::Call { optional, scope, body } => {
                for env in rows {
                    let inner = match scope {
                        Some(names) => {
                            names.iter().map(|name| env.get(name).cloned().map(|value| (name.clone(), value))).collect::<Option<Env>>().ok_or(Unmodelled)?
                        }
                        None => env.clone(),
                    };
                    let table = self.query(body, vec![inner])?;
                    if table.rows.is_empty() && *optional {
                        let mut empty = env.clone();
                        empty.extend(table.columns.iter().map(|column| (column.clone(), V::Null)));
                        result.push(empty);
                    }
                    for row in table.rows {
                        let mut env = env.clone();
                        env.extend(table.columns.iter().cloned().zip(row));
                        result.push(env);
                    }
                }
            }
            Clause::Insert(paths) => {
                for mut env in rows {
                    for path in paths {
                        self.insert(path, &mut env)?;
                    }
                    result.push(env);
                }
            }
            Clause::Set(items) => {
                // GQL evaluates every value before it sets any; Cypher sets row by row. Where that matters,
                // both graphs are right.
                let before = self.graph.clone();
                let mut assignments = Vec::new();
                for env in &rows {
                    for item in items {
                        assignments.extend(self.assignment(item, env)?);
                    }
                }
                let mut written: HashMap<(String, String), Option<String>> = HashMap::new();
                for (element, prop, value) in &assignments {
                    let text = value.as_ref().map(|value| format!("{value:?}"));
                    if written.insert((key(element)?, prop.clone()), text.clone()).is_some_and(|earlier| earlier != text) {
                        return Err(Ambiguous);
                    }
                }
                for (element, prop, value) in assignments {
                    self.write(&element, &prop, value)?;
                }
                let at_once = std::mem::replace(&mut self.graph, before);
                for env in &rows {
                    for item in items {
                        for (element, prop, value) in self.assignment(item, env)? {
                            self.write(&element, &prop, value)?;
                        }
                    }
                }
                if self.graph.nodes != at_once.nodes || self.graph.edges != at_once.edges {
                    return Err(Ambiguous);
                }
                result = rows;
            }
            Clause::Remove(items) => {
                for env in &rows {
                    for item in items {
                        let RemoveItem::Prop(var, prop) = item else { return Err(Unmodelled) };
                        match env.get(var).ok_or(Unmodelled)? {
                            V::Null => {}
                            element => self.write(&element.clone(), prop, None)?,
                        }
                    }
                }
                result = rows;
            }
            Clause::Delete { detach, vars } => {
                let mut doomed = Vec::new();
                for env in &rows {
                    for var in vars {
                        match env.get(var).ok_or(Unmodelled)? {
                            V::Null => {}
                            V::Edge(index) => self.graph.to_mut().edges[*index].element.alive = false,
                            V::Node(index) => doomed.push(*index),
                            _ => return Err(Unmodelled),
                        }
                    }
                }
                for node in doomed {
                    for edge in self.graph.touching[node].clone() {
                        if self.graph.edges[edge].element.alive {
                            if !detach {
                                return Err(Unmodelled);
                            }
                            self.graph.to_mut().edges[edge].element.alive = false;
                        }
                    }
                    self.graph.to_mut().nodes[node].alive = false;
                }
                result = rows;
            }
        }
        Ok(result)
    }

    /// What a value is stored as.
    fn stored(value: V) -> Res<Option<Lit>> {
        Ok(Some(match value {
            V::Null => return Ok(None),
            V::Bool(value) => Lit::Bool(value),
            V::Int(value) => Lit::Int(value),
            V::Float(value) | V::Inexact(value) => Lit::Float(value),
            V::Decimal(value) => Lit::Decimal(value.to_string()),
            V::Str(text) => Lit::Str(text),
            V::Temporal(0, text) => Lit::Date(text),
            V::Temporal(1, text) => Lit::LocalDateTime(text),
            V::Temporal(_, text) => Lit::ZonedDateTime(text),
            _ => return Err(Unmodelled),
        }))
    }

    /// The properties a SET item writes, and their values; none for a NULL element.
    fn assignment(&mut self, item: &SetItem, env: &Env) -> Res<Vec<(V, String, Option<Lit>)>> {
        match item {
            SetItem::Prop(var, prop, value) => {
                let element = env.get(var).cloned().ok_or(Unmodelled)?;
                if matches!(element, V::Null) {
                    return Ok(vec![]);
                }
                self.element(&element)?;
                let value = Eval::stored(self.eval(value, env)?)?;
                Ok(vec![(element, prop.clone(), value)])
            }
            // A closed graph type may not have the node type a new label makes.
            SetItem::Label(..) | SetItem::AllProps(..) => Err(Unmodelled),
        }
    }

    fn write(&mut self, element: &V, prop: &str, value: Option<Lit>) -> Res<()> {
        self.element(element)?;
        let props = match element {
            V::Node(index) => &mut self.graph.to_mut().nodes[*index].props,
            V::Edge(index) => &mut self.graph.to_mut().edges[*index].element.props,
            _ => return Err(Unmodelled),
        };
        match value {
            Some(value) => props.insert(prop.to_string(), value),
            None => props.remove(prop),
        };
        Ok(())
    }

    fn insert(&mut self, path: &PathPat, env: &mut Env) -> Res<()> {
        let mut from = self.insert_node(&path.start, env)?;
        for (edge, node) in &path.hops {
            let to = self.insert_node(node, env)?;
            let labels = inserted_labels(edge.label.as_ref().ok_or(Unmodelled)?)?;
            let element = Element { labels, props: self.inserted_props(&edge.props, env)?, alive: true };
            let (source, target, undirected) = match edge.dir {
                Dir::Right => (from, to, false),
                Dir::Left => (to, from, false),
                Dir::Undirected => (from, to, true),
                _ => return Err(Unmodelled),
            };
            let index = self.graph.to_mut().add_edge(Edge { element, source, target, undirected });
            if let Some(var) = &edge.var {
                env.insert(var.clone(), V::Edge(index));
            }
            from = to;
        }
        Ok(())
    }

    fn inserted_props(&mut self, props: &[(String, Expr)], env: &Env) -> Res<BTreeMap<String, Lit>> {
        let mut result = BTreeMap::new();
        for (name, value) in props {
            if let Some(value) = Eval::stored(self.eval(value, env)?)? {
                result.insert(name.clone(), value);
            }
        }
        Ok(result)
    }

    fn insert_node(&mut self, node: &NodePat, env: &mut Env) -> Res<usize> {
        if let Some(bound) = node.var.as_ref().and_then(|var| env.get(var)) {
            let V::Node(index) = bound else { return Err(Unmodelled) };
            let index = *index;
            self.element(&V::Node(index))?;
            return Ok(index);
        }
        let labels = inserted_labels(node.label.as_ref().ok_or(Unmodelled)?)?;
        if !self.graph.node_types.contains(&labels.iter().cloned().collect()) {
            return Err(Unmodelled);
        }
        let props = self.inserted_props(&node.props, env)?;
        self.graph.to_mut().nodes.push(Element { labels, props, alive: true });
        self.graph.to_mut().touching.push(Vec::new());
        let index = self.graph.nodes.len() - 1;
        if let Some(var) = &node.var {
            env.insert(var.clone(), V::Node(index));
        }
        Ok(index)
    }

    // ---------------------------------------------------------------- results

    fn query(&mut self, query: &Query, input: Vec<Env>) -> Res<Table> {
        match query {
            Query::Linear(linear) => self.linear(linear, input),
            Query::Next(parts) => {
                let mut rows = input;
                let mut table = Table { columns: vec![], rows: vec![], ordered: false };
                for (index, part) in parts.iter().enumerate() {
                    table = self.linear(part, rows)?;
                    rows = vec![];
                    if index + 1 < parts.len() {
                        rows = table.rows.iter().map(|row| table.columns.iter().cloned().zip(row.iter().cloned()).collect()).collect();
                    }
                }
                Ok(table)
            }
            Query::Composite(left, op, right) => {
                let left = self.query(left, input.clone())?;
                let right = self.query(right, input)?;
                if left.columns.len() != right.columns.len() {
                    return Err(Unmodelled);
                }
                let distinct = |rows: Vec<Vec<V>>| -> Res<Vec<Vec<V>>> {
                    let mut seen = BTreeSet::new();
                    let mut kept = Vec::new();
                    for row in rows {
                        if seen.insert(row_key(&row)?) {
                            kept.push(row);
                        }
                    }
                    Ok(kept)
                };
                let keys = right.rows.iter().map(row_key).collect::<Res<Vec<String>>>();
                let rows = match op {
                    SetOp::UnionAll => left.rows.into_iter().chain(right.rows).collect(),
                    SetOp::Union => distinct(left.rows.into_iter().chain(right.rows).collect())?,
                    SetOp::Except | SetOp::Intersect => {
                        let keys: BTreeSet<String> = keys?.into_iter().collect();
                        let keep = matches!(op, SetOp::Intersect);
                        let mut kept = distinct(left.rows)?;
                        kept.retain(|row| row_key(row).is_ok_and(|key| keys.contains(&key)) == keep);
                        kept
                    }
                    SetOp::ExceptAll => {
                        let mut keys = keys?;
                        let mut kept = Vec::new();
                        for row in left.rows {
                            let key = row_key(&row)?;
                            match keys.iter().position(|other| *other == key) {
                                Some(position) => {
                                    keys.swap_remove(position);
                                }
                                None => kept.push(row),
                            }
                        }
                        kept
                    }
                    SetOp::Otherwise => {
                        if left.rows.is_empty() {
                            right.rows
                        } else {
                            left.rows
                        }
                    }
                };
                Ok(Table { columns: left.columns, rows, ordered: false })
            }
        }
    }

    fn linear(&mut self, linear: &Linear, input: Vec<Env>) -> Res<Table> {
        let rows = self.clauses(&linear.clauses, input)?;
        match &linear.tail {
            Tail::Return(ret) => self.project(ret, rows),
            Tail::Finish | Tail::None => Ok(Table { columns: vec![], rows: vec![], ordered: false }),
        }
    }

    fn project(&mut self, ret: &Return, rows: Vec<Env>) -> Res<Table> {
        let items = match &ret.items {
            ReturnItems::Star => {
                if rows.is_empty() || !ret.order.is_empty() || !ret.group_by.is_empty() {
                    return Err(Unmodelled);
                }
                rows[0].keys().map(|name| (Expr::Var(name.clone()), Some(name.clone()))).collect()
            }
            ReturnItems::Items(items) => items.clone(),
        };
        let columns: Vec<String> = items
            .iter()
            .enumerate()
            .map(|(index, (expr, alias))| match (alias, expr) {
                (Some(alias), _) => alias.clone(),
                (None, Expr::Var(name)) => name.clone(),
                _ => format!("#{index}"),
            })
            .collect();
        let aggregated: Vec<bool> = items.iter().map(|(expr, _)| contains_aggregate(expr)).collect();
        // Each result row, and what ORDER BY can read beside its columns.
        let mut results: Vec<(Vec<V>, Env)> = Vec::new();
        if aggregated.contains(&true) || !ret.group_by.is_empty() {
            let keys: Vec<usize> = (0..items.len()).filter(|index| !aggregated[*index]).collect();
            // An explicit GROUP BY must name what is grouped by anyway; other keys are not modelled.
            let grouped_by_keys = ret.group_by.len() == keys.len() && keys.iter().all(|index| ret.group_by.contains(&columns[*index]));
            if !ret.group_by.is_empty() && !grouped_by_keys {
                return Err(Unmodelled);
            }
            let constants_are_no_keys = self.constants_are_no_keys;
            let mut groups: Vec<(Vec<V>, Vec<Env>)> = Vec::new();
            let mut index_of: HashMap<String, usize> = HashMap::new();
            for env in rows {
                let values = keys.iter().map(|index| self.eval(&items[*index].0, &env)).collect::<Res<Vec<V>>>()?;
                let position = *index_of.entry(row_key(&values)?).or_insert_with(|| {
                    groups.push((values, Vec::new()));
                    groups.len() - 1
                });
                groups[position].1.push(env);
            }
            // Without keys, no rows are still one group.
            // What can be evaluated without any variable is a constant.
            let mut constants = || keys.iter().all(|index| self.eval(&items[*index].0, &Env::new()).is_ok());
            if groups.is_empty() && (keys.is_empty() || (constants_are_no_keys && ret.group_by.is_empty() && constants())) {
                let values = keys.iter().map(|index| self.eval(&items[*index].0, &Env::new())).collect::<Res<Vec<V>>>()?;
                groups.push((values, vec![]));
            }
            for (values, members) in groups {
                let mut row = vec![V::Null; items.len()];
                for (index, value) in keys.iter().zip(values) {
                    row[*index] = value;
                }
                for index in 0..items.len() {
                    if aggregated[index] {
                        row[index] = self.aggregated(&items[index].0, &members)?;
                    }
                }
                results.push((row, Env::new()));
            }
        } else {
            for env in rows {
                let row = items.iter().map(|(expr, _)| self.eval(expr, &env)).collect::<Res<Vec<V>>>()?;
                results.push((row, if ret.distinct { Env::new() } else { env }));
            }
        }
        if ret.distinct {
            let mut seen = BTreeSet::new();
            let mut kept = Vec::new();
            for (row, env) in results {
                if seen.insert(row_key(&row)?) {
                    kept.push((row, env));
                }
            }
            results = kept;
        }
        if ret.order.is_empty() {
            if ret.offset.is_some() || ret.limit.is_some() {
                let keyed = results.into_iter().map(|(row, _)| Ok((vec![], row_key(&row)?, row))).collect::<Res<Vec<_>>>()?;
                return Ok(Table { columns, rows: page(keyed, &[], ret.offset, ret.limit)?, ordered: false });
            }
            return Ok(Table { columns, rows: results.into_iter().map(|(row, _)| row).collect(), ordered: false });
        }
        let mut keyed = Vec::new();
        for (row, mut env) in results {
            env.extend(columns.iter().cloned().zip(row.iter().cloned()));
            let keys = ret.order.iter().map(|item| self.eval(&item.expr, &env)).collect::<Res<Vec<V>>>()?;
            let text = row.iter().map(|value| key(value).unwrap_or_else(|_| "?".to_string())).collect::<Vec<_>>().join("\u{1}");
            keyed.push((keys, text, row));
        }
        // The order is part of the answer only where ties are identical rows.
        let by_every_column = columns.iter().all(|column| ret.order.iter().any(|item| matches!(&item.expr, Expr::Var(name) if name == column)));
        Ok(Table { columns, rows: page(keyed, &ret.order, ret.offset, ret.limit)?, ordered: by_every_column })
    }

    /// An expression with aggregates over a group: each aggregate first, then the expression around them.
    fn aggregated(&mut self, expr: &Expr, group: &[Env]) -> Res<V> {
        if let Expr::Agg { name, distinct, arg } = expr {
            return self.aggregate(name, *distinct, arg.as_deref(), group);
        }
        if !contains_aggregate(expr) {
            // Only a constant has one value for the whole group without being a key.
            return self.eval(expr, &Env::new());
        }
        match expr {
            Expr::Bin(op, left, right) => {
                let (a, b) = (self.aggregated(left, group)?, self.aggregated(right, group)?);
                self.binary(*op, a, b)
            }
            Expr::Neg(inner) => match self.aggregated(inner, group)? {
                V::Null => Ok(V::Null),
                V::Int(value) => Ok(V::Int(value.checked_neg().ok_or(Unmodelled)?)),
                _ => Err(Unmodelled),
            },
            Expr::IsNull(inner, negated) => Ok(V::Bool(matches!(self.aggregated(inner, group)?, V::Null) != *negated)),
            Expr::Func(name, args) => {
                let args = args.iter().map(|arg| self.aggregated(arg, group)).collect::<Res<Vec<V>>>()?;
                self.function(name, args)
            }
            _ => Err(Unmodelled),
        }
    }

    fn aggregate(&mut self, name: &str, distinct: bool, arg: Option<&Expr>, group: &[Env]) -> Res<V> {
        let Some(arg) = arg else { return if name == "count" { Ok(V::Int(group.len() as i64)) } else { Err(Unmodelled) } };
        let mut values = Vec::new();
        let mut seen = BTreeSet::new();
        for env in group {
            let value = self.eval(arg, env)?;
            let kept = self.sql_arrays && name == "collect_list";
            if (matches!(value, V::Null) && !kept) || (distinct && !seen.insert(key(&value)?)) {
                continue;
            }
            if matches!(value, V::Some) {
                return Err(Ambiguous);
            }
            values.push(value);
        }
        Ok(match name {
            "count" => V::Int(values.len() as i64),
            "collect_list" if self.sql_arrays && values.is_empty() => V::Null,
            "collect_list" => V::List(values),
            "min" | "max" => {
                let mut best: Option<V> = None;
                for value in values {
                    let better = match &best {
                        None => true,
                        Some(best) => {
                            let order = compare(&value, best)?.ok_or(Unmodelled)?;
                            if name == "min" { order.is_lt() } else { order.is_gt() }
                        }
                    };
                    if better {
                        best = Some(value);
                    }
                }
                best.unwrap_or(V::Null)
            }
            "sum" | "avg" => {
                if values.is_empty() {
                    return Ok(V::Null);
                }
                let count = values.len() as f64;
                if values.iter().all(|value| matches!(value, V::Int(_))) {
                    let total: i128 = values.iter().map(|value| if let V::Int(value) = value { *value as i128 } else { 0 }).sum();
                    if name == "avg" {
                        return Ok(V::Inexact(total as f64 / count));
                    }
                    // Some engines widen a sum that others overflow.
                    return Ok(V::Int(i64::try_from(total).map_err(|_| Unmodelled)?));
                }
                let numbers = values.iter().map(|value| number(value).map(|(value, _)| value).ok_or(Unmodelled)).collect::<Res<Vec<f64>>>()?;
                let total: f64 = numbers.iter().sum();
                // Rounding depends on the order of the sum, and matters where large terms cancel.
                let size: f64 = numbers.iter().map(|value| value.abs()).sum();
                if !total.is_finite() || (total.abs() < 1e-6 * size && total != 0.0) {
                    return Err(Unmodelled);
                }
                V::Inexact(if name == "avg" { total / count } else { total })
            }
            _ => return Err(Unmodelled),
        })
    }
}
