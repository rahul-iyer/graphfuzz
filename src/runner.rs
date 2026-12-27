//! A run: rounds of generated queries over one schema and fixture each, on several workers, then reduction of
//! what failed to distinct bugs, the report, and the corpus.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::ast::*;
use crate::check::{self, CaseResult, Checker, OracleStats, Reduced, Slot, Verdict, signature};
use crate::config::{FileConfig, Phases, Weights};
use crate::corpus::{self, Bug, Known, Status};
use crate::engine::{self, Outcome};
use crate::generate::{Config, FEATURES, Gen, Generated, IMPLEMENTATION_DEFINED};
use crate::plan;
use crate::profile::Profile;
use crate::rng::Rng;
use crate::schema::Schema;
use crate::shrink::{self, Failure};
use crate::value::{Row, same_rows};
use crate::{features, grammar_run, parse, render, report};

/// The exit code of a run that found a bug its baseline does not have.
pub const REGRESSION: i32 = 3;

/// What the command line adds to a configuration.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub seed: Option<u64>,
    /// Workers; each engine that is a process of its own runs once per worker.
    pub jobs: Option<usize>,
    /// Run rounds until this much time has passed, each with another seed, instead of one round of every phase.
    pub budget: Option<Duration>,
    /// Stop once this many bugs the baseline does not have were found.
    pub max_new_bugs: Option<usize>,
    /// Queries to check beside the generated ones, one JSON object or string per line.
    pub extra_queries: Option<PathBuf>,
    /// Bugs already known: a bugs.json or a corpus directory. New ones make the exit code 3.
    pub baseline: Option<PathBuf>,
    /// Only a bug of the same id counts as known.
    pub strict_baseline: bool,
    /// Where to write each new bug as a file of its own.
    pub corpus: Option<PathBuf>,
    /// Print the outcome as JSON on stdout.
    pub json: bool,
    /// Features to use wherever possible, on top of the configuration's.
    pub focus: Vec<String>,
    /// Multipliers of features' weights, over the configuration's.
    pub weights: BTreeMap<String, f64>,
    /// Queries to check, beside those of the file.
    pub queries: Vec<Extra>,
    /// Check only the given queries, and generate none.
    pub only_given: bool,
}

/// The configuration an engine choice or a focus on the command line changes.
pub fn load(config: &Path, options: &Options) -> Result<FileConfig> {
    let mut file = FileConfig::load_seeded(Some(config), options.seed)?;
    file.generator.focus.extend(options.focus.iter().cloned());
    file.generator.weights.extend(options.weights.iter().map(|(feature, weight)| (feature.clone(), *weight)));
    if options.only_given {
        file.phases = Phases { isolate: 0, compare: 0, explore: 0, grammar: false, ..file.phases };
    }
    file.weights()?;
    Ok(file)
}

pub fn features_named(names: &[String]) -> BTreeSet<&'static str> {
    FEATURES.iter().map(|(feature, _)| *feature).filter(|feature| names.iter().any(|name| name == feature)).collect()
}

/// The two graphs of a round: the one every engine holds, and the one that adds undirected edge types.
pub struct Schemas {
    pub compared: Schema,
    pub undirected: Schema,
}

impl Schemas {
    pub fn of(file: &FileConfig, config_path: &Path) -> Result<Schemas> {
        let mut config = file.schema.clone();
        let base = config_path.parent().unwrap_or(Path::new("."));
        for (name, engine) in file.engines.iter().filter(|(_, engine)| engine.enabled && engine::compiled_in(&engine.connector)) {
            let profile = Profile::load(&engine.dialect, base, &engine.supported, &engine.unsupported, engine.syntax.as_ref())?;
            if !profile.syntax.multi_label && config.nodes.values().any(|node| !node.labels.is_empty()) {
                eprintln!("{name} gives a node one label, so this run's nodes have only their types'");
                config.nodes.values_mut().for_each(|node| node.labels.clear());
            }
        }
        Ok(Schemas { compared: config.build(false)?.with_values(file.seed), undirected: config.build(true)?.with_values(file.seed) })
    }
}

/// Connects every enabled engine; the first job loads the data into the remote ones.
pub fn connect_all(file: &FileConfig, config_path: &Path, schemas: &Schemas, job: usize) -> Result<Vec<Slot>> {
    let base = config_path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let timeout = Duration::from_millis(file.timeout_ms);
    let mut slots = Vec::new();
    for (name, config) in &file.engines {
        if !config.enabled {
            continue;
        }
        if !engine::compiled_in(&config.connector) {
            if file.reference.as_deref() == Some(name.as_str()) {
                bail!("the reference engine '{name}' needs the {} feature; rebuild with --features {0}", config.connector);
            }
            if job == 0 {
                eprintln!("skipping {name}: built without the {} feature (rebuild with --features {0})", config.connector);
            }
            continue;
        }
        let profile = Profile::load(&config.dialect, &base, &config.supported, &config.unsupported, config.syntax.as_ref())?;
        let mut engine = engine::connect(name, config, &base, timeout, job)?;
        engine.setup(&schemas.compared, &schemas.undirected, &profile, job == 0).with_context(|| format!("setting up {name}"))?;
        let different_edges = match config.match_mode.as_deref() {
            None => profile.name != "gql",
            Some("different_edges") => true,
            Some("repeatable_elements") => false,
            Some(other) => bail!("engine {name}: unknown match_mode '{other}' (different_edges, repeatable_elements)"),
        };
        let mut variants: Vec<_> = config.variants.clone().into_iter().collect();
        variants.extend(engine.variants());
        // A variant whose settings the engine rejects would silently check nothing.
        for (variant_name, variant) in &variants {
            let probe = check::with_options(&format!("{}MATCH (n) RETURN count(*) AS c0", profile.prefix), &profile.prefix, &variant.options);
            if let Outcome::Error(message) = engine.read_with(&variant.before, &probe, &variant.after)? {
                bail!("engine {name}: variant {variant_name} fails: {message}");
            }
        }
        slots.push(Slot {
            name: name.clone(),
            engine,
            profile,
            metamorphic: config.metamorphic && file.checks.metamorphic,
            undirected_graph: config.connector == "duckgql",
            variants,
            different_edges,
            plans: file.checks.plans,
            rewrites: file.checks.rewrites,
            oracles: BTreeMap::new(),
            deadline: None,
            rng: Rng::new(file.seed ^ 0x0bac_1e00 ^ job as u64),
        });
    }
    if slots.is_empty() {
        bail!("no engine is enabled");
    }
    if job > 0 {
        return Ok(slots);
    }
    // Every engine must hold the data graphfuzz wrote: all oracles start from it.
    let schema = &schemas.compared;
    let expected = schema.graph.as_ref().and_then(|graph| check::expected_digests(graph, schema)).context("the fixture's digest")?;
    for slot in &mut slots {
        for (query, expected) in check::digest_queries(schema).iter().zip(&expected) {
            let text = render::render(query, &slot.profile);
            match slot.engine.read(&text)? {
                Outcome::Rows { rows, .. } if same_rows(expected, &rows, false) => {}
                Outcome::Rows { rows, .. } => bail!(
                    "{} does not hold the data it was given: {text}\nexpected {:#?}\ngot {:#?}",
                    slot.name,
                    crate::value::multiset(expected),
                    crate::value::multiset(&rows)
                ),
                other => bail!("{}: reading back the fixture failed: {other:?}\n{text}", slot.name),
            }
        }
    }
    Ok(slots)
}

/// A phase of a round: which queries it generates, on which engines, against which reference.
struct Phase {
    name: String,
    config: Config,
    count: usize,
    targets: Vec<usize>,
    reference: Option<usize>,
    /// Queries given rather than generated.
    given: Vec<Generated>,
}

fn phases(file: &FileConfig, slots: &[Slot], schemas: &Schemas, extra: &[Extra]) -> Result<Vec<Phase>> {
    let weights = file.weights()?;
    let reference = reference_of(file, slots);
    let targets: Vec<usize> = (0..slots.len()).filter(|index| Some(*index) != reference).collect();
    let undirected_targets: Vec<usize> = targets.iter().copied().filter(|index| slots[*index].undirected_graph).collect();
    let mut reference_unsupported: BTreeSet<&'static str> = reference.map(|index| features_named(&slots[index].profile.unsupported)).unwrap_or_default();
    reference_unsupported.extend(IMPLEMENTATION_DEFINED);

    let mut phases = Vec::new();
    let given: Vec<Generated> = extra.iter().filter_map(|extra| extra.parsed(schemas, file.seed)).collect();
    if !given.is_empty() {
        let config = Config { exclude: BTreeSet::new(), undirected: false, isolate: None, weights: Weights::default() };
        phases.push(Phase { name: "extra".to_string(), config, count: given.len(), targets: targets.clone(), reference, given });
    }
    let has_undirected = schemas.undirected.edges.iter().any(|edge| edge.undirected);
    for feature in file.isolated_features()? {
        let undirected_feature = feature.contains("undirected");
        phases.push(Phase {
            name: format!("isolate:{feature}"),
            config: Config { exclude: BTreeSet::new(), undirected: undirected_feature, isolate: Some(feature.to_string()), weights: Weights::default() },
            count: if undirected_feature && !has_undirected { 0 } else { file.phases.isolate },
            targets: if undirected_feature { undirected_targets.clone() } else { targets.clone() },
            reference: if undirected_feature { None } else { reference },
            given: vec![],
        });
    }
    // The compare budget is split among the engines under test. Each share is generated for what both the
    // reference and that engine can express, so an engine whose dialect lacks much of the other's is not
    // left with the few queries it can run, and runs on every engine that can express it.
    let shares = targets.len().max(1);
    for share in 0..shares {
        let mut exclude = reference_unsupported.clone();
        exclude.extend(targets.get(share).map(|target| features_named(&slots[*target].profile.unsupported)).unwrap_or_default());
        phases.push(Phase {
            name: if targets.len() > 1 { format!("compare:{}", slots[targets[share]].name) } else { "compare".to_string() },
            config: Config { exclude, undirected: false, isolate: None, weights: weights.clone() },
            count: file.phases.compare / shares + usize::from(share < file.phases.compare % shares),
            targets: targets.clone(),
            reference,
            given: vec![],
        });
    }
    phases.push(Phase {
        name: "explore".to_string(),
        config: Config { exclude: BTreeSet::new(), undirected: true, isolate: None, weights },
        count: if undirected_targets.is_empty() { 0 } else { file.phases.explore },
        targets: undirected_targets,
        reference: None,
        given: vec![],
    });
    Ok(phases)
}

fn reference_of(file: &FileConfig, slots: &[Slot]) -> Option<usize> {
    file.reference.as_ref().and_then(|name| slots.iter().position(|slot| slot.name == *name))
}

/// A query from `--extra-queries`: GQL text, or an object with `gql`, and `cypher` where Cypher must say it
/// another way.
#[derive(serde::Deserialize, Clone, Debug)]
#[serde(untagged)]
pub enum Extra {
    Text(String),
    Query {
        gql: String,
        #[serde(default)]
        cypher: Option<String>,
        #[serde(default)]
        #[allow(dead_code)] // why the query was written, for people who read the file
        note: Option<String>,
    },
}

impl Extra {
    pub fn read(path: &Path) -> Result<Vec<Extra>> {
        let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let lines = text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#'));
        lines
            .enumerate()
            .map(|(index, line)| {
                // A line that is not JSON is the query itself.
                if !line.starts_with(['{', '"']) {
                    return Ok(Extra::Text(line.to_string()));
                }
                serde_json::from_str(line).with_context(|| format!("{} line {}", path.display(), index + 1))
            })
            .collect()
    }

    pub fn gql(&self) -> &str {
        match self {
            Extra::Text(gql) | Extra::Query { gql, .. } => gql,
        }
    }

    fn cypher(&self) -> &str {
        match self {
            Extra::Query { cypher: Some(cypher), .. } => cypher,
            other => other.gql(),
        }
    }

    /// The query as an AST, which every oracle and the reducer work on; None if the parser does not know its syntax.
    fn parsed(&self, schemas: &Schemas, seed: u64) -> Option<Generated> {
        let query = parse::parse(self.gql()).ok()?;
        // A predicate over some property of a node the query binds, so partitioning applies too.
        let partition = match &query {
            Query::Linear(linear) => predicate_for(linear, &schemas.compared, seed),
            _ => None,
        };
        Some(Generated { thorough: true, ..Generated::of(vec![query], partition) })
    }
}

/// A comparison that splits the rows of a query by a property of one of its nodes.
fn predicate_for(linear: &Linear, schema: &Schema, seed: u64) -> Option<Expr> {
    let node = linear.clauses.iter().find_map(|clause| match clause {
        Clause::Match { paths, .. } => {
            paths.iter().flat_map(|path| std::iter::once(&path.start).chain(path.hops.iter().map(|(_, node)| node))).find(|node| node.var.is_some())
        }
        _ => None,
    })?;
    let var = node.var.clone()?;
    let label = match &node.label {
        Some(LabelExpr::Name(name)) => schema.nodes.iter().find(|ty| ty.label == name)?.label,
        _ => return Some(Expr::bin(BinOp::Le, Expr::Prop(var, "id".to_string()), Expr::Lit(Lit::Int(3)))),
    };
    let mut rng = Rng::new(seed);
    let props: Vec<_> = schema
        .node(label)
        .props
        .iter()
        .filter(|prop| matches!(prop.ty, crate::schema::Ty::Int | crate::schema::Ty::Str))
        .filter(|prop| schema.values.get(&(label, prop.name)).is_some_and(|values| values.iter().any(|value| !matches!(value, Lit::Null))))
        .collect();
    if props.is_empty() {
        return None;
    }
    let prop = rng.pick(&props).name;
    let values: Vec<_> = schema.values.get(&(label, prop))?.iter().filter(|value| !matches!(value, Lit::Null)).collect();
    Some(Expr::bin(BinOp::Le, Expr::Prop(var, prop.to_string()), Expr::Lit((*rng.pick(&values)).clone())))
}

/// What the workers share: when to stop, and which plans and failures some worker has already seen.
struct Shared {
    deadline: Option<Instant>,
    stop: AtomicBool,
    done: AtomicUsize,
    wrong: AtomicUsize,
    total: usize,
    shapes: Mutex<BTreeSet<String>>,
    started: Instant,
}

impl Shared {
    fn over(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.deadline.is_some_and(|deadline| Instant::now() > deadline)
    }
}

type Case = (CaseResult, Generated, usize);

/// One worker's share of every phase.
fn work(job: usize, jobs: usize, seed: u64, phases: &[Phase], slots: &mut [Slot], schemas: &Schemas, shared: &Shared) -> Result<Vec<Case>> {
    let mut cases = Vec::new();
    let mut seen = BTreeSet::new();
    let schema_of = |phase: &Phase| if phase.config.undirected { &schemas.undirected } else { &schemas.compared };
    let mut generators: Vec<Gen> = phases
        .iter()
        .enumerate()
        .map(|(phase_index, phase)| {
            // Phases differ in their streams, and so do the workers of one phase.
            let stream = seed.wrapping_mul(1_000_003).wrapping_add(phase_index as u64).wrapping_add((job as u64) << 32);
            Gen::new(stream, schema_of(phase), &phase.config)
        })
        .collect();
    // Phases take turns giving their first cases to each worker: many have fewer cases than there are workers.
    let turn = |phase_index: usize| (job + phase_index) % jobs;
    // Given queries come first; the other phases advance together, so that a run cut short has sampled them all.
    let mut order: Vec<(f64, usize, usize)> = Vec::new();
    for (phase_index, phase) in phases.iter().enumerate().filter(|(_, phase)| !phase.targets.is_empty()) {
        for index in 0..phase.count / jobs + usize::from(turn(phase_index) < phase.count % jobs) {
            let position = index * jobs + turn(phase_index);
            order.push((if phase.given.is_empty() { (position as f64 + 0.5) / phase.count as f64 } else { -1.0 }, phase_index, position));
        }
    }
    order.sort_by(|a, b| a.0.total_cmp(&b.0).then((a.1, a.2).cmp(&(b.1, b.2))));
    for (_, phase_index, position) in order {
        let phase = &phases[phase_index];
        let schema = schema_of(phase);
        let generator = &mut generators[phase_index];
        slots.iter_mut().for_each(|slot| slot.engine.use_undirected(phase.config.undirected));
        {
            if shared.over() {
                return Ok(cases);
            }
            let generated = match phase.given.get(position) {
                Some(given) => given.clone(),
                None => generator.generate(),
            };
            let result = Checker { slots: &mut *slots, reference: phase.reference, schema }.check(cases.len(), &phase.name, &generated, &phase.targets)?;
            // Query plan guidance: features whose queries are planned in ways no query was before are used more.
            if phase.config.isolate.is_none()
                && !generated.mutation
                && let Some(&target) = phase.targets.first()
                && slots[target].plans
                && !matches!(result.verdicts.get(&slots[target].name), Some(Verdict::Unsupported(_)))
                && let Some(plan) = slots[target].plan(&generated.query)
            {
                let shape = format!("{}:{}", slots[target].name, plan.shape());
                // New to this worker: what the others have seen by now depends on timing, and a run must repeat.
                generator.reward(&generated.tags, seen.insert(shape.clone()));
                shared.shapes.lock().unwrap().insert(shape);
            }
            if result.verdicts.values().any(Verdict::is_bug) {
                shared.wrong.fetch_add(1, Ordering::Relaxed);
            }
            let done = shared.done.fetch_add(1, Ordering::Relaxed) + 1;
            if done.is_multiple_of(200) {
                eprintln!(
                    "{done}/{} cases, {} failing, {} plan shapes, {:.0}s",
                    shared.total,
                    shared.wrong.load(Ordering::Relaxed),
                    shared.shapes.lock().unwrap().len(),
                    shared.started.elapsed().as_secs_f64()
                );
            }
            cases.push((result, generated, phase_index));
        }
    }
    Ok(cases)
}

/// The key a failure is grouped under for one engine; one case of each group is reduced.
fn failure_group(result: &CaseResult, verdict: &Verdict) -> Option<String> {
    let tags = || result.tags.iter().copied().collect::<Vec<_>>().join(",");
    Some(match verdict {
        // A feature run alone gets its own group, so a catch-all message still yields one example per feature.
        Verdict::TargetRejects { message, .. } | Verdict::TargetOnlyError { message, .. } if result.phase.starts_with("isolate:") => {
            format!("error:{}:{}", result.phase, signature(message))
        }
        Verdict::TargetRejects { message, .. } | Verdict::TargetOnlyError { message, .. } => format!("error:{}", signature(message)),
        Verdict::Metamorphic { oracle, detail, .. } if oracle.starts_with("internal_error") => format!("error:{}", signature(detail)),
        // A reading with a name is one difference, however many queries show it.
        Verdict::Metamorphic { oracle, .. } if oracle.contains('@') => format!("reading:{}", oracle.split('@').next_back().unwrap_or(oracle)),
        Verdict::Metamorphic { oracle, .. } => format!("oracle:{oracle}:{}", tags()),
        Verdict::Mismatch { cause: Some(cause), .. } if cause != "not_the_fixtures_answer" => format!("mismatch:{cause}"),
        Verdict::Mismatch { .. } => format!("mismatch:{}", tags()),
        Verdict::ReferenceWrong { .. } => "reference_wrong".to_string(),
        Verdict::MatchMode { .. } => "match_mode".to_string(),
        Verdict::Crash(_) => "crash".to_string(),
        Verdict::Timeout => "timeout".to_string(),
        _ => return None,
    })
}

/// A failure group's case to reduce.
struct Job {
    engine: String,
    case: usize,
    count: usize,
}

/// How long one failure's query is reduced.
const REDUCE_LIMIT: Duration = Duration::from_secs(30);
/// How far past its share of a budget reducing the given queries may go.
const GIVEN_GRACE: Duration = Duration::from_secs(20);

/// Shrinks the shortest case of each engine's failure groups, on every worker, to a query that still fails the same
/// way; the wrong answers among them come back as failures whose data is to be shrunk next.
fn reduce_failures(
    file: &FileConfig,
    cases: &mut [Case],
    phases: &[Phase],
    workers: &mut [Vec<Slot>],
    schemas: &Schemas,
    deadline: Option<Instant>,
) -> Result<Vec<(String, Failure, usize, bool)>> {
    let mut groups: BTreeMap<(String, String), (usize, usize)> = BTreeMap::new();
    for (index, (result, ..)) in cases.iter().enumerate() {
        for (engine, verdict) in &result.verdicts {
            if let Some(group) = failure_group(result, verdict) {
                let entry = groups.entry((engine.clone(), group)).or_insert((index, 0));
                entry.1 += 1;
                // A query given to the run stands for its group, and else the shortest.
                let rank = |result: &CaseResult| (result.phase != "extra", result.gql.len());
                if rank(&cases[entry.0].0) > rank(result) {
                    entry.0 = index;
                }
            }
        }
    }
    let mut jobs: Vec<Job> = groups.into_iter().map(|((engine, _), (case, count))| Job { engine, case, count }).collect();
    // Bugs before rejections, queries given to the run first, and then short ones, in case time runs out.
    jobs.sort_by_key(|job| {
        let result = &cases[job.case].0;
        (!result.verdicts[&job.engine].is_bug(), result.phase != "extra", result.gql.len())
    });
    let started = Instant::now();
    eprintln!("reducing {} failure groups", jobs.len());
    let next = AtomicUsize::new(0);
    let shared: &[Case] = cases;
    let reduced: Vec<(usize, String, String, Failure, bool)> = std::thread::scope(|scope| {
        let handles: Vec<_> = workers
            .iter_mut()
            .map(|slots| {
                let (next, jobs) = (&next, &jobs);
                scope.spawn(move || {
                    let mut done = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(job) = jobs.get(index) else { break };
                        let (result, generated, phase_index) = &shared[job.case];
                        let phase = &phases[*phase_index];
                        let Some(target) = slots.iter().position(|slot| slot.name == job.engine) else { continue };
                        let schema = if phase.config.undirected { &schemas.undirected } else { &schemas.compared };
                        slots.iter_mut().for_each(|slot| slot.engine.use_undirected(phase.config.undirected));
                        let mut failure =
                            Failure { generated: generated.clone(), verdict: result.verdicts[&job.engine].clone(), schema: schema.clone(), cut_short: false };
                        let mut reference = phase.reference.filter(|index| *index != target);
                        // A wrong answer the fixture itself contradicts needs no reference to reproduce.
                        if matches!(failure.verdict, Verdict::Mismatch { cause: Some(_), .. }) {
                            let mut checker = Checker { slots: &mut *slots, reference: None, schema };
                            if let Ok(result) = checker.check(0, "reduce", generated, &[target])
                                && let Some(verdict @ Verdict::Metamorphic { .. }) = result.verdicts.get(&job.engine)
                            {
                                failure.verdict = verdict.clone();
                            }
                        }
                        if !shrink::needs_reference(&failure.verdict) {
                            reference = None;
                        }
                        let mut checker = Checker { slots: &mut *slots, reference, schema };
                        // A rejected query only has to name the construct that is rejected.
                        let budget = if failure.verdict.is_bug() { file.checks.reduce_budget } else { file.checks.reduce_budget / 3 };
                        // Out of time, a bug is still reported, as long as it was found.
                        // A given query that fails is always reduced and reported, if a little late.
                        let is_given = result.phase == "extra";
                        let grace = if is_given { GIVEN_GRACE } else { Duration::ZERO };
                        let left = deadline.map(|deadline| (deadline + grace).saturating_duration_since(Instant::now())).unwrap_or(REDUCE_LIMIT);
                        if left.is_zero() {
                            if !failure.verdict.is_bug() {
                                break;
                            }
                            failure.cut_short = !is_given;
                            let text = failure.generated.all().map(|query| render::render(query, &slots[target].profile)).collect::<Vec<_>>().join(";\n");
                            done.push((index, job.engine.clone(), text, failure, reference.is_some()));
                            continue;
                        }
                        let given = left.min(REDUCE_LIMIT);
                        let begun = Instant::now();
                        shrink::blame(&mut checker, target, &mut failure, given);
                        shrink::reduce_query(&mut checker, target, &mut failure, budget, given.saturating_sub(begun.elapsed()));
                        failure.cut_short &= !is_given;
                        if let Ok(verdict) = checker.check_one(target, &failure.generated, &failure.verdict)
                            && check::same_failure(&failure.verdict, &verdict)
                        {
                            failure.verdict = verdict;
                        }
                        // In the engine's own dialect, so the reduced query can be run on it as it stands.
                        let text = failure.generated.all().map(|query| render::render(query, &slots[target].profile)).collect::<Vec<_>>().join(";\n");
                        done.push((index, job.engine.clone(), text, failure, reference.is_some()));
                    }
                    done
                })
            })
            .collect();
        handles.into_iter().flat_map(|handle| handle.join().unwrap_or_default()).collect()
    });
    let mut reduced = reduced;
    reduced.sort_by_key(|(index, ..)| *index);
    let mut failures = Vec::new();
    for (index, engine, query, failure, reference) in reduced {
        let features = failure.generated.all().flat_map(features::of).collect::<BTreeSet<_>>().into_iter().map(String::from).collect();
        cases[jobs[index].case].0.reduced.insert(engine.clone(), Reduced { query, features });
        if failure.verdict.is_bug() {
            failures.push((engine, failure, jobs[index].count, reference));
        }
    }
    eprintln!("reduced in {:.0}s", started.elapsed().as_secs_f64());
    Ok(failures)
}

/// Turns failures into bugs: one per shape of reduced query, each with its data shrunk. Shrinking loads data again
/// and again, so failures of embedded engines go to all workers at once, and those that touch a remote engine,
/// which has one database, take turns on the first.
fn describe_bugs(
    file: &FileConfig,
    failures: Vec<(String, Failure, usize, bool)>,
    workers: &mut [Vec<Slot>],
    schemas: &Schemas,
    deadline: Option<Instant>,
) -> Result<Vec<Bug>> {
    // Failures whose reduced queries have one shape already are one bug, and shrinking one of them is enough.
    let mut distinct: BTreeMap<(String, String), (Failure, usize, bool)> = BTreeMap::new();
    for (engine, failure, count, reference) in failures {
        let shape = Bug::new(&engine, &failure, String::new(), String::new(), count, file.seed, reference).id;
        distinct.entry((engine, shape)).and_modify(|entry| entry.1 += count).or_insert((failure, count, reference));
    }
    if !distinct.is_empty() {
        eprintln!("{} distinct failures; shrinking their data", distinct.len());
    }
    let embedded: BTreeSet<String> = workers[0].iter().filter(|slot| slot.engine.embedded()).map(|slot| slot.name.clone()).collect();
    let reference_index = reference_of(file, &workers[0]);
    let describe = |slots: &mut [Slot], engine: &str, mut failure: Failure, count: usize, with_reference: bool| -> Option<Bug> {
        let target = slots.iter().position(|slot| slot.name == engine)?;
        let undirected = failure.schema.edges.iter().any(|edge| edge.undirected);
        slots.iter_mut().for_each(|slot| slot.engine.use_undirected(undirected));
        let reference = reference_index.filter(|_| with_reference);
        let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now())).unwrap_or(Duration::MAX);
        let limit = Duration::from_millis(file.checks.shrink_ms).min(left);
        if !limit.is_zero() {
            shrink::shrink_data(slots, target, reference, &mut failure, limit, file.checks.reduce_budget);
        }
        let plan_diff = plan_difference(&mut slots[target], &failure);
        let text = failure.generated.all().map(|query| render::render(query, &slots[target].profile)).collect::<Vec<_>>().join(";\n");
        Some(Bug::new(engine, &failure, text, plan_diff, count, file.seed, with_reference))
    };
    let (alone, remote): (Vec<_>, Vec<_>) = distinct
        .into_iter()
        .map(|((engine, _), rest)| (engine, rest))
        .partition(|(engine, (_, _, with_reference))| embedded.contains(engine) && !with_reference);
    let queue = Mutex::new(alone);
    let mut bugs: Vec<Bug> = std::thread::scope(|scope| {
        let handles: Vec<_> = workers
            .iter_mut()
            .map(|slots| {
                let (queue, describe) = (&queue, &describe);
                scope.spawn(move || {
                    let mut bugs = Vec::new();
                    loop {
                        let next = queue.lock().unwrap().pop();
                        let Some((engine, (failure, count, with_reference))) = next else { break bugs };
                        bugs.extend(describe(&mut *slots, &engine, failure, count, with_reference));
                    }
                })
            })
            .collect();
        handles.into_iter().flat_map(|handle| handle.join().unwrap_or_default()).collect()
    });
    let reload = !remote.is_empty();
    for (engine, (failure, count, with_reference)) in remote {
        bugs.extend(describe(&mut workers[0], &engine, failure, count, with_reference));
    }
    // The grammar's sentences run on the first worker next, on the round's own data.
    if reload || !bugs.is_empty() {
        for slot in &mut workers[0] {
            let profile = slot.profile.clone();
            // The bugs found so far matter more than a server that is gone.
            if let Err(error) = slot.engine.setup(&schemas.compared, &schemas.undirected, &profile, true) {
                eprintln!("{}: loading the round's data again failed: {error:#}", slot.name);
            }
        }
    }
    bugs.sort_by(|a, b| (&a.engine, &a.id).cmp(&(&b.engine, &b.id)));
    Ok(corpus::dedup(bugs))
}

/// How the plans of a query and of its failing planner variant differ, for a bug that only another plan shows.
fn plan_difference(slot: &mut Slot, failure: &Failure) -> String {
    let Verdict::Metamorphic { oracle, .. } = &failure.verdict else { return String::new() };
    let Some((_, variant)) = slot.variants.iter().find(|(name, _)| oracle == &format!("plan:{name}")).cloned() else { return String::new() };
    if variant.options.is_empty() {
        return String::new();
    }
    let text = render::render(&failure.generated.query, &slot.profile);
    let other = check::with_options(&text, &slot.profile.prefix, &variant.options);
    match (slot.engine.plan(&text), slot.engine.plan(&other)) {
        (Ok(Some(left)), Ok(Some(right))) => plan::difference(&left, &right),
        _ => String::new(),
    }
}

/// The index oracle: queries the round has answered, asked again once every property is indexed and ids are
/// constrained to be unique. An index may change how an answer is found, never the answer.
fn check_indexes(file: &FileConfig, cases: &mut [Case], phases: &[Phase], slots: &mut [Slot], schemas: &Schemas, deadline: Option<Instant>) -> Result<()> {
    let schema = &schemas.compared;
    slots.iter_mut().for_each(|slot| slot.engine.use_undirected(false));
    for slot in slots.iter_mut().filter(|slot| slot.metamorphic) {
        let (create, drop) = slot.engine.indexes(schema);
        if create.is_empty() {
            continue;
        }
        // Filters are what an index serves.
        let filtered = |generated: &Generated| {
            let text = render::gql(&generated.query);
            !generated.mutation && (text.contains("WHERE") || text.contains("FILTER") || text.contains(" {"))
        };
        let chosen: Vec<usize> = (0..cases.len())
            .filter(|index| {
                let (result, generated, phase) = &cases[*index];
                !phases[*phase].config.undirected
                    && filtered(generated)
                    && slot.profile.missing(&generated.tags).is_empty()
                    && result.verdicts.get(&slot.name).is_some_and(|verdict| !verdict.is_bug())
                    && schema
                        .graph
                        .as_ref()
                        .is_none_or(|graph| graph.answer(&generated.query, slot.different_edges).err() != Some(crate::truth::Stop::Ambiguous))
            })
            .take(file.checks.index_queries)
            .collect();
        let answer = |slot: &mut Slot, text: &str| -> Option<Vec<Row>> { slot.engine.read(text).ok()?.rows().cloned() };
        let texts: Vec<String> = chosen.iter().map(|index| render::render(&cases[*index].1.query, &slot.profile)).collect();
        let over = || deadline.is_some_and(|deadline| Instant::now() > deadline);
        let before: Vec<Option<Vec<Row>>> = texts.iter().map_while(|text| (!over()).then(|| answer(slot, text))).collect();
        if over() {
            continue;
        }
        for statement in &create {
            if let Outcome::Error(message) = slot.engine.execute(statement)? {
                eprintln!("{}: {statement}: {}", slot.name, message.lines().next().unwrap_or(""));
            }
        }
        for ((index, text), before) in chosen.iter().zip(&texts).zip(&before) {
            if over() {
                break;
            }
            let (Some(before), Some(after)) = (before, answer(slot, text)) else { continue };
            slot.oracles.entry("index".to_string()).or_default().checked += 1;
            if !same_rows(before, &after, false) {
                let list = |rows: &[Row]| crate::value::multiset(rows).into_iter().take(20).collect();
                let verdict = Verdict::Metamorphic {
                    oracle: "index".to_string(),
                    variant: format!("{};\n{text}", create.join(";\n")),
                    detail: format!("{} rows without indexes, {} with them", before.len(), after.len()),
                    expected: list(before),
                    actual: list(&after),
                };
                cases[*index].0.verdicts.insert(slot.name.clone(), verdict);
            }
        }
        for statement in &drop {
            slot.engine.execute(statement)?;
        }
    }
    Ok(())
}

/// Checks the extra queries the parser does not know as text: each engine against the reference and its variants.
fn check_texts(file: &FileConfig, extra: &[Extra], slots: &mut [Slot]) -> Result<Vec<serde_json::Value>> {
    let reference = reference_of(file, slots);
    let mut results = Vec::new();
    for query in extra {
        let Err(why) = parse::parse(query.gql()) else { continue };
        let mut answers: Vec<Outcome> = Vec::new();
        let mut entry = serde_json::json!({ "gql": query.gql(), "not_parsed": why.to_string() });
        for slot in slots.iter_mut() {
            let text = format!("{}{}", slot.profile.prefix, if slot.profile.name == "gql" { query.gql() } else { query.cypher() });
            let outcome = slot.engine.sandboxed(&text)?;
            let mut problems = Vec::new();
            if let Outcome::Rows { rows, .. } = &outcome {
                for (name, variant) in slot.variants.clone() {
                    let changed = check::with_options(&text, &slot.profile.prefix, &variant.options);
                    if let Outcome::Rows { rows: other, .. } = slot.engine.read_with(&variant.before, &changed, &variant.after)?
                        && !same_rows(rows, &other, false)
                    {
                        problems.push(format!("{} rows by default, {} under {name}", rows.len(), other.len()));
                    }
                }
            }
            entry[&slot.name] = serde_json::json!({ "answer": brief(&outcome), "problems": problems });
            answers.push(outcome);
        }
        if let Some(reference) = reference {
            for (index, outcome) in answers.iter().enumerate() {
                if let (Outcome::Rows { rows: left, .. }, Outcome::Rows { rows: right, .. }) = (outcome, &answers[reference])
                    && !same_rows(left, right, false)
                {
                    entry[&slots[index].name]["problems"].as_array_mut().unwrap().push(format!("differs from {}", slots[reference].name).into());
                }
            }
        }
        results.push(entry);
    }
    Ok(results)
}

pub fn brief(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Rows { rows, .. } => format!("{} rows: {}", rows.len(), crate::value::multiset(rows).into_iter().take(10).collect::<Vec<_>>().join("; ")),
        Outcome::Done => "done".to_string(),
        Outcome::Error(message) => format!("error: {}", message.lines().next().unwrap_or("")),
        Outcome::Crash(detail) => format!("crash: {detail}"),
        Outcome::Timeout => "timeout".to_string(),
        Outcome::Transport(message) => format!("unreachable: {message}"),
    }
}

/// What a run found, as `--json` prints it and `bugs.json` keeps it.
#[derive(Serialize)]
pub struct Summary {
    pub seed: u64,
    pub rounds: usize,
    pub cases: usize,
    pub seconds: f64,
    pub plan_shapes: usize,
    /// Bugs the baseline does not have, by id; every bug without a baseline.
    pub new: Vec<String>,
    pub known: Vec<String>,
    /// Wrong answers not in the baseline whose reduction ran out of time, so that they may be known bugs in another
    /// guise. More time, or a run without a baseline, settles them.
    pub unsettled: Vec<String>,
    /// Bugs that load the data itself brought out.
    pub findings: Vec<String>,
    /// Extra queries checked only as text, as the parser does not know their syntax.
    pub texts: Vec<serde_json::Value>,
    /// What every engine made of each given query the parser knows.
    pub given: Vec<CaseResult>,
    /// The graph the given queries ran on.
    pub graph: String,
    pub report: PathBuf,
    pub bugs: Vec<Bug>,
}

impl Summary {
    /// Whether a run given a baseline should fail.
    pub fn regressed(&self) -> bool {
        !self.new.is_empty() || self.texts.iter().any(text_failed)
    }
}

/// Whether an extra query checked only as text showed a problem.
pub fn text_failed(entry: &serde_json::Value) -> bool {
    entry.as_object().is_some_and(|fields| {
        fields.values().any(|field| {
            field.get("problems").and_then(|problems| problems.as_array()).is_some_and(|problems| !problems.is_empty())
                || field.get("answer").and_then(|answer| answer.as_str()).is_some_and(|answer| answer.starts_with("crash") || answer.contains("INTERNAL Error"))
        })
    })
}

/// One round's results, for the report.
struct Round {
    seed: u64,
    cases: Vec<Case>,
    names: Vec<String>,
    description: String,
}

pub fn run(config_path: &Path, options: &Options) -> Result<Summary> {
    let first = load(config_path, options)?;
    fs::create_dir_all(&first.out)?;
    let known = options.baseline.as_deref().map(|path| Known::load(path, options.strict_baseline)).transpose()?;
    let mut extra = options.extra_queries.as_deref().map(Extra::read).transpose()?.unwrap_or_default();
    extra.extend(options.queries.iter().cloned());
    let started = Instant::now();
    let deadline = options.budget.map(|budget| started + budget);
    // Fuzzing takes over half of a budget and the index oracle a little; the rest is for reducing what they find.
    let until = |round: Instant, share: f64| deadline.map(|deadline| round + deadline.saturating_duration_since(round).mul_f64(share));
    let jobs = options.jobs.unwrap_or(first.jobs).max(1);
    let shapes = Mutex::new(BTreeSet::new());
    let mut bugs: Vec<Bug> = Vec::new();
    let mut findings: BTreeSet<String> = BTreeSet::new();
    let mut texts = Vec::new();
    let mut given = Vec::new();
    let mut graph = String::new();
    let mut jsonl = std::io::BufWriter::new(fs::File::create(first.out.join("results.jsonl"))?);
    let mut oracles: BTreeMap<String, BTreeMap<String, OracleStats>> = BTreeMap::new();
    let mut last: Option<Round> = None;
    let mut failed = None;
    let mut cases = 0;
    let mut rounds = 0;
    let mut restarts: BTreeMap<String, usize> = BTreeMap::new();
    let is_known = |bug: &Bug| known.as_ref().is_some_and(|known| known.find(bug).is_some());
    // A run without a baseline has one too as soon as someone compares with it: a cut-short bug is not one to keep.
    let is_unsettled = |bug: &Bug| (known.is_some() || deadline.is_some()) && bug.unsettled() && !is_known(bug);
    let is_new = |bug: &Bug| !is_known(bug) && !is_unsettled(bug);
    loop {
        // Each round has another schema and other data, as well as other queries.
        let seed = first.seed.wrapping_add(rounds as u64);
        let mut file = load(config_path, &Options { seed: Some(seed), ..options.clone() })?;
        if rounds > 0 {
            // Features alone, and the grammar, are the same every round.
            file.phases.isolate = 0;
        }
        let schemas = Schemas::of(&file, config_path)?;
        let description = format!("{}\n\n{}", schemas.undirected.describe(), schemas.undirected.traits.describe());
        eprintln!("seed {seed}; repeat this round with --seed {seed} --jobs {jobs}\nschema:\n{description}");
        let loading = Instant::now();
        let mut workers = match connect_all(&file, config_path, &schemas, 0) {
            Ok(slots) => vec![slots],
            // What the rounds before found is still to be reported.
            Err(error) if rounds > 0 => {
                eprintln!("no further rounds: {error:#}");
                break;
            }
            Err(error) => return Err(error),
        };
        // The remote engines hold the data now; the other workers each load their own embedded ones.
        let others: Vec<Result<Vec<Slot>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (1..jobs)
                .map(|job| {
                    let (file, schemas) = (&file, &schemas);
                    scope.spawn(move || connect_all(file, config_path, schemas, job))
                })
                .collect();
            handles.into_iter().map(|handle| handle.join().unwrap_or_else(|_| Err(anyhow::anyhow!("a worker panicked")))).collect()
        });
        for slots in others {
            workers.push(slots?);
        }
        let loading = loading.elapsed();
        eprintln!("loaded the data in {:.0}s", loading.as_secs_f64());
        findings.extend(workers[0].iter().flat_map(|slot| slot.engine.findings()));
        let phases = phases(&file, &workers[0], &schemas, if rounds == 0 { &extra } else { &[] })?;
        if rounds == 0 {
            texts = check_texts(&file, &extra, &mut workers[0])?;
            graph = description.clone();
        }
        let round_started = Instant::now();
        workers.iter_mut().flatten().for_each(|slot| slot.deadline = until(round_started, 0.55));
        let shared = Shared {
            deadline: until(round_started, 0.55),
            stop: AtomicBool::new(false),
            done: AtomicUsize::new(0),
            wrong: AtomicUsize::new(0),
            total: phases.iter().map(|phase| phase.count).sum(),
            shapes: Mutex::new(std::mem::take(&mut *shapes.lock().unwrap())),
            started: round_started,
        };
        let results: Vec<Result<Vec<Case>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = workers
                .iter_mut()
                .enumerate()
                .map(|(job, slots)| {
                    let (phases, schemas, shared) = (&phases, &schemas, &shared);
                    scope.spawn(move || {
                        let result = work(job, jobs, seed, phases, slots, schemas, shared);
                        if result.is_err() {
                            shared.stop.store(true, Ordering::Relaxed);
                        }
                        result
                    })
                })
                .collect();
            handles.into_iter().map(|handle| handle.join().unwrap_or_else(|_| Err(anyhow::anyhow!("a worker panicked")))).collect()
        });
        *shapes.lock().unwrap() = shared.shapes.into_inner().unwrap();
        let mut found: Vec<Case> = Vec::new();
        for result in results {
            found.extend(result?);
        }
        found.sort_by_key(|(_, _, phase)| *phase);
        found.iter_mut().enumerate().for_each(|(id, (result, ..))| result.id = cases + id);
        if file.checks.index_queries > 0 {
            check_indexes(&file, &mut found, &phases, &mut workers[0], &schemas, until(round_started, 0.65))?;
        }
        workers.iter_mut().flatten().for_each(|slot| slot.deadline = deadline);
        if file.checks.reduce {
            // One step can wait for several timeouts, so reducing ends early to finish in time.
            let failures = reduce_failures(&file, &mut found, &phases, &mut workers, &schemas, until(round_started, 0.85))?;
            bugs.extend(describe_bugs(&file, failures, &mut workers, &schemas, deadline)?);
            bugs = corpus::dedup(bugs);
        }
        for slot in workers.iter().flatten() {
            *restarts.entry(slot.name.clone()).or_default() += slot.engine.restarts();
            let totals = oracles.entry(slot.name.clone()).or_default();
            for (oracle, stats) in &slot.oracles {
                let total = totals.entry(oracle.clone()).or_default();
                total.checked += stats.checked;
                total.rejected += stats.rejected;
                total.planned += stats.planned;
                total.collapsed += stats.collapsed;
            }
        }
        for (result, ..) in &found {
            serde_json::to_writer(&mut jsonl, result)?;
            jsonl.write_all(b"\n")?;
        }
        if rounds == 0 {
            given = found.iter().map(|(result, ..)| result).filter(|result| result.phase == "extra").cloned().collect();
        }
        cases += found.len();
        rounds += 1;
        if let Some(dir) = &options.corpus {
            for bug in bugs.iter().filter(|bug| is_new(bug)) {
                corpus::write(dir, bug)?;
            }
        }
        let grammars = file.phases.grammar && !file.grammars.is_empty() && options.budget.is_none();
        if grammars {
            workers[0].iter_mut().for_each(|slot| slot.engine.use_undirected(false));
            if let Err(error) = grammar_run::run_grammars(&file, &mut workers[0], &schemas, &file.out) {
                // Told once the report on everything else is written.
                failed = Some(error.context("running the grammar's sentences"));
            }
        }
        let names: Vec<String> = workers[0].iter().map(|slot| slot.name.clone()).collect();
        // The report shows one round's cases; bugs and statistics are of all of them.
        let failing = |round: &Round| round.cases.iter().filter(|(result, ..)| result.verdicts.values().any(Verdict::is_bug)).count();
        let round = Round { seed, cases: found, names, description };
        if last.as_ref().is_none_or(|last| failing(&round) > failing(last)) {
            last = Some(round);
        }
        let new = bugs.iter().filter(|bug| is_new(bug)).count();
        if options.budget.is_none()
            || options.only_given
            // A round that spends most of what is left on loading data finds nothing.
            || deadline.is_some_and(|deadline| deadline.saturating_duration_since(Instant::now()) < loading * 3)
            || options.max_new_bugs.is_some_and(|most| new >= most)
        {
            break;
        }
    }

    let round = last.expect("a run has a round");
    let results: Vec<CaseResult> = round.cases.iter().map(|(result, ..)| result.clone()).collect();
    jsonl.flush()?;
    let (unsettled, settled): (Vec<&Bug>, Vec<&Bug>) = bugs.iter().partition(|bug| is_unsettled(bug));
    let (new, old): (Vec<&Bug>, Vec<&Bug>) = settled.into_iter().partition(|bug| is_new(bug));
    let ids = |bugs: &[&Bug]| bugs.iter().map(|bug| bug.id.clone()).collect::<Vec<_>>();
    let restarts: Vec<String> = restarts.iter().filter(|(_, count)| **count > 0).map(|(name, count)| format!("{name} {count}")).collect();
    let header = format!(
        "Seed {}; {cases} cases in {rounds} round(s), {:.0}s; {jobs} jobs; reference {}; {} plan shapes; worker restarts: {}. Repeat with `graphfuzz run --seed {0} --jobs {jobs}`. The cases below are of the round with seed {}.\n\nSchema:\n\n{}\n\nConfiguration:\n\n```yaml\n{}```",
        first.seed,
        started.elapsed().as_secs_f64(),
        first.reference.as_deref().unwrap_or("none"),
        shapes.lock().unwrap().len(),
        if restarts.is_empty() { "none".to_string() } else { restarts.join(", ") },
        round.seed,
        round.description,
        first.raw
    );
    // A reference that checks itself has its own section, after the engines under test.
    let reference = first.reference.clone();
    let mut engines: Vec<String> = round.names.iter().filter(|name| Some(*name) != reference.as_ref()).cloned().collect();
    if let Some(name) = reference.as_ref().filter(|name| first.engines[*name].metamorphic) {
        engines.push(name.clone());
    }
    let base = config_path.parent().unwrap_or(Path::new("."));
    let profile = reference
        .as_ref()
        .map(|name| {
            let engine = &first.engines[name];
            Profile::load(&engine.dialect, base, &engine.supported, &engine.unsupported, engine.syntax.as_ref())
        })
        .transpose()?;
    let mut markdown = report::markdown(&results, &header, &engines, reference.as_deref().zip(profile.as_ref()));
    markdown.push_str(&report::oracles(&oracles));
    let bug_section = report::bugs(&new, &old, &unsettled, &findings, known.is_some());
    markdown = markdown.replacen("\n## Verdicts\n", &format!("\n{bug_section}\n## Verdicts\n"), 1);
    let path = first.out.join("report.md");
    fs::write(&path, &markdown)?;
    let summary = Summary {
        seed: first.seed,
        rounds,
        cases,
        seconds: started.elapsed().as_secs_f64(),
        plan_shapes: shapes.lock().unwrap().len(),
        new: ids(&new),
        known: ids(&old),
        unsettled: ids(&unsettled),
        findings: findings.into_iter().collect(),
        texts,
        given,
        graph,
        report: path.clone(),
        bugs: bugs.clone(),
    };
    fs::write(first.out.join("bugs.json"), serde_json::to_string_pretty(&summary)? + "\n")?;
    let undecided = match summary.unsettled.len() {
        0 => String::new(),
        count => format!(", {count} not reduced in time to tell (use a longer --budget)"),
    };
    eprintln!("{} new bug(s), {} known{undecided}; wrote {}, bugs.json and results.jsonl", summary.new.len(), summary.known.len(), path.display());
    match failed {
        Some(error) => Err(error),
        None => Ok(summary),
    }
}

/// One bug's result from `replay`.
#[derive(Serialize)]
pub struct Replayed {
    pub id: String,
    pub engine: String,
    pub oracle: String,
    pub was: Status,
    /// `fails` as recorded, `passes`, or why it could not be judged.
    pub now: String,
    pub query: String,
}

/// Runs every bug of a corpus again, each on its own data. `update` records what now passes as fixed.
pub fn replay(config_path: &Path, dir: &Path, engines: Option<&BTreeSet<String>>, jobs: usize, update: bool) -> Result<Vec<Replayed>> {
    let file = FileConfig::load(Some(config_path))?;
    let bugs: Vec<(PathBuf, Bug)> = corpus::read_dir(dir)?.into_iter().filter(|(_, bug)| engines.is_none_or(|names| names.contains(&bug.engine))).collect();
    // A remote database holds one graph at a time, so bugs that load one take turns.
    let remote = |bug: &Bug| {
        let connector = |name: &str| file.engines.get(name).map(|engine| engine.connector.clone()).unwrap_or_default();
        connector(&bug.engine) != "duckgql" || (bug.replay.reference && file.reference.as_deref().map(connector).as_deref() != Some("duckgql"))
    };
    let turn = Mutex::new(());
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, Replayed)>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for job in 0..jobs.max(1) {
            let (file, bugs, turn, next, results, remote) = (&file, &bugs, &turn, &next, &results, &remote);
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some((_, bug)) = bugs.get(index) else { break };
                    let guard = remote(bug).then(|| turn.lock());
                    let now = match replay_one(file, config_path, bug, job) {
                        Ok(Some(true)) => "fails".to_string(),
                        Ok(Some(false)) => "passes".to_string(),
                        Ok(None) => format!("skipped: {} is not enabled", bug.engine),
                        Err(error) => format!("skipped: {error:#}"),
                    };
                    drop(guard);
                    let query = bug.replay.statements.iter().map(render::gql).collect::<Vec<_>>().join("; ");
                    let replayed = Replayed { id: bug.id.clone(), engine: bug.engine.clone(), oracle: bug.oracle.clone(), was: bug.status, now, query };
                    results.lock().unwrap().push((index, replayed));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(index, _)| *index);
    if update {
        for (index, result) in &results {
            let (path, bug) = &bugs[*index];
            let status = match result.now.as_str() {
                "fails" => Status::Open,
                "passes" => Status::Fixed,
                _ => continue,
            };
            if status != bug.status {
                fs::write(path, serde_json::to_string_pretty(&Bug { status, ..bug.clone() })? + "\n")?;
            }
        }
    }
    Ok(results.into_iter().map(|(_, result)| result).collect())
}

/// Whether a bug still fails; None if its engine is not available here.
fn replay_one(file: &FileConfig, config_path: &Path, bug: &Bug, job: usize) -> Result<Option<bool>> {
    let mut file = file.clone();
    let reference = file.reference.clone().filter(|_| bug.replay.reference);
    file.engines.retain(|name, engine| (*name == bug.engine || Some(name) == reference.as_ref()) && engine.enabled && engine::compiled_in(&engine.connector));
    if !file.engines.contains_key(&bug.engine) {
        return Ok(None);
    }
    file.reference = reference;
    let schema = bug.replay.schema()?;
    let has_undirected = schema.edges.iter().any(|edge| edge.undirected);
    let mut directed = schema.clone();
    directed.edges.retain(|edge| !edge.undirected);
    let mut data = schema.data.clone();
    data.edges.retain(|edge| !edge.undirected);
    let schemas = Schemas { compared: directed.with_fixture(data), undirected: schema };
    let base = config_path.parent().unwrap_or(Path::new("."));
    let mut slots = Vec::new();
    for (name, config) in &file.engines {
        let profile = Profile::load(&config.dialect, base, &config.supported, &config.unsupported, config.syntax.as_ref())?;
        let mut engine = engine::connect(name, config, base, Duration::from_millis(file.timeout_ms), job)?;
        engine.setup(&schemas.compared, &schemas.undirected, &profile, true)?;
        engine.use_undirected(has_undirected);
        let mut variants: Vec<_> = config.variants.clone().into_iter().collect();
        variants.extend(engine.variants());
        let different_edges = config.match_mode.as_deref().map(|mode| mode == "different_edges").unwrap_or(profile.name != "gql");
        slots.push(Slot {
            name: name.clone(),
            engine,
            profile,
            metamorphic: true,
            undirected_graph: false,
            variants,
            different_edges,
            plans: false,
            rewrites: 0,
            oracles: BTreeMap::new(),
            deadline: None,
            rng: Rng::new(0),
        });
    }
    let target = slots.iter().position(|slot| slot.name == bug.engine).context("the engine")?;
    let reference = reference_of(&file, &slots).filter(|index| *index != target);
    let schema = if has_undirected { &schemas.undirected } else { &schemas.compared };
    // The index oracle compares two states of the database, not two queries.
    if let Verdict::Metamorphic { oracle, .. } = &bug.replay.verdict
        && oracle == "index"
    {
        let slot = &mut slots[target];
        let text = render::render(&bug.replay.statements[0], &slot.profile);
        let before = slot.engine.read(&text)?.rows().cloned();
        let (create, drop) = slot.engine.indexes(schema);
        for statement in &create {
            slot.engine.execute(statement)?;
        }
        let after = slot.engine.read(&text)?.rows().cloned();
        for statement in &drop {
            slot.engine.execute(statement)?;
        }
        return Ok(Some(matches!((before, after), (Some(before), Some(after)) if !same_rows(&before, &after, false))));
    }
    let verdict = Checker { slots: &mut slots, reference, schema }.check_one(target, &bug.replay.generated(), &bug.replay.verdict)?;
    Ok(Some(check::same_failure(&bug.replay.verdict, &verdict)))
}
