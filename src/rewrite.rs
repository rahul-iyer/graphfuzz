//! Queries derived from a query whose answers must relate to its answer, for the metamorphic oracles. The
//! derived query is written another way (equivalent patterns, clauses and expressions, as GraphGenie, GRev, EET
//! and Dinkel rewrite them), asks for less or more, or is cut into parts whose answers add up to the whole (TLP,
//! NoREC). Each says how its answer relates to the original's.
//!
//! Each returns None when the query has nothing the rewrite applies to, or when the relation would not hold
//! (a path search, a path mode spanning a split, an OPTIONAL MATCH where rows are not additive). The tests check
//! every one of them against `truth` on random queries, in both match modes.

use std::collections::BTreeSet;

use crate::ast::*;
use crate::generate::contains_aggregate;
use crate::schema::{Schema, Ty};
use crate::value::{Row, Val, contained, same_rows};

/// How one column of the parts' answers makes the whole's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Merge {
    /// Rows of the parts with equal keys are one group.
    Key,
    Sum,
    Min,
    Max,
    /// The sum of this column over the sum of the next, which the parts have in place of an average.
    Average,
    /// Lists end to end.
    Concat,
}

/// The columns' merges: `[Key, Sum]` for `RETURN n.a, count(*)`. Keys alone make the distinct rows.
pub type Agg = Vec<Merge>;

/// How the derived queries' rows, all together, relate to the original's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Relation {
    EqMultiset,
    EqSeq,
    /// The derived query returns some of the original's rows.
    Subset,
    /// The derived query returns the original's rows and perhaps more.
    Superset,
    /// The derived rows, merged column by column, are the original's.
    Composed(Agg),
    /// The derived query returns how many rows the original has.
    Count,
    /// The derived query returns each different row of the original once.
    Distinct,
}

impl Relation {
    /// Whether `derived` relates to `original` this way; None if rounding could decide it.
    pub fn holds(&self, original: &[Row], derived: &[Row]) -> Option<bool> {
        Some(match self {
            Relation::EqMultiset => same_rows(original, derived, false),
            Relation::EqSeq => same_rows(original, derived, true),
            Relation::Subset => contained(derived, original),
            Relation::Superset => contained(original, derived),
            Relation::Count => same_rows(&[vec![Val::int(original.len() as i128)]], derived, false),
            Relation::Distinct => {
                let mut seen = BTreeSet::new();
                let once: Vec<Row> = original.iter().filter(|row| seen.insert(row.iter().map(Val::key).collect::<Vec<_>>())).cloned().collect();
                same_rows(&once, derived, false)
            }
            Relation::Composed(columns) => same_rows(original, &compose(columns, derived)?, false),
        })
    }
}

/// Merges the parts' rows into the whole's; None if they do not have the columns, or a sum cancels so far that
/// rounding shows.
fn compose(columns: &Agg, parts: &[Row]) -> Option<Vec<Row>> {
    let width: usize = columns.iter().map(|merge| if *merge == Merge::Average { 2 } else { 1 }).sum();
    let mut groups: Vec<(String, Vec<&Row>)> = Vec::new();
    for row in parts {
        if row.len() != width {
            return None;
        }
        let mut position = 0;
        let mut key = String::new();
        for merge in columns {
            if *merge == Merge::Key {
                key.push_str(&row[position].key());
                key.push('\u{1}');
            }
            position += if *merge == Merge::Average { 2 } else { 1 };
        }
        match groups.iter_mut().find(|(other, _)| *other == key) {
            Some((_, rows)) => rows.push(row),
            None => groups.push((key, vec![row])),
        }
    }
    let total = |rows: &[&Row], column: usize| -> Option<Val> {
        let values: Vec<&Val> = rows.iter().map(|row| &row[column]).filter(|value| **value != Val::Null).collect();
        if values.is_empty() {
            return Some(Val::Null);
        }
        if let Some(exact) = values.iter().map(|value| value.as_int()).collect::<Option<Vec<i128>>>() {
            return Some(Val::int(exact.iter().sum()));
        }
        let numbers = values.iter().map(|value| value.as_f64()).collect::<Option<Vec<f64>>>()?;
        let (sum, size) = (numbers.iter().sum::<f64>(), numbers.iter().map(|value| value.abs()).sum::<f64>());
        if !sum.is_finite() || (sum != 0.0 && sum.abs() < 1e-6 * size) { None } else { Some(Val::Num(sum)) }
    };
    let mut result = Vec::new();
    for (_, rows) in groups {
        let mut merged = Vec::new();
        let mut column = 0;
        for merge in columns {
            let present = || rows.iter().map(|row| &row[column]).filter(|value| **value != Val::Null);
            merged.push(match merge {
                Merge::Key => rows[0][column].clone(),
                Merge::Sum => total(&rows, column)?,
                Merge::Min => present().min_by(|a, b| a.order(b)).cloned().unwrap_or(Val::Null),
                Merge::Max => present().max_by(|a, b| a.order(b)).cloned().unwrap_or(Val::Null),
                Merge::Average => match (total(&rows, column)?, total(&rows, column + 1)?) {
                    (Val::Null, _) => Val::Null,
                    (sum, count) => Val::Num(sum.as_f64()? / count.as_f64()?),
                },
                Merge::Concat => {
                    Val::List(present().flat_map(|value| if let Val::List(items) = value { items.clone() } else { vec![value.clone()] }).collect())
                }
            });
            column += if *merge == Merge::Average { 2 } else { 1 };
        }
        result.push(merged);
    }
    Some(result)
}

/// Queries derived from one, and how their rows relate to its rows.
#[derive(Clone, Debug)]
pub struct Rewrite {
    pub oracle: &'static str,
    /// The original the relation is about: the query itself, or its bindings counted below its RETURN.
    pub counted: bool,
    pub parts: Vec<Query>,
    pub relation: Relation,
}

/// What a rewrite needs to know beside the query.
pub struct Context<'a> {
    pub schema: &'a Schema,
    /// Whether the engine's MATCH uses no edge twice when it names no match mode.
    pub different_edges: bool,
    /// A predicate over the query's final scope, for partitioning.
    pub partition: Option<&'a Expr>,
}

/// Every rewrite that applies to the query.
pub fn rewrites(query: &Query, context: &Context) -> Vec<Rewrite> {
    let mut result = Vec::new();
    let equal = if ordered(query) { Relation::EqSeq } else { Relation::EqMultiset };
    if let Some(simpler) = idempotent_labels(query) {
        result.push(Rewrite { oracle: "idempotent_label", counted: false, parts: vec![simpler.clone()], relation: equal.clone() });
        // Counted below the RETURN too, where no filter or aggregate can hide rows matched twice.
        if let Query::Linear(linear) = &simpler {
            result.push(counts("idempotent_label", vec![linear.clone()]));
        }
    }
    let Query::Linear(linear) = query else { return result };
    let mut same = |oracle, rewritten: Option<Linear>| {
        if let Some(rewritten) = rewritten {
            result.push(Rewrite { oracle, counted: false, parts: vec![Query::Linear(rewritten)], relation: equal.clone() });
        }
    };
    same("reverse", reverse(linear));
    same("split_path", split_path(linear));
    same("inline_filter", inline_filter(linear));
    same("redundant_node", redundant_node(linear));
    same("label_to_where", label_to_where(linear));
    same("label_de_morgan", label_de_morgan(linear));
    same("cycle_unfold", cycle_unfold(linear));
    same("where_to_filter", where_to_filter(linear));
    same("split_conjunction", split_conjunction(linear));
    same("filter_true", append(linear, Clause::Filter(Expr::Lit(Lit::Bool(true)))));
    if !star(linear) {
        let name = fresh(linear, &mut Vec::new());
        let one = Expr::Lit(Lit::Int(1));
        same("unused_let", append(linear, Clause::Let(vec![(name.clone(), one.clone())])));
        same("for_one", append(linear, Clause::For { var: name, list: Expr::List(vec![one]), position: None }));
    }
    let nan = context.schema.has_nan();
    same("eet:double_negation", predicates(linear, &|p| Some(p.negate().negate())));
    same("eet:case", predicates(linear, &|p| Some(case_of(p))));
    same("eet:de_morgan", everywhere(linear, &de_morgan));
    same("eet:flip", everywhere(linear, &flip));
    same("eet:xor", everywhere(linear, &expand_xor));
    same("eet:coalesce", everywhere(linear, &|expr| property(expr).then(|| Expr::Func("coalesce".to_string(), vec![expr.clone(), expr.clone()]))));
    same("eet:same_branch", everywhere(linear, &|expr| property(expr).then(|| same_branch(expr))));
    same("eet:plus_zero", everywhere(linear, &|expr| plus_zero(expr, context.schema)));
    if !nan {
        // NaN is neither equal to itself nor less than, equal to, or more than anything.
        same("eet:tautology", predicates(linear, &|p| tautology(p, true)));
        same("eet:contradiction", predicates(linear, &|p| tautology(p, false)));
        same("eet:negated_comparison", everywhere(linear, &negated_comparison));
    }

    if let Some(split) = split_match(linear) {
        let relation = if context.different_edges { Relation::Superset } else { equal.clone() };
        if !context.different_edges || monotone(linear) {
            result.push(Rewrite { oracle: "split_match", counted: false, parts: vec![Query::Linear(split)], relation });
        }
    }
    if monotone(linear) {
        for (oracle, rewritten, relation) in [
            ("drop_conjunct", drop_conjunct(linear), Relation::Superset),
            ("any_direction", any_direction(linear), Relation::Superset),
            ("tighten_quantifier", tighten_quantifier(linear), Relation::Subset),
            ("require_optional", require_optional(linear), Relation::Subset),
        ] {
            result.extend(rewritten.map(|linear| Rewrite { oracle, counted: false, parts: vec![Query::Linear(linear)], relation }));
        }
    }
    result.extend(drop_limit(linear).map(|linear| Rewrite {
        oracle: "drop_limit",
        counted: false,
        parts: vec![Query::Linear(linear)],
        relation: Relation::Superset,
    }));
    result.extend(wrap_next(linear));
    result.extend(union_empty(linear));
    result.extend(count_rows(linear));
    result.extend(distinct_rows(linear));
    if let Some(predicate) = context.partition {
        result.extend(partition(linear, predicate, context.schema));
    }
    result.extend(unroll(linear).map(|parts| counts("unroll", parts)));
    result.extend(split_types(linear).map(|parts| counts("edge_type_union", parts)));
    result.extend(split_optional(linear).map(|parts| counts("optional_parts", parts)));
    if let Some(query) = norec(linear) {
        result.push(Rewrite { oracle: "norec", counted: true, parts: vec![Query::Linear(query)], relation: Relation::EqMultiset });
    }
    result
}

/// Whether the result's order is meaningful: ordered by every returned column, so ties are identical rows.
pub fn ordered(query: &Query) -> bool {
    match query {
        Query::Linear(Linear { tail: Tail::Return(ret), .. }) => match &ret.items {
            ReturnItems::Items(items) => {
                !ret.order.is_empty()
                    && items
                        .iter()
                        .all(|(_, alias)| ret.order.iter().any(|item| matches!((&item.expr, alias), (Expr::Var(name), Some(alias)) if name == alias)))
            }
            ReturnItems::Star => false,
        },
        _ => false,
    }
}

/// The query's clauses with `RETURN count(*)` in place of its RETURN: how many bindings they produce.
pub fn counted(clauses: &[Clause]) -> Query {
    Query::Linear(Linear { clauses: clauses.to_vec(), tail: Tail::Return(Return::of(vec![Expr::agg("count", None)])) })
}

/// Parts whose bindings, counted, add up to the original's.
fn counts(oracle: &'static str, parts: Vec<Linear>) -> Rewrite {
    let parts = parts.iter().map(|part| counted(&part.clauses)).collect();
    Rewrite { oracle, counted: true, parts, relation: Relation::Composed(vec![Merge::Sum]) }
}

/// The query with one more clause before its RETURN.
fn append(linear: &Linear, clause: Clause) -> Option<Linear> {
    // After paging, a clause keeps the rows but not their order.
    if linear.clauses.is_empty() || matches!(linear.clauses.last(), Some(Clause::OrderPage { .. })) {
        return None;
    }
    let mut result = linear.clone();
    result.clauses.push(clause);
    Some(result)
}

/// Whether more bindings from any MATCH mean more rows and never fewer: every clause works row by row, and the
/// RETURN neither aggregates nor pages.
fn monotone(linear: &Linear) -> bool {
    row_wise(&linear.clauses)
        && match &linear.tail {
            Tail::Return(ret) => {
                ret.limit.is_none()
                    && ret.offset.is_none()
                    && match &ret.items {
                        ReturnItems::Items(items) => ret.group_by.is_empty() && !items.iter().any(|(expr, _)| contains_aggregate(expr)),
                        ReturnItems::Star => false,
                    }
            }
            _ => false,
        }
}

/// The RETURN's items when it returns each binding as a row: no DISTINCT, paging, grouping or aggregate.
fn plain(linear: &Linear) -> Option<&Vec<(Expr, Option<String>)>> {
    match &linear.tail {
        Tail::Return(ret @ Return { items: ReturnItems::Items(items), distinct: false, limit: None, offset: None, .. })
            if ret.group_by.is_empty() && !items.iter().any(|(expr, _)| contains_aggregate(expr)) =>
        {
            Some(items)
        }
        _ => None,
    }
}

// ------------------------------------------------------------------------- parts that add up to the whole

/// Ternary logic partitioning: the rows where p holds, where it does not, and where it is unknown are all of
/// them. For an aggregate or GROUP BY the parts' groups are merged; for DISTINCT, their rows made distinct.
fn partition(linear: &Linear, predicate: &Expr, schema: &Schema) -> Option<Rewrite> {
    let Tail::Return(ret @ Return { items: ReturnItems::Items(items), limit: None, offset: None, .. }) = &linear.tail else { return None };
    if linear.clauses.is_empty() {
        return None;
    }
    let mut tail = ret.clone();
    tail.order.clear();
    let aggregate = items.iter().any(|(expr, _)| contains_aggregate(expr));
    let (oracle, relation) = if aggregate {
        if ret.distinct {
            return None;
        }
        // The rounding of a sum over infinities and 1e308 depends on its order.
        let loose = schema.traits.extreme;
        let mut merges = Vec::new();
        let mut parts = Vec::new();
        for (expr, _) in items {
            match expr {
                Expr::Agg { distinct: true, name, .. } if name != "min" && name != "max" => return None,
                Expr::Agg { name, arg, .. } => match name.as_str() {
                    "count" => merges.push(Merge::Sum),
                    "sum" if !loose => merges.push(Merge::Sum),
                    "min" => merges.push(Merge::Min),
                    "max" => merges.push(Merge::Max),
                    "collect_list" => merges.push(Merge::Concat),
                    "avg" if !loose => {
                        merges.push(Merge::Average);
                        parts.push(Expr::Agg { name: "sum".to_string(), distinct: false, arg: arg.clone() });
                        parts.push(Expr::Agg { name: "count".to_string(), distinct: false, arg: arg.clone() });
                        continue;
                    }
                    _ => return None,
                },
                expr if contains_aggregate(expr) => return None,
                _ => merges.push(Merge::Key),
            }
            parts.push(expr.clone());
        }
        // Keys keep their names, which GROUP BY uses; an average's two parts take names of their own.
        let mut names = items.iter().zip(&merges).flat_map(|((_, alias), merge)| match merge {
            Merge::Average => vec![None, None],
            _ => vec![alias.clone()],
        });
        let list: Vec<(Expr, Option<String>)> =
            parts.into_iter().enumerate().map(|(index, expr)| (expr, names.next().flatten().or(Some(format!("part{index}"))))).collect();
        tail.items = ReturnItems::Items(list);
        (if merges.contains(&Merge::Key) { "tlp_group_by" } else { "tlp_aggregate" }, Relation::Composed(merges))
    } else if ret.distinct {
        ("tlp_distinct", Relation::Composed(vec![Merge::Key; items.len()]))
    } else {
        ("partition", Relation::EqMultiset)
    };
    let otherwise = |value: bool| Expr::Lit(Lit::Bool(value));
    let unknown = Expr::Case(vec![(predicate.clone(), otherwise(false)), (predicate.clone().negate(), otherwise(false))], Some(Box::new(otherwise(true))));
    let parts = [predicate.clone(), predicate.clone().negate(), unknown]
        .into_iter()
        .map(|condition| {
            let mut clauses = linear.clauses.clone();
            clauses.push(Clause::Filter(condition));
            Query::Linear(Linear { clauses, tail: Tail::Return(tail.clone()) })
        })
        .collect();
    Some(Rewrite { oracle, counted: false, parts, relation })
}

/// count(*) counts the rows.
fn count_rows(linear: &Linear) -> Option<Rewrite> {
    plain(linear)?;
    Some(Rewrite { oracle: "count", counted: false, parts: vec![counted(&linear.clauses)], relation: Relation::Count })
}

/// DISTINCT returns each row once.
fn distinct_rows(linear: &Linear) -> Option<Rewrite> {
    plain(linear)?;
    let mut result = linear.clone();
    if let Tail::Return(ret) = &mut result.tail {
        ret.distinct = true;
        ret.order.clear();
    }
    Some(Rewrite { oracle: "distinct", counted: false, parts: vec![Query::Linear(result)], relation: Relation::Distinct })
}

/// An edge of type A or B is an edge of type A, or one of type B: an edge has one type.
fn split_types(linear: &Linear) -> Option<Vec<Linear>> {
    fn names(label: &LabelExpr, out: &mut Vec<String>) -> bool {
        match label {
            LabelExpr::Name(name) => {
                if !out.contains(name) {
                    out.push(name.clone());
                }
                true
            }
            LabelExpr::Or(left, right) => names(left, out) && names(right, out),
            _ => false,
        }
    }
    for (index, clause) in linear.clauses.iter().enumerate() {
        let Clause::Match { optional: false, paths, .. } = clause else { continue };
        if !row_wise(&linear.clauses[index + 1..]) {
            return None;
        }
        for (path_index, path) in paths.iter().enumerate().filter(|(_, path)| path.search.is_none()) {
            for (hop, (edge, _)) in path.hops.iter().enumerate() {
                let mut types = Vec::new();
                if edge.quant.is_some() || !edge.label.as_ref().is_some_and(|label| names(label, &mut types)) || types.len() < 2 {
                    continue;
                }
                let part = |name: String| {
                    let mut part = linear.clone();
                    if let Clause::Match { paths, .. } = &mut part.clauses[index] {
                        paths[path_index].hops[hop].0.label = Some(LabelExpr::Name(name));
                    }
                    part
                };
                return Some(types.into_iter().map(part).collect());
            }
        }
    }
    None
}

/// `OPTIONAL MATCH p` gives the rows of `MATCH p`, and one for each row coming in for which p has no match.
fn split_optional(linear: &Linear) -> Option<Vec<Linear>> {
    let index = linear.clauses.iter().rposition(|clause| matches!(clause, Clause::Match { optional: true, .. }))?;
    // What follows would read the NULLs of the row without a match, so only the bindings up to it are compared;
    // that is the whole count when nothing follows.
    if index + 1 != linear.clauses.len() || index == 0 {
        return None;
    }
    let Clause::Match { mode: None, paths, filter, .. } = &linear.clauses[index] else { return None };
    if paths.iter().any(|path| path.search.is_some() || path.mode.is_some()) {
        return None;
    }
    let anonymous = |path: &PathPat| PathPat { var: None, ..path.clone() };
    let body = ExistsBody::Match(paths.iter().map(anonymous).collect(), filter.clone());
    let mut matched = linear.clone();
    if let Clause::Match { optional, .. } = &mut matched.clauses[index] {
        *optional = false;
    }
    let mut unmatched = linear.clone();
    unmatched.clauses[index] = Clause::Filter(Expr::Exists(Box::new(body)).negate());
    Some(vec![matched, unmatched])
}

// ------------------------------------------------------------------------- the same query, written another way

/// Every path read from its other end, which binds the same elements.
fn reverse(linear: &Linear) -> Option<Linear> {
    let mut result = linear.clone();
    let mut changed = false;
    for clause in &mut result.clauses {
        match clause {
            Clause::Match { paths, .. } => {
                for path in paths.iter_mut() {
                    if path.var.is_some() || path.search.is_some() {
                        return None;
                    }
                    // A group variable lists its edges the other way round.
                    if path.hops.iter().any(|(edge, _)| edge.quant.is_some() && edge.var.is_some()) {
                        return None;
                    }
                    changed |= !path.hops.is_empty();
                    *path = path.reversed();
                }
            }
            Clause::Call { .. } => return None,
            _ => {}
        }
    }
    changed.then_some(result)
}

/// The result as a table that another statement returns: `... NEXT RETURN c0, c1`.
fn wrap_next(linear: &Linear) -> Option<Rewrite> {
    let Tail::Return(Return { items: ReturnItems::Items(items), .. }) = &linear.tail else { return None };
    let names = items.iter().map(|(_, alias)| alias.clone()).collect::<Option<Vec<String>>>()?;
    let ret = Return { items: ReturnItems::Items(names.iter().map(|name| (Expr::Var(name.clone()), Some(name.clone()))).collect()), ..Return::of(vec![]) };
    let next = Query::Next(vec![linear.clone(), Linear { clauses: vec![], tail: Tail::Return(ret) }]);
    Some(Rewrite { oracle: "wrap_next", counted: false, parts: vec![next], relation: Relation::EqMultiset })
}

/// The result with an empty one: `q UNION ALL q FILTER FALSE`.
fn union_empty(linear: &Linear) -> Option<Rewrite> {
    // Without keys, an aggregate has a row even over nothing.
    let items = match &linear.tail {
        Tail::Return(Return { items: ReturnItems::Items(items), limit: None, offset: None, .. }) => items,
        _ => return None,
    };
    if !items.is_empty() && items.iter().all(|(expr, _)| contains_aggregate(expr)) {
        return None;
    }
    let mut whole = linear.clone();
    if let Tail::Return(ret) = &mut whole.tail {
        ret.order.clear();
    }
    let empty = append(&whole, Clause::Filter(Expr::Lit(Lit::Bool(false))))?;
    let union = Query::Composite(Box::new(Query::Linear(whole)), SetOp::UnionAll, Box::new(Query::Linear(empty)));
    Some(Rewrite { oracle: "union_empty", counted: false, parts: vec![union], relation: Relation::EqMultiset })
}

/// `(n:A)` as `(n) WHERE n IS LABELED A`, for every named node.
fn label_to_where(linear: &Linear) -> Option<Linear> {
    let mut result = linear.clone();
    for clause in &mut result.clauses {
        let Clause::Match { paths, filter, .. } = clause else { continue };
        if paths.iter().any(|path| path.search.is_some()) {
            continue;
        }
        let mut tests = Vec::new();
        for path in paths.iter_mut() {
            for node in std::iter::once(&mut path.start).chain(path.hops.iter_mut().map(|(_, node)| node)) {
                if let (Some(var), Some(label)) = (&node.var, node.label.clone()) {
                    tests.push(Expr::Labeled(var.clone(), label, false));
                    node.label = None;
                }
            }
        }
        if !tests.is_empty() {
            *filter = filter.take().into_iter().chain(tests).reduce(|left, right| Expr::bin(BinOp::And, left, right));
            return Some(result);
        }
    }
    None
}

/// `A|B` as `!(!A&!B)` and `A&B` as `!(!A|!B)` on nodes.
fn label_de_morgan(linear: &Linear) -> Option<Linear> {
    let mut result = linear.clone();
    let mut changed = false;
    let not = |label: &LabelExpr| Box::new(LabelExpr::Not(Box::new(label.clone())));
    for clause in &mut result.clauses {
        let Clause::Match { paths, .. } = clause else { continue };
        for path in paths.iter_mut() {
            for node in std::iter::once(&mut path.start).chain(path.hops.iter_mut().map(|(_, node)| node)) {
                let rewritten = match &node.label {
                    Some(LabelExpr::Or(left, right)) => LabelExpr::And(not(left), not(right)),
                    Some(LabelExpr::And(left, right)) => LabelExpr::Or(not(left), not(right)),
                    _ => continue,
                };
                node.label = Some(LabelExpr::Not(Box::new(rewritten)));
                changed = true;
            }
        }
    }
    changed.then_some(result)
}

/// A path that comes back to a node, `(a)-[]->(a)`, as one to another node that is the same: `(a)-[]->(b) WHERE
/// a = b`.
fn cycle_unfold(linear: &Linear) -> Option<Linear> {
    if star(linear) {
        return None;
    }
    let mut result = linear.clone();
    for clause in &mut result.clauses {
        let Clause::Match { paths, filter, .. } = clause else { continue };
        for path in paths.iter_mut().filter(|path| path.search.is_none()) {
            let mut seen = vec![path.start.var.clone()];
            for (_, node) in path.hops.iter_mut() {
                if let Some(var) = node.var.clone()
                    && seen.contains(&Some(var.clone()))
                {
                    let other = fresh(linear, &mut Vec::new());
                    node.var = Some(other.clone());
                    // Its map and WHERE read the old name, which is the same node.
                    let same = Expr::bin(BinOp::Eq, Expr::Var(var), Expr::Var(other));
                    *filter = Some(match filter.take() {
                        Some(filter) => Expr::bin(BinOp::And, filter, same),
                        None => same,
                    });
                    return Some(result);
                }
                seen.push(node.var.clone());
            }
        }
    }
    None
}

/// `MATCH ... WHERE p` as `MATCH ... FILTER p`.
fn where_to_filter(linear: &Linear) -> Option<Linear> {
    let index = linear.clauses.iter().position(|clause| matches!(clause, Clause::Match { optional: false, filter: Some(_), .. }))?;
    let mut result = linear.clone();
    if let Clause::Match { filter, .. } = &mut result.clauses[index] {
        let condition = filter.take()?;
        result.clauses.insert(index + 1, Clause::Filter(condition));
    }
    Some(result)
}

/// `WHERE p AND q` as `WHERE p FILTER q`.
fn split_conjunction(linear: &Linear) -> Option<Linear> {
    let conjunction = |clause: &Clause| matches!(clause, Clause::Match { optional: false, filter: Some(Expr::Bin(BinOp::And, ..)), .. });
    let index = linear.clauses.iter().position(conjunction)?;
    let mut result = linear.clone();
    if let Clause::Match { filter, .. } = &mut result.clauses[index]
        && let Some(Expr::Bin(_, left, right)) = filter.take()
    {
        *filter = Some(*left);
        result.clauses.insert(index + 1, Clause::Filter(*right));
    }
    Some(result)
}

/// `MATCH p, q` as `MATCH p MATCH q`: the same where edges may repeat, and otherwise it lets q use p's edges.
fn split_match(linear: &Linear) -> Option<Linear> {
    let splits = |clause: &Clause| matches!(clause, Clause::Match { optional: false, mode: None, paths, .. } if paths.len() >= 2 && paths.iter().all(|path| path.search.is_none()));
    let index = linear.clauses.iter().position(splits)?;
    let mut result = linear.clone();
    if let Clause::Match { paths, filter, .. } = &mut result.clauses[index] {
        let rest = paths.split_off(1);
        let filter = filter.take();
        result.clauses.insert(index + 1, Clause::Match { optional: false, mode: None, paths: rest, filter });
    }
    Some(result)
}

// ------------------------------------------------------------------------- queries for less or more

/// The first MATCH or FILTER of a conjunction, without its last conjunct.
fn drop_conjunct(linear: &Linear) -> Option<Linear> {
    let mut result = linear.clone();
    for clause in &mut result.clauses {
        if let Clause::Match { optional: false, filter: Some(filter), .. } | Clause::Filter(filter) = clause
            && let Expr::Bin(BinOp::And, left, _) = filter
        {
            *filter = (**left).clone();
            return Some(result);
        }
    }
    None
}

/// The first edge with a direction, in any direction.
fn any_direction(linear: &Linear) -> Option<Linear> {
    let mut result = linear.clone();
    for clause in &mut result.clauses {
        let Clause::Match { optional: false, paths, .. } = clause else { continue };
        for path in paths.iter_mut().filter(|path| path.search.is_none()) {
            if let Some((edge, _)) = path.hops.iter_mut().find(|(edge, _)| matches!(edge.dir, Dir::Left | Dir::Right)) {
                edge.dir = Dir::Any;
                return Some(result);
            }
        }
    }
    None
}

/// The first bounded quantifier, one shorter.
fn tighten_quantifier(linear: &Linear) -> Option<Linear> {
    let mut result = linear.clone();
    for clause in &mut result.clauses {
        let Clause::Match { optional: false, paths, .. } = clause else { continue };
        for path in paths.iter_mut().filter(|path| path.search.is_none()) {
            for (edge, _) in &mut path.hops {
                if let Some(Quant::Range(low, high)) = edge.quant
                    && low < high
                {
                    edge.quant = Some(Quant::Range(low, high - 1));
                    return Some(result);
                }
            }
        }
    }
    None
}

/// The last OPTIONAL MATCH without its OPTIONAL.
fn require_optional(linear: &Linear) -> Option<Linear> {
    let mut result = linear.clone();
    let clause = result.clauses.iter_mut().rfind(|clause| matches!(clause, Clause::Match { optional: true, .. }))?;
    if let Clause::Match { optional, .. } = clause {
        *optional = false;
    }
    Some(result)
}

/// The result without its paging.
fn drop_limit(linear: &Linear) -> Option<Linear> {
    let mut result = linear.clone();
    let Tail::Return(ret) = &mut result.tail else { return None };
    if ret.limit.is_none() && ret.offset.is_none() {
        return None;
    }
    ret.limit = None;
    ret.offset = None;
    Some(result)
}

// ------------------------------------------------------------------------- equivalent expressions

/// Rewrites every expression of the query's filters, LETs and RETURN, inner ones first, wherever `change` applies;
/// None if it applies nowhere. ORDER BY and GROUP BY name columns and stay as they are.
fn everywhere(linear: &Linear, change: &dyn Fn(&Expr) -> Option<Expr>) -> Option<Linear> {
    let mut result = linear.clone();
    let mut changed = false;
    let mut visit = |expr: &mut Expr| changed |= rewrite_expr(expr, change);
    for clause in &mut result.clauses {
        match clause {
            Clause::Match { filter: Some(filter), .. } | Clause::Filter(filter) => visit(filter),
            Clause::Let(bindings) => bindings.iter_mut().for_each(|(_, value)| visit(value)),
            _ => {}
        }
    }
    if let Tail::Return(Return { items: ReturnItems::Items(items), .. }) = &mut result.tail {
        items.iter_mut().for_each(|(expr, _)| visit(expr));
    }
    changed.then_some(result)
}

/// Rewrites each filter of the query as a whole.
fn predicates(linear: &Linear, change: &dyn Fn(Expr) -> Option<Expr>) -> Option<Linear> {
    let mut result = linear.clone();
    let mut changed = false;
    for clause in &mut result.clauses {
        if let Clause::Match { filter: Some(filter), .. } | Clause::Filter(filter) = clause
            && let Some(other) = change(filter.clone())
        {
            *filter = other;
            changed = true;
        }
    }
    changed.then_some(result)
}

fn rewrite_expr(expr: &mut Expr, change: &dyn Fn(&Expr) -> Option<Expr>) -> bool {
    let mut changed = false;
    let mut visit = |inner: &mut Expr| changed |= rewrite_expr(inner, change);
    match expr {
        Expr::Bin(_, left, right) => {
            visit(left);
            visit(right);
        }
        Expr::Not(inner) | Expr::Neg(inner) | Expr::IsNull(inner, _) | Expr::Cast(inner, _) | Expr::Normalized(inner, _) => visit(inner),
        Expr::Func(_, args) | Expr::List(args) => args.iter_mut().for_each(visit),
        Expr::Agg { arg: Some(arg), .. } => visit(arg),
        Expr::Case(arms, otherwise) => {
            for (when, then) in arms {
                visit(when);
                visit(then);
            }
            if let Some(otherwise) = otherwise {
                visit(otherwise);
            }
        }
        // IS TYPED asks about the expression's own type, which a rewrite may widen.
        _ => {}
    }
    if let Some(other) = change(expr) {
        *expr = other;
        return true;
    }
    changed
}

fn property(expr: &Expr) -> bool {
    matches!(expr, Expr::Prop(..))
}

/// p as a CASE that asks for p.
fn case_of(predicate: Expr) -> Expr {
    let value = |value: bool| Expr::Lit(Lit::Bool(value));
    Expr::Case(vec![(predicate.clone(), value(true))], Some(Box::new(value(false))))
}

/// e as `CASE WHEN e IS NULL THEN e ELSE e END`.
fn same_branch(expr: &Expr) -> Expr {
    Expr::Case(vec![(expr.clone().null_test(), expr.clone())], Some(Box::new(expr.clone())))
}

/// `a AND b` as `NOT (NOT a OR NOT b)`, and the other way round.
fn de_morgan(expr: &Expr) -> Option<Expr> {
    match expr {
        Expr::Bin(op @ (BinOp::And | BinOp::Or), left, right) => {
            let other = if *op == BinOp::And { BinOp::Or } else { BinOp::And };
            Some(Expr::bin(other, (**left).clone().negate(), (**right).clone().negate()).negate())
        }
        _ => None,
    }
}

/// `a < b` as `b > a`.
fn flip(expr: &Expr) -> Option<Expr> {
    let Expr::Bin(op, left, right) = expr else { return None };
    let flipped = match op {
        BinOp::Eq => BinOp::Eq,
        BinOp::Ne => BinOp::Ne,
        BinOp::Lt => BinOp::Gt,
        BinOp::Le => BinOp::Ge,
        BinOp::Gt => BinOp::Lt,
        BinOp::Ge => BinOp::Le,
        _ => return None,
    };
    Some(Expr::bin(flipped, (**right).clone(), (**left).clone()))
}

/// `a < b` as `NOT (a >= b)`.
fn negated_comparison(expr: &Expr) -> Option<Expr> {
    let Expr::Bin(op, left, right) = expr else { return None };
    let opposite = match op {
        BinOp::Eq => BinOp::Ne,
        BinOp::Ne => BinOp::Eq,
        BinOp::Lt => BinOp::Ge,
        BinOp::Le => BinOp::Gt,
        BinOp::Gt => BinOp::Le,
        BinOp::Ge => BinOp::Lt,
        _ => return None,
    };
    Some(Expr::Bin(opposite, left.clone(), right.clone()).negate())
}

fn expand_xor(expr: &Expr) -> Option<Expr> {
    let Expr::Bin(BinOp::Xor, a, b) = expr else { return None };
    let (a, b) = ((**a).clone(), (**b).clone());
    Some(Expr::bin(BinOp::Or, Expr::bin(BinOp::And, a.clone(), b.clone().negate()), Expr::bin(BinOp::And, a.negate(), b)))
}

/// An INT64 property as itself plus zero.
fn plus_zero(expr: &Expr, schema: &Schema) -> Option<Expr> {
    match expr {
        Expr::Prop(_, name) if schema.property_type(name) == Some(Ty::Int) => Some(Expr::bin(BinOp::Add, expr.clone(), Expr::Lit(Lit::Int(0)))),
        _ => None,
    }
}

/// p AND something always true of a property p reads, or p OR something never true of it.
fn tautology(predicate: Expr, always: bool) -> Option<Expr> {
    fn first(expr: &Expr) -> Option<Expr> {
        match expr {
            Expr::Prop(..) => Some(expr.clone()),
            Expr::Bin(_, left, right) => first(left).or_else(|| first(right)),
            Expr::Not(inner) | Expr::Neg(inner) | Expr::IsNull(inner, _) => first(inner),
            Expr::Func(_, args) => args.iter().find_map(first),
            _ => None,
        }
    }
    let read = first(&predicate)?;
    let itself = |op| Expr::bin(op, read.clone(), read.clone());
    Some(if always {
        Expr::bin(BinOp::And, predicate, Expr::bin(BinOp::Or, itself(BinOp::Eq), read.clone().null_test()))
    } else {
        Expr::bin(BinOp::Or, predicate, Expr::bin(BinOp::And, itself(BinOp::Ne), Expr::IsNull(Box::new(read.clone()), true)))
    })
}

// ------------------------------------------------------------------------- equivalent patterns

/// The variable names a query binds or reads, so a fresh name collides with none.
fn names(linear: &Linear) -> Vec<String> {
    fn path(path: &PathPat, out: &mut Vec<String>) {
        out.extend(path.var.clone());
        out.extend(path.start.var.clone());
        for (edge, node) in &path.hops {
            out.extend(edge.var.clone());
            out.extend(node.var.clone());
        }
    }
    let mut out = Vec::new();
    for clause in &linear.clauses {
        match clause {
            Clause::Match { paths, .. } | Clause::Insert(paths) => paths.iter().for_each(|each| path(each, &mut out)),
            Clause::Let(bindings) => out.extend(bindings.iter().map(|(name, _)| name.clone())),
            Clause::For { var, position, .. } => {
                out.push(var.clone());
                out.extend(position.as_ref().map(|(_, name)| name.clone()));
            }
            _ => {}
        }
    }
    out
}

fn fresh(linear: &Linear, taken: &mut Vec<String>) -> String {
    let all = names(linear);
    let name = (0..).map(|index| format!("zz{index}")).find(|name| !all.contains(name) && !taken.contains(name)).unwrap();
    taken.push(name.clone());
    name
}

/// RETURN * lists every variable, so a rewrite that names an anonymous element would add a column.
fn star(linear: &Linear) -> bool {
    matches!(&linear.tail, Tail::Return(Return { items: ReturnItems::Star, .. }))
}

/// A path of two edges or more, split at a node into two paths of the same MATCH that share it:
/// `(a)-[]->(b)-[]->(c)` as `(a)-[]->(b), (b)-[]->(c)`. Both match modes treat the paths of one MATCH as one
/// pattern, so neither which edges may repeat nor the bindings change.
pub fn split_path(linear: &Linear) -> Option<Linear> {
    let mut result = linear.clone();
    let mut taken = Vec::new();
    for clause in &mut result.clauses {
        let Clause::Match { paths, .. } = clause else { continue };
        let Some(index) = paths.iter().position(|path| path.hops.len() >= 2 && path.var.is_none() && path.search.is_none() && path.mode.is_none()) else {
            continue;
        };
        let path = &mut paths[index];
        let middle = path.hops.len() / 2;
        let join = &mut path.hops[middle - 1].1;
        if join.var.is_none() {
            if star(linear) {
                return None;
            }
            join.var = Some(fresh(linear, &mut taken));
        }
        let start = NodePat { var: join.var.clone(), ..Default::default() };
        let rest = path.hops.split_off(middle);
        paths.insert(index + 1, PathPat { var: None, search: None, mode: None, start, hops: rest });
        return Some(result);
    }
    None
}

/// The first MATCH with a property map or an element's own WHERE, with those written in the MATCH's WHERE:
/// `(n:A {p: 1})` as `(n:A) WHERE n.p = 1`. Quantified edges are left alone: their map holds for each edge.
pub fn inline_filter(linear: &Linear) -> Option<Linear> {
    fn take(
        var: &mut Option<String>,
        props: &mut Vec<(String, Expr)>,
        filter: &mut Option<Expr>,
        name: &mut dyn FnMut() -> Option<String>,
        out: &mut Vec<Expr>,
    ) -> bool {
        if props.is_empty() && filter.is_none() {
            return true;
        }
        if var.is_none() {
            match name() {
                Some(fresh) => *var = Some(fresh),
                None => return false,
            }
        }
        let var = var.clone().unwrap();
        for (prop, value) in props.drain(..) {
            out.push(Expr::Bin(BinOp::Eq, Box::new(Expr::Prop(var.clone(), prop)), Box::new(value)));
        }
        out.extend(filter.take());
        true
    }
    let star = star(linear);
    let mut result = linear.clone();
    let mut taken = Vec::new();
    let mut name = || if star { None } else { Some(fresh(linear, &mut taken)) };
    for clause in &mut result.clauses {
        let Clause::Match { paths, filter, .. } = clause else { continue };
        let mut conditions = Vec::new();
        for path in paths.iter_mut() {
            let start = &mut path.start;
            if !take(&mut start.var, &mut start.props, &mut start.filter, &mut name, &mut conditions) {
                return None;
            }
            for (edge, node) in path.hops.iter_mut() {
                if edge.quant.is_none() && !take(&mut edge.var, &mut edge.props, &mut edge.filter, &mut name, &mut conditions) {
                    return None;
                }
                if !take(&mut node.var, &mut node.props, &mut node.filter, &mut name, &mut conditions) {
                    return None;
                }
            }
        }
        if conditions.is_empty() {
            continue;
        }
        let mut condition = conditions.into_iter().reduce(|left, right| Expr::Bin(BinOp::And, Box::new(left), Box::new(right))).unwrap();
        if let Some(existing) = filter.take() {
            condition = Expr::Bin(BinOp::And, Box::new(existing), Box::new(condition));
        }
        *filter = Some(condition);
        return Some(result);
    }
    None
}

/// A MATCH with a path to a named node, with that node again as a pattern of its own: `MATCH (a)-[]->(b)` as
/// `MATCH (a)-[]->(b), (a)`. A node pattern binds no edge, so it only joins on what is bound.
pub fn redundant_node(linear: &Linear) -> Option<Linear> {
    let mut result = linear.clone();
    for clause in &mut result.clauses {
        let Clause::Match { paths, .. } = clause else { continue };
        let named = paths
            .iter()
            .filter(|path| !path.hops.is_empty())
            .find_map(|path| std::iter::once(&path.start).chain(path.hops.iter().map(|(_, node)| node)).find_map(|node| node.var.clone()));
        if let Some(var) = named {
            paths.push(PathPat { var: None, search: None, mode: None, start: NodePat { var: Some(var), ..Default::default() }, hops: vec![] });
            return Some(result);
        }
    }
    None
}

/// Whether the clauses from `index` on produce rows from each input row independently, so the count of the
/// whole is the sum over any split of the rows coming in: no paging, no aggregation, no subquery.
fn row_wise(clauses: &[Clause]) -> bool {
    clauses.iter().all(|clause| match clause {
        Clause::OrderPage { offset, limit, .. } => offset.is_none() && limit.is_none(),
        Clause::Let(bindings) => !bindings.iter().any(|(_, value)| contains_aggregate(value)),
        Clause::Call { .. } | Clause::Insert(_) | Clause::Set(_) | Clause::Remove(_) | Clause::Delete { .. } => false,
        _ => true,
    })
}

/// A bounded quantifier `{low,high}` as one query per length `{k}`: the lengths split the bindings, so their
/// counts add up to the whole's. Not under OPTIONAL MATCH, whose empty match is a row of its own.
pub fn unroll(linear: &Linear) -> Option<Vec<Linear>> {
    for (index, clause) in linear.clauses.iter().enumerate() {
        let Clause::Match { optional: false, paths, .. } = clause else { continue };
        if !row_wise(&linear.clauses[index + 1..]) {
            return None;
        }
        for (path_index, path) in paths.iter().enumerate() {
            if path.search.is_some() {
                continue;
            }
            for (hop, (edge, _)) in path.hops.iter().enumerate() {
                let Some(Quant::Range(low, high)) = edge.quant else { continue };
                if high < low || high - low > 4 {
                    continue;
                }
                let parts = (low..=high)
                    .map(|length| {
                        let mut part = linear.clone();
                        if let Clause::Match { paths, .. } = &mut part.clauses[index] {
                            paths[path_index].hops[hop].0.quant = Some(Quant::Fixed(length));
                        }
                        part
                    })
                    .collect();
                return Some(parts);
            }
        }
    }
    None
}

/// NoREC: `MATCH ... WHERE p` counted, against the same clauses without the filter and
/// `RETURN count(CASE WHEN p THEN 1 END)`, which an optimizer cannot push down or answer from an index.
pub fn norec(linear: &Linear) -> Option<Linear> {
    let index = linear.clauses.iter().rposition(|clause| match clause {
        Clause::Match { optional: false, filter: Some(filter), .. } | Clause::Filter(filter) => !contains_aggregate(filter),
        _ => false,
    })?;
    if !row_wise(&linear.clauses[index + 1..]) {
        return None;
    }
    let mut clauses = linear.clauses.clone();
    let predicate = match &mut clauses[index] {
        Clause::Match { filter, .. } => filter.take().unwrap(),
        Clause::Filter(filter) => {
            let predicate = filter.clone();
            clauses.remove(index);
            predicate
        }
        _ => unreachable!(),
    };
    let counted = Expr::Case(vec![(predicate, Expr::Lit(Lit::Int(1)))], None);
    Some(Linear { clauses, tail: Tail::Return(Return::of(vec![Expr::agg("count", Some(counted))])) })
}

/// Each label expression with `A|A` and `A&A` written `A`; None if the query has none.
pub fn idempotent_labels(original: &Query) -> Option<Query> {
    fn same(left: &LabelExpr, right: &LabelExpr) -> bool {
        match (left, right) {
            (LabelExpr::Name(a), LabelExpr::Name(b)) => a == b,
            (LabelExpr::Wildcard, LabelExpr::Wildcard) => true,
            (LabelExpr::Not(a), LabelExpr::Not(b)) => same(a, b),
            (LabelExpr::And(a, b), LabelExpr::And(c, d)) | (LabelExpr::Or(a, b), LabelExpr::Or(c, d)) => same(a, c) && same(b, d),
            _ => false,
        }
    }
    fn label(expr: &mut LabelExpr) -> bool {
        match expr {
            LabelExpr::And(left, right) | LabelExpr::Or(left, right) => {
                if same(left, right) {
                    let mut kept = (**left).clone();
                    label(&mut kept);
                    *expr = kept;
                    true
                } else {
                    label(left) | label(right)
                }
            }
            LabelExpr::Not(inner) => label(inner),
            _ => false,
        }
    }
    fn path(path: &mut PathPat) -> bool {
        let mut changed = path.start.label.as_mut().is_some_and(label);
        for (edge, node) in &mut path.hops {
            changed |= edge.label.as_mut().is_some_and(label);
            changed |= node.label.as_mut().is_some_and(label);
        }
        changed
    }
    fn linear(linear: &mut Linear) -> bool {
        let mut changed = false;
        for clause in &mut linear.clauses {
            match clause {
                Clause::Match { paths, .. } => {
                    for each in paths.iter_mut() {
                        changed |= path(each);
                    }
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
