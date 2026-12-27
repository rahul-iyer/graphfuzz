//! Shrinks a failure as a whole: the query, then the data it runs on, then the schema, and the query once more,
//! keeping each step only while the engine still fails the same way. What is left is a reproducer a person can
//! read: a few nodes and edges, and one short query.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::ast::*;
use crate::check::{Checker, Slot, Verdict, same_failure};
use crate::generate::Generated;
use crate::reduce;
use crate::rewrite::{self, Context};
use crate::schema::{Fixture, Schema};

/// A failing case with everything it needs to fail again.
#[derive(Clone)]
pub struct Failure {
    pub generated: Generated,
    pub verdict: Verdict,
    /// The schema and its data.
    pub schema: Schema,
    /// Whether time ran out before the query was fully reduced.
    pub cut_short: bool,
}

/// Whether judging the verdict again takes the reference engine too.
pub fn needs_reference(verdict: &Verdict) -> bool {
    matches!(
        verdict,
        Verdict::Mismatch { .. }
            | Verdict::MatchMode { .. }
            | Verdict::ReferenceWrong { .. }
            | Verdict::TargetRejects { .. }
            | Verdict::ReferenceRejects { .. }
    )
}

/// The smallest set of `items` for which `fails` still holds, by delta debugging: whole chunks go first, then
/// smaller ones.
pub fn ddmin<T: Clone>(items: Vec<T>, mut fails: impl FnMut(&[T]) -> bool) -> Vec<T> {
    let mut items = items;
    if !items.is_empty() && fails(&[]) {
        return vec![];
    }
    let mut chunk = items.len().div_ceil(2);
    while chunk > 0 && !items.is_empty() {
        let mut start = 0;
        let mut removed = false;
        while start < items.len() {
            let end = (start + chunk).min(items.len());
            let kept: Vec<T> = items[..start].iter().chain(&items[end..]).cloned().collect();
            if fails(&kept) {
                items = kept;
                removed = true;
            } else {
                start = end;
            }
        }
        if chunk == 1 && !removed {
            break;
        }
        chunk = if chunk == 1 { 1 } else { chunk.div_ceil(2) };
    }
    items
}

/// Turns a contradiction between a query and its rewrite into the wrong answer to one of the rewrite's queries, if the
/// data tells that it is wrong: a shorter failure, and the same one whichever oracle came upon it.
pub fn blame(checker: &mut Checker, target: usize, failure: &mut Failure, limit: Duration) {
    let started = Instant::now();
    let Verdict::Metamorphic { oracle, .. } = &failure.verdict else { return };
    if failure.generated.mutation || failure.schema.graph.is_none() {
        return;
    }
    let context = Context { schema: &failure.schema, different_edges: checker.slots[target].different_edges, partition: failure.generated.partition.as_ref() };
    let wrong = Verdict::Metamorphic { oracle: "ground_truth".to_string(), variant: String::new(), detail: String::new(), expected: vec![], actual: vec![] };
    // One side of a set operation is shorter still, and reducing one side alone would change the types it combines.
    fn sides(query: Query, found: &mut Vec<Query>) {
        if let Query::Composite(left, _, right) = &query {
            sides((**left).clone(), found);
            sides((**right).clone(), found);
        }
        found.push(query);
    }
    let mut parts = Vec::new();
    for rewrite in rewrite::rewrites(&failure.generated.query, &context).into_iter().filter(|rewrite| rewrite.oracle == oracle) {
        rewrite.parts.into_iter().for_each(|part| sides(part, &mut parts));
    }
    for part in parts {
        if started.elapsed() > limit {
            return;
        }
        let candidate = Generated::of(vec![part], None);
        if let Ok(verdict) = checker.check_one(target, &candidate, &wrong)
            && matches!(&verdict, Verdict::Metamorphic { oracle, .. } if oracle == "ground_truth")
        {
            failure.generated = candidate;
            failure.verdict = verdict;
            return;
        }
    }
}

/// Reduces the case's statements and partitioning predicate on the data the engine holds.
pub fn reduce_query(checker: &mut Checker, target: usize, failure: &mut Failure, budget: usize, limit: Duration) {
    let started = Instant::now();
    let mut fails = |candidate: &Generated| {
        started.elapsed() < limit
            && match checker.check_one(target, candidate, &failure.verdict) {
                Ok(verdict) => same_failure(&failure.verdict, &verdict),
                Err(_) => false,
            }
    };
    let mut current = failure.generated.clone();
    // Fewer statements first.
    if !current.steps.is_empty() {
        let statements: Vec<Query> = current.all().cloned().collect();
        let fewer = ddmin(statements, |statements| !statements.is_empty() && fails(&Generated::of(statements.to_vec(), None)));
        current = Generated::of(fewer, None);
    }
    let count = 1 + current.steps.len();
    for index in 0..count {
        let statements: Vec<Query> = current.all().cloned().collect();
        let partition = current.partition.clone();
        let with = |query: &Query| {
            let mut statements = statements.clone();
            statements[index] = query.clone();
            Generated::of(statements, partition.clone())
        };
        let reduced = reduce::reduce(&statements[index], budget / count, |candidate| fails(&with(candidate)));
        current = with(&reduced);
    }
    // An oracle that partitions by a predicate has that to shrink too.
    if let Some(predicate) = current.partition.clone() {
        let with = |partition: Option<Expr>| Generated { partition, ..current.clone() };
        let reduced =
            if fails(&with(None)) { None } else { Some(reduce::reduce_expr(&predicate, budget / 3, |candidate| fails(&with(Some(candidate.clone()))))) };
        current.partition = reduced;
    }
    failure.generated = current;
    failure.cut_short = started.elapsed() >= limit;
}

/// Loads a schema's data into the target, and into the reference if judging needs it.
fn load(slots: &mut [Slot], engines: &[usize], schema: &Schema) -> Result<()> {
    let mut directed = schema.clone();
    directed.edges.retain(|edge| !edge.undirected);
    let mut data = schema.data.clone();
    data.edges.retain(|edge| !edge.undirected);
    let directed = directed.with_fixture(data);
    for &index in engines {
        let profile = slots[index].profile.clone();
        slots[index].engine.setup(&directed, schema, &profile, true)?;
    }
    Ok(())
}

/// Every name a case mentions: labels, properties and variables alike.
fn mentioned(generated: &Generated) -> BTreeSet<String> {
    let text = format!("{:?} {:?}", generated.all().collect::<Vec<_>>(), generated.partition);
    text.split(|c: char| !c.is_alphanumeric() && c != '_').map(String::from).collect()
}

/// Shrinks the data and schema under a reduced query, then the query again. The engines are left holding the
/// shrunken data; the caller loads the original back.
pub fn shrink_data(slots: &mut [Slot], target: usize, reference: Option<usize>, failure: &mut Failure, limit: Duration, budget: usize) {
    let variants = matches!(&failure.verdict, Verdict::Metamorphic { oracle, .. } if oracle.contains("plan:"));
    slots[target].engine.load_only(Some(variants));
    shrink_loaded(slots, target, reference, failure, limit, budget);
    slots[target].engine.load_only(None);
}

fn shrink_loaded(slots: &mut [Slot], target: usize, reference: Option<usize>, failure: &mut Failure, limit: Duration, budget: usize) {
    let started = Instant::now();
    let engines: Vec<usize> = std::iter::once(target).chain(reference).collect();
    let attempt = |slots: &mut [Slot], generated: &Generated, schema: &Schema, verdict: &Verdict| -> Option<Verdict> {
        if started.elapsed() > limit {
            return None;
        }
        load(slots, &engines, schema).ok()?;
        let verdict_now = Checker { slots, reference, schema }.check_one(target, generated, verdict).ok()?;
        same_failure(verdict, &verdict_now).then_some(verdict_now)
    };
    let verdict = failure.verdict.clone();
    let generated = failure.generated.clone();
    let mut base = failure.schema.clone();
    let fails = |slots: &mut [Slot], schema: &Schema| attempt(slots, &generated, schema, &verdict).is_some();
    let names = mentioned(&generated);
    let used = |name: &str| names.contains(name);
    let without = |schema: &Schema, gone: &dyn Fn(&str) -> bool| {
        let mut smaller = schema.clone();
        let mut data = schema.data.clone();
        smaller.nodes.iter_mut().for_each(|node| node.props.retain(|prop| prop.name == "id" || !gone(prop.name)));
        smaller.edges.iter_mut().for_each(|edge| edge.props.retain(|prop| !gone(prop.name)));
        data.nodes.iter_mut().for_each(|node| node.props.retain(|(name, _)| *name == "id" || !gone(name)));
        data.edges.iter_mut().for_each(|edge| edge.props.retain(|(name, _)| !gone(name)));
        smaller.with_fixture(data)
    };
    // Often the properties the query does not name do not matter, and loading is quicker without them.
    let bare = without(&base, &|name| !used(name));
    let bare_fails = fails(slots, &bare);
    if bare_fails {
        base = bare;
    }
    let data = base.data.clone();
    let edges = ddmin(data.edges.clone(), |edges| fails(slots, &base.clone().with_fixture(Fixture { nodes: data.nodes.clone(), edges: edges.to_vec() })));
    let nodes = ddmin(data.nodes.clone(), |nodes| {
        // An edge needs both of its nodes.
        let held = |end: &(&'static str, i64)| nodes.iter().any(|node| (node.label, node.id()) == *end);
        edges.iter().all(|edge| held(&edge.source) && held(&edge.target))
            && fails(slots, &base.clone().with_fixture(Fixture { nodes: nodes.to_vec(), edges: edges.clone() }))
    });
    let mut schema = base.with_fixture(Fixture { nodes, edges });

    // Types with no data that the query does not name.
    let mut pruned = schema.clone();
    let holds_edges = |schema: &Schema, label: &str| schema.data.edges.iter().any(|edge| edge.label == label);
    pruned.edges.retain(|edge| used(edge.label) || holds_edges(&schema, edge.label));
    let ends: BTreeSet<&str> = pruned.edges.iter().flat_map(|edge| [edge.source, edge.target]).collect();
    pruned.nodes.retain(|node| used(node.label) || ends.contains(node.label) || schema.data.nodes.iter().any(|other| other.label == node.label));
    let pruned = pruned.clone().with_fixture(pruned.data.clone());
    if !pruned.nodes.is_empty() && fails(slots, &pruned) {
        schema = pruned;
    }
    if !bare_fails {
        let all: BTreeSet<&str> =
            schema.nodes.iter().flat_map(|node| &node.props).chain(schema.edges.iter().flat_map(|edge| &edge.props)).map(|prop| prop.name).collect();
        let kept = ddmin(all.into_iter().collect(), |kept| fails(slots, &without(&schema, &|name| !kept.contains(&name))));
        schema = without(&schema, &|name| !kept.contains(&name));
    }
    let mut unlabeled = schema.clone();
    unlabeled.nodes.iter_mut().for_each(|node| node.extra.retain(|label| used(label)));
    let unlabeled = unlabeled.clone().with_fixture(unlabeled.data.clone());
    if fails(slots, &unlabeled) {
        schema = unlabeled;
    }

    // Judge the result once more: the rows it reports are of this data. If time ran out, the original stands.
    if load(slots, &engines, &schema).is_err() {
        return;
    }
    let judge = |slots: &mut [Slot], generated: &Generated| {
        Checker { slots, reference, schema: &schema }.check_one(target, generated, &verdict).ok().filter(|now| same_failure(&verdict, now))
    };
    let Some(now) = judge(slots, &generated) else { return };
    let mut smaller = Failure { generated: generated.clone(), verdict: now, schema: schema.clone(), cut_short: failure.cut_short };
    reduce_query(
        &mut Checker { slots: &mut *slots, reference, schema: &schema },
        target,
        &mut smaller,
        budget,
        limit.saturating_sub(started.elapsed()).max(Duration::from_secs(2)),
    );
    if let Some(now) = judge(slots, &smaller.generated) {
        smaller.verdict = now;
    } else {
        smaller.generated = generated;
    }
    *failure = smaller;
}
