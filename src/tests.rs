//! Tests that need no engine: rendering, the oracles' rewrites, failure matching, value normalization,
//! the generator's determinism, and the bundled grammars.

use std::collections::BTreeSet;
use std::path::Path;

use crate::ast::*;
use crate::check::{Verdict, repeatable, same_failure, signature};
use crate::config::Weights;
use crate::generate::{Config, Gen};
use crate::profile::Profile;
use crate::render;
use crate::rewrite::idempotent_labels;
use crate::schema::SchemaConfig;
use crate::value::{Val, canonical_temporal, multiset};

fn node(var: &str, label: Option<LabelExpr>) -> NodePat {
    NodePat { var: Some(var.to_string()), label, props: vec![], filter: None }
}

fn edge(label: Option<LabelExpr>) -> EdgePat {
    EdgePat { var: None, label, dir: Dir::Right, quant: None, props: vec![], filter: None }
}

fn name(label: &str) -> LabelExpr {
    LabelExpr::Name(label.to_string())
}

/// MATCH over `paths`, RETURN count(*) AS c0.
fn counting(paths: Vec<PathPat>) -> Query {
    Query::Linear(Linear {
        clauses: vec![Clause::Match { optional: false, mode: None, paths, filter: None }],
        tail: Tail::Return(Return {
            distinct: false,
            items: ReturnItems::Items(vec![(Expr::Agg { name: "count".to_string(), distinct: false, arg: None }, Some("c0".to_string()))]),
            group_by: vec![],
            order: vec![],
            offset: None,
            limit: None,
        }),
    })
}

fn path(start: NodePat, hops: Vec<(EdgePat, NodePat)>) -> PathPat {
    PathPat { var: None, search: None, mode: None, start, hops }
}

fn profile(name: &str) -> Profile {
    Profile::load(name, Path::new("."), &[], &[], None).unwrap()
}

fn mismatch(target_rows: usize, reference_rows: usize) -> Verdict {
    Verdict::Mismatch { target: vec![], reference: vec![], target_rows, reference_rows, cause: None }
}

#[test]
fn renders_one_query_in_each_dialect() {
    let query = counting(vec![path(node("a", Some(name("Person"))), vec![(edge(Some(name("KNOWS"))), node("b", None))])]);
    assert_eq!(render::gql(&query), "MATCH (a:Person)-[:KNOWS]->(b) RETURN count(*) AS c0");
    assert_eq!(render::render(&query, &profile("cypher25")), "CYPHER 25 MATCH (a:Person)-[:KNOWS]->(b) RETURN count(*) AS c0");
    assert!(render::render(&query, &profile("opencypher")).contains("MATCH (a:Person)-[:KNOWS]->(b)"));
}

#[test]
fn idempotent_labels_drop_duplicate_disjuncts() {
    let doubled = LabelExpr::Or(Box::new(name("KNOWS")), Box::new(name("KNOWS")));
    let query = counting(vec![path(node("a", None), vec![(edge(Some(doubled)), node("b", None))])]);
    let simpler = idempotent_labels(&query).expect("A|A is rewritten");
    assert_eq!(render::gql(&simpler), "MATCH (a)-[:KNOWS]->(b) RETURN count(*) AS c0");

    let distinct = LabelExpr::Or(Box::new(name("KNOWS")), Box::new(name("LIVES_IN")));
    let query = counting(vec![path(node("a", None), vec![(edge(Some(distinct)), node("b", None))])]);
    assert!(idempotent_labels(&query).is_none(), "A|B is left alone");
}

#[test]
fn repeatable_marks_only_matches_that_can_reuse_an_edge() {
    let one_hop = counting(vec![path(node("a", None), vec![(edge(None), node("b", None))])]);
    assert!(repeatable(&one_hop).is_none());

    let two_paths = counting(vec![path(node("a", None), vec![(edge(None), node("b", None))]), path(node("a", None), vec![(edge(None), node("c", None))])]);
    let variant = repeatable(&two_paths).expect("two edges in one MATCH");
    assert!(render::render(&variant, &profile("cypher25")).starts_with("CYPHER 25 MATCH REPEATABLE ELEMENTS "));
}

#[test]
fn reductions_keep_the_shape_of_a_mismatch() {
    assert!(same_failure(&mismatch(3, 1), &mismatch(41, 40)), "more rows than the reference, both times");
    assert!(!same_failure(&mismatch(3, 1), &mismatch(1, 3)), "the other side has more rows");
    assert!(!same_failure(&mismatch(1, 0), &mismatch(2, 1)), "the reference stopped being empty");
    assert!(!same_failure(&mismatch(406, 338), &Verdict::MatchMode { target_rows: 406, reference_rows: 338 }));
}

#[test]
fn error_signatures_ignore_names_and_numbers() {
    let a = signature("Binder Error: GQL binding variable 'n12' is not defined at line 3");
    let b = signature("Binder Error: GQL binding variable 'x7' is not defined at line 40");
    assert_eq!(a, b);
    assert_ne!(a, signature("Binder Error: GQL comparison operands must be scalar values"));
}

#[test]
fn values_normalize_across_engines() {
    // Seven significant digits, since Neo4j's JSON rounds doubles.
    assert_eq!(Val::Num(0.1 + 0.2).key(), Val::Num(0.3).key());
    assert_eq!(Val::Num(2.0).key(), "2");
    // Rows compare as multisets, and list order inside a value does not matter.
    let rows = vec![vec![Val::Num(1.0)], vec![Val::List(vec![Val::Num(2.0), Val::Num(1.0)])]];
    let reversed = vec![vec![Val::List(vec![Val::Num(1.0), Val::Num(2.0)])], vec![Val::Num(1.0)]];
    assert_eq!(multiset(&rows), multiset(&reversed));
    // Datetimes compare in UTC, whatever offset an engine writes.
    assert_eq!(canonical_temporal("2021-03-04T06:06:07+01:00"), canonical_temporal("2021-03-04T05:06:07Z"));
    assert_eq!(canonical_temporal("2021-03-04"), Some("2021-03-04".to_string()));
    assert_eq!(canonical_temporal("Ada"), None);
}

#[test]
fn the_generator_repeats_itself_for_a_seed_and_every_dialect_renders_it() {
    let schema = SchemaConfig::social().build(false).unwrap();
    let config = Config { exclude: BTreeSet::new(), undirected: false, isolate: None, weights: Weights::default() };
    let dialects = [profile("cypher25"), profile("opencypher")];
    let queries = |seed| {
        let mut generator = Gen::new(seed, &schema, &config);
        (0..300).map(|_| generator.generate()).collect::<Vec<_>>()
    };
    let first = queries(42);
    let again = queries(42);
    for (left, right) in first.iter().zip(&again) {
        assert_eq!(render::gql(&left.query), render::gql(&right.query));
        for dialect in &dialects {
            render::render(&left.query, dialect);
        }
    }
    let different = queries(43);
    assert!(first.iter().zip(&different).any(|(left, right)| render::gql(&left.query) != render::gql(&right.query)));
}

#[test]
fn the_bundled_grammars_parse() {
    let gql = crate::g4::Grammar::load(Path::new("grammars/gql/GQL.g4")).unwrap();
    assert!(gql.rules.contains_key("gqlProgram"));
    let cypher = crate::g4::Grammar::load(Path::new("grammars/opencypher/Cypher.g4")).unwrap();
    assert!(cypher.rules.contains_key("oC_Cypher"));
}

#[test]
fn isolating_a_feature_leaves_temporal_literals_out() {
    let schema = SchemaConfig::social().build(false).unwrap();
    for (isolate, expect_literals) in [
        ("multi_path", false),
        ("optional_match", false),
        ("insert_node", false),
        ("insert_path", false),
        ("multi_insert", false),
        ("next_set", false),
        ("temporal_literal", true),
    ] {
        let config = Config { exclude: BTreeSet::new(), undirected: false, isolate: Some(isolate.to_string()), weights: Weights::default() };
        let mut generator = Gen::new(7, &schema, &config);
        let with_literals = (0..200).filter(|_| crate::features::of(&generator.generate().query).contains("temporal_literal")).count();
        if expect_literals {
            assert!(with_literals > 0, "isolate:{isolate} should use temporal literals");
        } else {
            assert_eq!(with_literals, 0, "isolate:{isolate} produced temporal literals");
        }
    }
}

#[test]
fn random_schemas_are_valid_and_avoid_keywords() {
    // A name that is a keyword in either grammar breaks an engine's parser; GQL's PRODUCT did.
    let keywords: BTreeSet<String> = ["grammars/gql/GQL.g4", "grammars/opencypher/Cypher.g4"]
        .iter()
        .flat_map(|path| {
            std::fs::read_to_string(path).unwrap().lines().filter_map(|line| line.split(':').next().map(|name| name.trim().to_string())).collect::<Vec<_>>()
        })
        .filter(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_uppercase() || c == '_'))
        .collect();
    for seed in 0..50 {
        let file = crate::config::FileConfig::load_seeded(Some(Path::new("config.yml")), Some(seed)).unwrap();
        let schema = file.schema.build(true).unwrap().with_values(seed);
        assert!(schema.edges.iter().any(|edge| edge.source == edge.target), "seed {seed}: no self-loop edge type");
        let names = schema
            .nodes
            .iter()
            .map(|node| node.label)
            .chain(schema.edges.iter().map(|edge| edge.label))
            .chain(schema.nodes.iter().flat_map(|node| node.props.iter().map(|prop| prop.name)))
            .chain(schema.edges.iter().flat_map(|edge| edge.props.iter().map(|prop| prop.name)));
        for name in names {
            assert!(!keywords.contains(&name.to_uppercase()), "seed {seed}: {name} is a keyword");
        }
        assert!(!schema.values.is_empty());
    }
}

/// Three P nodes (1 has no age) and K edges 1->1 (a self-loop), 1->2, 2->3.
fn tiny_graph() -> crate::truth::Graph {
    use crate::schema::{Fixture, FixtureEdge, FixtureNode};
    let node = |id: i64, age: Option<i64>| {
        let mut props = vec![("id", Lit::Int(id))];
        props.extend(age.map(|age| ("age", Lit::Int(age))));
        FixtureNode { label: "P", props }
    };
    let edge = |from: i64, to: i64| FixtureEdge { label: "K", source: ("P", from), target: ("P", to), undirected: false, props: vec![] };
    let fixture = Fixture { nodes: vec![node(1, None), node(2, Some(20)), node(3, Some(30))], edges: vec![edge(1, 1), edge(1, 2), edge(2, 3)] };
    let mut schema = SchemaConfig::social().build(false).unwrap();
    let int = |name, required| crate::schema::Prop { name, ty: crate::schema::Ty::Int, required };
    schema.nodes = vec![crate::schema::NodeType { label: "P", extra: vec![], props: vec![int("id", true), int("age", false)], count: 3 }];
    schema.edges.clear();
    crate::truth::Graph::new(&fixture, &schema).unwrap()
}

fn clauses(query: Query) -> Vec<Clause> {
    match query {
        Query::Linear(linear) => linear.clauses,
        _ => unreachable!(),
    }
}

fn hop(dir: Dir, quant: Option<Quant>, to: NodePat) -> (EdgePat, NodePat) {
    (EdgePat { var: None, label: Some(name("K")), dir, quant, props: vec![], filter: None }, to)
}

#[test]
fn ground_truth_counts_bindings() {
    let graph = tiny_graph();
    let count = |paths: Vec<PathPat>, different: bool| graph.count(&clauses(counting(paths)), different);
    let one = |dir| vec![path(node("a", None), vec![hop(dir, None, node("b", None))])];
    assert_eq!(count(one(Dir::Right), true), Some(3));
    assert_eq!(count(one(Dir::Left), true), Some(3));
    // The self-loop is one binding either way; the other two edges are two each.
    assert_eq!(count(one(Dir::Any), true), Some(5));
    // A node variable used twice: only the self-loop.
    assert_eq!(count(vec![path(node("a", None), vec![hop(Dir::Right, None, node("a", None))])], false), Some(1));
    // Two hops: 1->1->1 uses the self-loop twice, which only REPEATABLE ELEMENTS allows.
    let two = vec![path(node("a", None), vec![hop(Dir::Right, None, node("b", None)), hop(Dir::Right, None, node("c", None))])];
    assert_eq!(count(two.clone(), false), Some(3));
    assert_eq!(count(two, true), Some(2));
    // K|K is K.
    let or = LabelExpr::Or(Box::new(name("K")), Box::new(name("K")));
    let mut doubled = one(Dir::Right);
    doubled[0].hops[0].0.label = Some(or);
    assert_eq!(count(doubled, true), Some(3));
    // {1,2}: 3 walks of one edge and 3 of two, or 2 of two without repeating the self-loop.
    let quantified = vec![path(node("a", None), vec![hop(Dir::Right, Some(Quant::Range(1, 2)), node("b", None))])];
    assert_eq!(count(quantified.clone(), false), Some(6));
    assert_eq!(count(quantified, true), Some(5));
}

#[test]
fn ground_truth_handles_optional_match_and_nulls() {
    let graph = tiny_graph();
    // Each a with no K edge to node 3 is still one row.
    let b_is_3 = Expr::Bin(BinOp::Eq, Box::new(Expr::Prop("b".to_string(), "id".to_string())), Box::new(Expr::Lit(Lit::Int(3))));
    let optional = vec![
        Clause::Match { optional: false, mode: None, paths: vec![path(node("a", Some(name("P"))), vec![])], filter: None },
        Clause::Match { optional: true, mode: None, paths: vec![path(node("a", None), vec![hop(Dir::Right, None, node("b", None))])], filter: Some(b_is_3) },
    ];
    assert_eq!(graph.count(&optional, true), Some(3));
    // Node 1 has no age: age > 10 is unknown there, so NOT (age > 10) keeps nothing more.
    let older = Expr::Bin(BinOp::Gt, Box::new(Expr::Prop("a".to_string(), "age".to_string())), Box::new(Expr::Lit(Lit::Int(10))));
    let filtered = |condition: Expr| vec![Clause::Match { optional: false, mode: None, paths: vec![path(node("a", None), vec![])], filter: Some(condition) }];
    assert_eq!(graph.count(&filtered(older.clone()), true), Some(2));
    assert_eq!(graph.count(&filtered(Expr::Not(Box::new(older))), true), Some(0));
    assert_eq!(graph.count(&filtered(Expr::IsNull(Box::new(Expr::Prop("a".to_string(), "age".to_string())), false)), true), Some(1));
    // A function it does not model: not counted.
    assert_eq!(graph.count(&filtered(Expr::Func("soundex".to_string(), vec![Expr::Lit(Lit::Int(1))])), true), None);
}

#[test]
fn pattern_rewrites_keep_the_pattern() {
    let two = |quant| {
        let query = counting(vec![path(node("a", None), vec![hop(Dir::Right, None, node("b", None)), hop(Dir::Right, quant, node("c", None))])]);
        match query {
            Query::Linear(linear) => linear,
            _ => unreachable!(),
        }
    };
    let split = crate::rewrite::split_path(&two(None)).unwrap();
    assert_eq!(render::gql(&Query::Linear(split)), "MATCH (a)-[:K]->(b), (b)-[:K]->(c) RETURN count(*) AS c0");
    let parts = crate::rewrite::unroll(&two(Some(Quant::Range(1, 3)))).unwrap();
    let texts: Vec<String> = parts.into_iter().map(|part| render::gql(&Query::Linear(part))).collect();
    assert_eq!(texts[0], "MATCH (a)-[:K]->(b)-[:K]->{1}(c) RETURN count(*) AS c0");
    assert_eq!(texts.len(), 3);
    let redundant = crate::rewrite::redundant_node(&two(None)).unwrap();
    assert!(render::gql(&Query::Linear(redundant)).starts_with("MATCH (a)-[:K]->(b)-[:K]->(c), (a) "));

    let mut filtered = two(None);
    if let Clause::Match { paths, .. } = &mut filtered.clauses[0] {
        paths[0].start.props.push(("age".to_string(), Expr::Lit(Lit::Int(20))));
    }
    let inlined = crate::rewrite::inline_filter(&filtered).unwrap();
    assert_eq!(render::gql(&Query::Linear(inlined)), "MATCH (a)-[:K]->(b)-[:K]->(c) WHERE (a.age = 20) RETURN count(*) AS c0");
    if let Clause::Match { filter, .. } = &mut filtered.clauses[0] {
        *filter = Some(Expr::Bin(BinOp::Gt, Box::new(Expr::Prop("c".to_string(), "age".to_string())), Box::new(Expr::Lit(Lit::Int(1)))));
    }
    let norec = crate::rewrite::norec(&filtered).unwrap();
    assert_eq!(render::gql(&Query::Linear(norec)), "MATCH (a {age: 20})-[:K]->(b)-[:K]->(c) RETURN count(CASE WHEN (c.age > 1) THEN 1 END) AS c0");
}

/// The schemas of some seeds of config.yml, random and adversarial, with their data.
fn seeded(seed: u64) -> crate::schema::Schema {
    let mut config = crate::config::FileConfig::load_seeded(Some(Path::new("config.yml")), Some(seed)).unwrap().schema;
    if config.traits.motifs.is_empty() {
        let mut declared = SchemaConfig::social();
        declared.adversarial = Some(Default::default());
        config = declared.randomized(seed);
    }
    config.build(false).unwrap().with_values(seed)
}

#[test]
fn every_rewrite_keeps_its_relation_on_the_reference_evaluator() {
    use crate::rewrite::{Context, counted, rewrites};
    use std::collections::BTreeMap;
    let mut checked: BTreeMap<&str, usize> = BTreeMap::new();
    let mut modelled = 0;
    let mut total = 0;
    for seed in 0..40 {
        let schema = seeded(seed);
        let graph = schema.graph.as_ref().unwrap();
        let weights = Weights { multipliers: [("quant_range", 2.0), ("label_or", 3.0), ("group_by", 3.0)].into(), ..Weights::default() };
        let config = Config { exclude: BTreeSet::new(), undirected: false, isolate: None, weights };
        let mut generator = Gen::new(seed, &schema, &config);
        for _ in 0..40 {
            let generated = generator.generate();
            for different_edges in [true, false] {
                total += 1;
                let Ok(answer) = graph.answer(&generated.query, different_edges) else { continue };
                modelled += 1;
                let context = Context { schema: &schema, different_edges, partition: generated.partition.as_ref() };
                for rewrite in rewrites(&generated.query, &context) {
                    let original = if rewrite.counted {
                        let Query::Linear(linear) = &generated.query else { unreachable!() };
                        let Ok(answer) = graph.answer(&counted(&linear.clauses), different_edges) else { continue };
                        answer.rows
                    } else {
                        answer.rows.clone()
                    };
                    let parts: Result<Vec<_>, _> = rewrite.parts.iter().map(|part| graph.answer(part, different_edges).map(|answer| answer.rows)).collect();
                    let Ok(parts) = parts else { continue };
                    let derived: Vec<_> = parts.into_iter().flatten().collect();
                    let texts: Vec<String> = rewrite.parts.iter().map(render::gql).collect();
                    assert_ne!(
                        rewrite.relation.holds(&original, &derived),
                        Some(false),
                        "seed {seed}, different_edges {different_edges}, {}: {:?}\n{}\n{}\n{:?}\n{:?}",
                        rewrite.oracle,
                        rewrite.relation,
                        render::gql(&generated.query),
                        texts.join("\n"),
                        multiset(&original).into_iter().take(5).collect::<Vec<_>>(),
                        multiset(&derived).into_iter().take(5).collect::<Vec<_>>()
                    );
                    *checked.entry(rewrite.oracle).or_default() += 1;
                }
            }
        }
    }
    println!("{modelled} of {total} queries modelled; {checked:?}");
    assert!(modelled * 2 > total, "the evaluator answers only {modelled} of {total} queries");
    assert!(checked.len() >= 35, "only {} oracles ran: {checked:?}", checked.len());
}

#[test]
fn printed_queries_parse_back_to_themselves() {
    let schema = seeded(5);
    let config = Config { exclude: BTreeSet::new(), undirected: false, isolate: None, weights: Weights { mutation_share: 0.2, ..Weights::default() } };
    let mut generator = Gen::new(9, &schema, &config);
    for _ in 0..1500 {
        let generated = generator.generate();
        for query in generated.all() {
            let text = render::gql(query);
            let parsed = crate::parse::parse(&text).unwrap_or_else(|error| panic!("{error}\n{text}"));
            // A negated literal comes back as a negative one, so only parentheses may differ.
            let bare = |text: &str| text.replace(['(', ')'], "");
            assert_eq!(bare(&render::gql(&parsed)), bare(&text));
        }
    }
    // Cypher's own spellings.
    let cypher = "CYPHER 25 MATCH (n:Person)-[:KNOWS*1..2]->(m) WHERE n:City AND m.name = 'it\\'s' RETURN toUpper(n.name), collect(m) SKIP 1";
    let query = crate::parse::parse(cypher).unwrap();
    assert_eq!(
        render::gql(&query),
        "MATCH (n:Person)-[:KNOWS]->{1,2}(m) WHERE ((n IS LABELED City) AND (m.name = 'it''s')) RETURN upper(n.name) AS c0, collect_list(m) AS c1 OFFSET 1"
    );
    assert!(crate::parse::parse("MATCH (n) RETURN n ORDER").is_err());
}

/// A wrong count on `MATCH (a:L)-[:E]->(b) WHERE a.id <= limit` over a seed's schema, as a run would report it.
fn found(seed: u64, limit: i64, oracle: &str) -> crate::corpus::Bug {
    let schema = seeded(seed);
    let (source, label) = (schema.edges[0].source, schema.edges[0].label);
    let mut query = counting(vec![path(node("a", Some(name(source))), vec![(edge(Some(name(label))), node("b", None))])]);
    if let Query::Linear(linear) = &mut query
        && let Clause::Match { filter, .. } = &mut linear.clauses[0]
    {
        *filter = Some(Expr::bin(BinOp::Le, Expr::Prop("a".to_string(), "id".to_string()), Expr::Lit(Lit::Int(limit))));
    }
    let verdict = Verdict::Metamorphic {
        oracle: oracle.to_string(),
        variant: render::gql(&query),
        detail: "differs".to_string(),
        expected: vec!["1".to_string()],
        actual: vec!["2".to_string()],
    };
    let failure = crate::shrink::Failure { generated: crate::generate::Generated::of(vec![query.clone()], None), verdict, schema, cut_short: false };
    crate::corpus::Bug::new("engine", &failure, render::gql(&query), String::new(), 1, seed, false)
}

#[test]
fn a_bug_keeps_its_id_whatever_its_names_and_values() {
    let first = found(1, 3, "ternary");
    assert_eq!(first.id, found(2, 40, "ternary").id);
    assert_ne!(first.id, found(1, 3, "ground_truth").id);
    // A named difference is one bug, whichever oracle came upon it.
    assert_eq!(found(1, 3, "ternary@other_match_mode").id, found(2, 3, "ground_truth@other_match_mode").id);
    assert_eq!(crate::corpus::dedup(vec![first.clone(), found(2, 40, "ternary")]).iter().map(|bug| bug.cases).collect::<Vec<_>>(), [2]);
}

#[test]
fn a_baseline_knows_open_bugs_and_reports_the_return_of_fixed_ones() {
    use crate::corpus::{Known, Status, read_dir, write};
    let dir = std::env::temp_dir().join(format!("graphfuzz-corpus-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let bug = found(1, 3, "ternary");
    let file = write(&dir, &bug).unwrap();
    // The file holds all a replay needs.
    let (_, read) = read_dir(&dir).unwrap().remove(0);
    assert_eq!(read.id, bug.id);
    let schema = read.replay.schema().unwrap();
    assert_eq!(schema.data.nodes.len(), seeded(1).data.nodes.len());
    assert_eq!(render::gql(&read.replay.generated().query), render::gql(&bug.replay.statements[0]));

    let known = Known::load(&dir, false).unwrap();
    assert!(known.find(&found(5, 7, "ternary")).is_some());
    assert!(known.find(&found(5, 7, "ground_truth")).is_none());
    std::fs::write(&file, serde_json::to_string(&crate::corpus::Bug { status: Status::Fixed, ..bug.clone() }).unwrap()).unwrap();
    assert!(Known::load(&dir, false).unwrap().find(&bug).is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn plans_with_the_same_operators_have_one_shape() {
    use crate::plan::{Plan, difference, from_indented};
    let plan = |text: &str| Plan::from_json(&serde_json::from_str(text).unwrap(), "op").unwrap();
    let scan = plan(r#"{"op": "Limit@neo4j", "children": [{"op": "Limit", "children": [{"op": "Scan"}]}]}"#);
    assert_eq!(scan.shape(), "Limit(Scan)");
    let seek = plan(r#"{"op": "Limit", "children": [{"op": "Seek"}]}"#);
    assert_eq!(difference(&scan, &seek), "-Limit -Scan +Seek");
    let lines = ["Results", "    Join | a", "        Scan | b", "        Scan | c"].map(String::from);
    assert_eq!(from_indented(&lines, 4).unwrap().shape(), "Results(Join(Scan, Scan))");
}

#[test]
fn every_built_in_dialect_loads_and_extends_another() {
    for dialect in ["gql", "cypher25", "opencypher", "memgraph", "falkordb", "age", "neptune", "spanner"] {
        profile(dialect);
    }
    // openCypher cannot say what its dialects cannot either, unless they add it.
    let lacks = |dialect: &str, feature: &str| profile(dialect).unsupported.iter().any(|name| name == feature);
    assert!(lacks("opencypher", "all_shortest") == lacks("neptune", "all_shortest"));
    assert!(lacks("neptune", "power") && !lacks("opencypher", "power"));
}

#[test]
fn readings_an_engine_may_have_change_only_what_they_name() {
    use crate::truth::Semantics;
    let graph = tiny_graph();
    let base = Semantics::from(true);
    let any = clauses(counting(vec![path(node("a", None), vec![hop(Dir::Any, None, node("b", None))])]));
    assert_eq!(graph.count(&any, Semantics { loops_twice: true, ..base }), Some(6));
    // A constant beside count(*) over no rows: no group, or the one group of an aggregation without keys.
    let mut query = counting(vec![path(node("a", Some(name("Nothing"))), vec![])]);
    if let Query::Linear(Linear { tail: Tail::Return(result), .. }) = &mut query
        && let ReturnItems::Items(items) = &mut result.items
    {
        items.push((Expr::Lit(Lit::Int(1)), Some("c1".to_string())));
    }
    let rows = |reading: Semantics| graph.answer(&query, reading).unwrap().rows.len();
    assert_eq!((rows(base), rows(Semantics { constants_are_no_keys: true, ..base })), (0, 1));
}

#[test]
fn a_failure_not_reduced_in_time_is_left_undecided() {
    let mut bug = found(1, 3, "ground_truth");
    assert!(!bug.unsettled());
    bug.cut_short = true;
    assert!(bug.unsettled());
    bug.class = "crash".to_string();
    assert!(!bug.unsettled());
}

#[test]
fn a_node_with_several_labels_is_inserted_without_brackets() {
    let and = LabelExpr::And(Box::new(name("Person")), Box::new(name("Tagged")));
    let insert = |label: LabelExpr| Query::Linear(Linear { clauses: vec![Clause::Insert(vec![path(node("n", Some(label)), vec![])])], tail: Tail::Finish });
    assert!(render::gql(&insert(and.clone())).contains("INSERT (n:Person&Tagged)"));
    let matched = counting(vec![path(node("n", Some(LabelExpr::Not(Box::new(and)))), vec![])]);
    assert!(render::gql(&matched).contains("(n:!(Person&Tagged))"));
}

#[test]
fn floats_that_json_lacks_survive_it() {
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.0, 1.5] {
        let literal = serde_json::to_string(&Lit::Float(value)).unwrap();
        let Lit::Float(back) = serde_json::from_str(&literal).unwrap() else { panic!("{literal}") };
        let answer = serde_json::to_string(&crate::value::Val::Num(value)).unwrap();
        let crate::value::Val::Num(answered) = serde_json::from_str(&answer).unwrap() else { panic!("{answer}") };
        for read in [back, answered] {
            assert!(read.to_bits() == value.to_bits() || (read.is_nan() && value.is_nan()), "{value} became {read}");
        }
    }
}

#[test]
fn a_bug_that_needs_more_joins_the_family_of_one_that_needs_less() {
    let mut simple = found(1, 3, "ground_truth");
    let mut longer = found(1, 3, "tlp_group_by");
    let mut named = found(1, 3, "ground_truth@other_match_mode");
    simple.features = vec!["limit".to_string()];
    longer.features = vec!["limit".to_string(), "filter".to_string()];
    named.features = longer.features.clone();
    let families = crate::corpus::families(&[], &[&named, &longer, &simple]);
    let ids: Vec<(&str, usize)> = families.iter().map(|(leader, members)| (leader.id.as_str(), members.len())).collect();
    assert_eq!(ids, [(simple.id.as_str(), 1), (named.id.as_str(), 0)]);
}
