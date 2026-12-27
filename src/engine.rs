//! Engines under test and the reference engine, behind one interface. A connector knows how to reach an
//! engine and load the fixture into it; the engine's dialect profile says how to write queries for it.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;

#[cfg(feature = "age")]
use crate::age::Age;
use crate::ast::Lit;
use crate::bolt::Bolt;
use crate::falkor::Falkor;
use crate::guard::Guard;
use crate::neo::{Neo, TRANSPORT_ERROR};
use crate::plan::Plan;
use crate::profile::Profile;
use crate::render;
use crate::schema::{Schema, Ty};
use crate::spanner::Spanner;
use crate::value::{Row, Val};
use crate::worker::{RunOutcome, Statement, StatementResult, Worker};

/// What one statement did.
#[derive(Clone, Debug)]
pub enum Outcome {
    Rows {
        columns: Vec<String>,
        rows: Vec<Row>,
    },
    Done,
    Error(String),
    Crash(String),
    Timeout,
    /// The engine could not be reached, or its answer read.
    Transport(String),
}

impl Outcome {
    pub fn rows(&self) -> Option<&Vec<Row>> {
        match self {
            Outcome::Rows { rows, .. } => Some(rows),
            _ => None,
        }
    }

    fn from_statement(result: StatementResult) -> Outcome {
        match result {
            StatementResult::Rows { columns, rows } => Outcome::Rows { columns, rows },
            StatementResult::Done => Outcome::Done,
            StatementResult::Error(message) if message.starts_with(TRANSPORT_ERROR) => Outcome::Transport(message),
            StatementResult::Error(message) => Outcome::Error(message),
        }
    }
}

/// What a transaction that was rolled back showed.
#[derive(Clone, Debug, Default)]
pub struct Trial {
    /// Each modification's outcome, up to the first that failed.
    pub steps: Vec<Outcome>,
    /// The reads in the transaction, after every modification.
    pub inside: Vec<Outcome>,
    /// The same reads from another session while the transaction was open; empty if they were not asked for.
    pub outside: Vec<Outcome>,
}

pub trait Engine: Send {
    /// Connects, and loads the schema's data in the engine's dialect, replacing whatever it held; without `load`,
    /// a remote database is taken to hold it already, as another job loaded it. `undirected` is the schema with
    /// undirected edge types, for an engine that also holds that graph.
    fn setup(&mut self, schema: &Schema, undirected: &Schema, profile: &Profile, load: bool) -> Result<()>;
    fn read(&mut self, query: &str) -> Result<Outcome>;
    /// Whether `read_with` accepts `before`/`after` setting statements.
    fn supports_settings(&self) -> bool {
        false
    }
    /// Reads with settings: `before` runs first in the same session, and `after` restores the defaults.
    fn read_with(&mut self, before: &[String], query: &str, after: &[String]) -> Result<Outcome> {
        if !before.is_empty() || !after.is_empty() {
            bail!("this connector takes no setting statements; give the variant `options` instead");
        }
        self.read(query)
    }
    /// Whether every connection has a database of its own, so that workers can load data at once.
    fn embedded(&self) -> bool {
        false
    }
    /// Whether data modification can run in a transaction that is rolled back.
    fn transactional(&self) -> bool;
    /// Runs data modifications and then `reads` in one transaction, and rolls it back. Another session
    /// runs the reads `outside` before the rollback.
    fn rolled_back(&mut self, steps: &[String], reads: &[String], outside: &[String]) -> Result<Trial>;
    /// Runs any statement, reading its rows if it has any, in a transaction that is rolled back.
    fn sandboxed(&mut self, statement: &str) -> Result<Outcome>;
    /// Runs a statement and keeps its effect: an index or a constraint.
    fn execute(&mut self, statement: &str) -> Result<Outcome>;
    /// The query's plan; None if the engine shows none for it.
    fn plan(&mut self, _query: &str) -> Result<Option<Plan>> {
        Ok(None)
    }
    /// The statements that index the schema's properties, and those that undo them.
    fn indexes(&self, _schema: &Schema) -> (Vec<String>, Vec<String>) {
        (vec![], vec![])
    }
    /// Variants the connector itself offers, beside config.yml's.
    fn variants(&self) -> Vec<(String, Variant)> {
        vec![]
    }
    /// What went wrong while loading the data that the connector worked around: each is a bug in the engine.
    fn findings(&self) -> Vec<String> {
        vec![]
    }
    /// Has the next setups load only the graph in use, and its copies for variants if `variants` says so: shrinking
    /// loads data again and again. None goes back to everything.
    fn load_only(&mut self, _variants: Option<bool>) {}
    /// Chooses the graph with an undirected edge type, for engines that hold one.
    fn use_undirected(&mut self, _undirected: bool) {}
    fn restarts(&self) -> usize {
        0
    }
}

/// An engine's entry in config.yml.
#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct EngineConfig {
    /// One of CONNECTORS.
    pub connector: String,
    /// A built-in profile (gql, cypher25, opencypher) or a profile file, relative to config.yml.
    pub dialect: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
    /// Features the engine has beyond its dialect profile.
    #[serde(default)]
    pub supported: Vec<String>,
    /// Features the engine lacks beyond its dialect profile.
    #[serde(default)]
    pub unsupported: Vec<String>,
    /// Syntax settings that override the profile's.
    #[serde(default)]
    pub syntax: Option<serde_yaml::Value>,
    /// Check the engine against itself with rewrites that must not change an answer.
    #[serde(default)]
    pub metamorphic: bool,
    /// Planner and runtime settings each query is also run under; any difference from the default answer is
    /// a bug. Checked with `metamorphic`.
    #[serde(default)]
    pub variants: BTreeMap<String, Variant>,
    /// Whether a MATCH that names no match mode may use one edge twice: `different_edges` (Cypher's
    /// relationship uniqueness) or `repeatable_elements` (GQL's default). By default, from the dialect.
    #[serde(default)]
    pub match_mode: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// The database or graph to use, for connectors whose servers have several; the server's default otherwise.
    #[serde(default)]
    pub database: Option<String>,
    /// Extra HTTP headers, for an endpoint behind an authenticating proxy.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Where an embedded engine keeps its database, relative to config.yml.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Loading the fixture deletes everything in a remote database; it must be allowed explicitly.
    #[serde(default)]
    pub allow_wipe: bool,
}

/// One planner or runtime setting to run queries under.
#[derive(Deserialize, Debug, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct Variant {
    /// Text after the dialect's prefix, as `planner=dp` after Neo4j's `CYPHER 25`.
    #[serde(default)]
    pub options: String,
    /// Statements run before the query in the same session, as `PRAGMA disable_optimizer`.
    #[serde(default)]
    pub before: Vec<String>,
    /// Statements run after it, to restore the defaults.
    #[serde(default)]
    pub after: Vec<String>,
}

fn enabled() -> bool {
    true
}

pub const CONNECTORS: &[&str] = &["duckgql", "ladybug", "neo4j_http", "bolt", "falkordb", "age", "spanner", "opencypher_http"];

/// Whether this build includes a connector; the embedded engines are cargo features.
#[allow(clippy::match_like_matches_macro)] // which arms are constant depends on the features
pub fn compiled_in(connector: &str) -> bool {
    match connector {
        "duckgql" => cfg!(feature = "duckgql"),
        "ladybug" => cfg!(feature = "ladybug"),
        "age" => cfg!(feature = "age"),
        _ => true,
    }
}

pub fn connect(name: &str, config: &EngineConfig, base: &std::path::Path, timeout: Duration, job: usize) -> Result<Box<dyn Engine>> {
    let remote: Box<dyn Engine> = match config.connector.as_str() {
        "duckgql" => return Ok(Box::new(DuckGql { worker: None, timeout, graph: "fuzz", only: None, findings: vec![] })),
        "ladybug" => {
            let path = base.join(config.path.clone().unwrap_or_else(|| PathBuf::from(format!("runs/{name}.lbdb"))));
            // Each job has a database of its own.
            let path = if job == 0 { path } else { path.with_extension(format!("{job}.lbdb")) };
            return Ok(Box::new(Ladybug { worker: None, timeout, path }));
        }
        "neo4j_http" => {
            require_wipe(name, config)?;
            let url = config.url.clone().unwrap_or_else(|| "http://localhost:7474".to_string());
            // A password left out of config.yml is read from NEO4J_PASSWORD.
            let password = config.password.clone().or_else(|| std::env::var("NEO4J_PASSWORD").ok()).unwrap_or_default();
            let neo = Neo::new(&url, config.user.as_deref().unwrap_or("neo4j"), &password, timeout * 3);
            Box::new(Neo4jHttp { neo })
        }
        "bolt" => {
            require_wipe(name, config)?;
            let url = config.url.clone().unwrap_or_else(|| "bolt://localhost:7687".to_string());
            let password = config.password.clone().or_else(|| std::env::var("NEO4J_PASSWORD").ok()).unwrap_or_default();
            Box::new(Bolt::new(&url, config.user.as_deref().unwrap_or(""), &password, config.database.clone(), timeout)?)
        }
        // These two and Spanner keep to a graph or database of graphfuzz's own, so they need no permission to wipe.
        "falkordb" => {
            let url = config.url.as_deref().unwrap_or("redis://localhost:6379");
            let (user, password) = (config.user.as_deref().unwrap_or(""), config.password.as_deref().unwrap_or(""));
            Box::new(Falkor::new(url, user, password, config.database.clone(), timeout, job)?)
        }
        #[cfg(feature = "age")]
        "age" => {
            let url = config.url.clone().with_context(|| format!("engine {name}: age needs a url, as postgres://user:password@localhost:5432/postgres"))?;
            Box::new(Age::new(&url, config.database.clone(), timeout))
        }
        "spanner" => {
            let url = config.url.as_deref().unwrap_or("http://localhost:9020/v1/projects/graphfuzz/instances/graphfuzz");
            Box::new(Spanner::new(url, config.database.clone(), config.headers.clone(), timeout * 3)?)
        }
        "opencypher_http" => {
            require_wipe(name, config)?;
            let url = config.url.clone().with_context(|| format!("engine {name}: opencypher_http needs a url"))?;
            Box::new(OpenCypherHttp::new(url, config.headers.clone(), timeout * 3))
        }
        other => bail!("engine {name}: unknown connector '{other}' ({})", CONNECTORS.join(", ")),
    };
    Ok(Box::new(Guard::new(remote)))
}

fn require_wipe(name: &str, config: &EngineConfig) -> Result<()> {
    if !config.allow_wipe {
        bail!("engine {name}: loading the fixture deletes everything in its database; set allow_wipe: true to allow that");
    }
    Ok(())
}

fn worker_outcomes(outcome: RunOutcome, count: usize) -> Vec<Outcome> {
    match outcome {
        RunOutcome::Results(results) => results.into_iter().map(Outcome::from_statement).collect(),
        RunOutcome::Crash(detail) => vec![Outcome::Crash(detail); count],
        RunOutcome::Timeout => vec![Outcome::Timeout; count],
    }
}

/// The query's outcome among a variant's statements; a setting that fails is a configuration error.
fn setting_outcome(outcomes: Vec<Outcome>, query: usize) -> Result<Outcome> {
    for (index, outcome) in outcomes.iter().enumerate() {
        if index != query
            && let Outcome::Error(message) = outcome
        {
            bail!("a variant's setting statement failed: {message}");
        }
    }
    Ok(outcomes[query].clone())
}

// ------------------------------------------------------------------------- DuckGQL

/// DuckGQL in a worker, with two graphs: `fuzz`, which other engines also hold, and `fuzzu`, which adds an
/// undirected edge type. Each has a copy in DuckGQL's other storage layout, `fuzz_wide` and `fuzzu_wide`.
struct DuckGql {
    worker: Option<Worker>,
    timeout: Duration,
    graph: &'static str,
    /// What `load_only` asked for.
    only: Option<bool>,
    /// Also says that DECIMAL properties fail, so later setups do not try them again.
    findings: Vec<String>,
}

/// A value GQL text cannot give DuckGQL's INSERT, as DuckDB SQL writes it.
fn sql_value(value: &Lit) -> Option<String> {
    Some(match value {
        Lit::Date(text) => format!("DATE '{text}'"),
        Lit::LocalDateTime(text) => format!("TIMESTAMP '{text}'"),
        Lit::ZonedDateTime(text) => format!("TIMESTAMPTZ '{text}'"),
        Lit::Float(value) if value.is_nan() => "'NaN'::DOUBLE".to_string(),
        Lit::Float(value) if value.is_infinite() => format!("'{}Infinity'::DOUBLE", if *value < 0.0 { "-" } else { "" }),
        // DuckGQL cannot read a number this close to zero in GQL text ("stod: out of range"). Queries still use them.
        Lit::Float(value) if value.is_subnormal() => format!("{value:e}::DOUBLE"),
        _ => return None,
    })
}

/// One of DuckGQL's graphs: its name, its number in creation order, and how it is stored.
struct Store<'a> {
    name: String,
    id: usize,
    schema: &'a Schema,
    wide: bool,
    /// Declare DECIMAL properties as FLOAT64.
    decimal_as_float: bool,
}

impl Store<'_> {
    fn statements(&self, profile: &Profile) -> Vec<String> {
        let Store { name, id, schema, wide, .. } = self;
        let mut statements = vec![format!("SET gql_managed_storage = '{}'", if *wide { "wide" } else { "partitioned" })];
        statements.push(schema.gql_create_graph(name, |ty| if ty == Ty::Decimal && self.decimal_as_float { "FLOAT64" } else { ty.gql_name() }));
        statements.push(format!("SESSION SET GRAPH {name}"));
        statements.extend(schema.one_insert(|value| sql_value(value).is_none()).iter().map(|query| render::render(query, profile)));
        // The rest go in with SQL on the graph's tables: one per node and edge type, or one for all nodes and one
        // for all edges. Element ids grow in the order elements were inserted. Elements that set the same columns
        // share a statement, as this runs for every worker, restart and step of shrinking.
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut updates: BTreeMap<(String, &str, Vec<&'static str>), Vec<String>> = BTreeMap::new();
        let mut update = |table: String, key: &'static str, props: &[(&'static str, Lit)]| {
            let position = counts.entry(table.clone()).or_default();
            *position += 1;
            let (names, mut values): (Vec<&str>, Vec<String>) = props.iter().filter_map(|(prop, value)| sql_value(value).map(|value| (*prop, value))).unzip();
            if !names.is_empty() {
                values.insert(0, position.to_string());
                updates.entry((table, key, names)).or_default().push(format!("({})", values.join(", ")));
            }
        };
        for node in &schema.data.nodes {
            let index = schema.nodes.iter().position(|ty| ty.label == node.label).unwrap_or(0);
            update(if *wide { format!("gql_data.graph_{id}_vertices") } else { format!("gql_data.graph_{id}_v_{index}") }, "__gql_id", &node.props);
        }
        for edge in &schema.data.edges {
            let index = schema.edges.iter().position(|ty| ty.label == edge.label).unwrap_or(0);
            update(if *wide { format!("gql_data.graph_{id}_edges") } else { format!("gql_data.graph_{id}_e_{index}") }, "__gql_edge_id", &edge.props);
        }
        for ((table, key, names), rows) in updates {
            let list = |item: &dyn Fn(&str) -> String| names.iter().map(|name| item(name)).collect::<Vec<_>>().join(", ");
            statements.push(format!(
                "UPDATE {table} SET {} FROM (VALUES {}) AS new_values(new_position, {}), (SELECT \"{key}\" AS new_key, row_number() OVER (ORDER BY \"{key}\") AS old_position FROM {table}) AS positions \
                 WHERE new_position = old_position AND {table}.\"{key}\" = new_key",
                list(&|name| format!("\"{name}\" = new_values.\"{name}\"")),
                rows.join(", "),
                list(&|name| format!("\"{name}\"")),
            ));
        }
        statements
    }
}

fn effect(sql: &str) -> Statement {
    Statement { sql: sql.to_string(), read: false, outside: false }
}

fn reading(sql: &str) -> Statement {
    Statement { sql: sql.to_string(), read: true, outside: false }
}

/// Runs a transaction in a worker and splits what it returned.
fn worker_trial(worker: &mut Worker, before: Vec<Statement>, outside: Vec<Statement>, begin: &str, steps: &[String], reads: &[String]) -> Result<Trial> {
    let first = before.len() + 1;
    let mut statements = before;
    statements.push(effect(begin));
    statements.extend(steps.iter().map(|sql| effect(sql)));
    statements.extend(reads.iter().map(|sql| reading(sql)));
    let from = statements.len();
    let to = from + outside.len();
    statements.extend(outside);
    statements.push(effect("ROLLBACK"));
    let outcomes = worker_outcomes(worker.run(&statements)?, statements.len());
    let mut done = outcomes[first..first + steps.len()].to_vec();
    if let Some(failed) = done.iter().position(|outcome| !matches!(outcome, Outcome::Done | Outcome::Rows { .. })) {
        done.truncate(failed + 1);
    }
    Ok(Trial { steps: done, inside: outcomes[first + steps.len()..from].to_vec(), outside: outcomes[from..to].to_vec() })
}

impl DuckGql {
    fn worker(&mut self) -> &mut Worker {
        self.worker.as_mut().expect("setup comes first")
    }

    fn select(&self) -> Statement {
        effect(&format!("SESSION SET GRAPH {}", self.graph))
    }

    /// Notes that the default layout cannot hold DECIMAL. The data stays, in the layout that takes it; the default
    /// layout holds the same numbers as FLOAT64.
    fn decimal_fails(&mut self, failure: &str) {
        if failure.contains("INTERNAL Error") {
            self.findings = vec![format!(
                "DuckGQL's default (partitioned) storage fails on a graph type with a DECIMAL property, so this run declares them FLOAT64 there and \
                 keeps DECIMAL only in the wide_storage variant: {}",
                failure.lines().next().unwrap_or("")
            )];
        }
    }

    /// A setting statement with {graph} standing for the graph in use.
    fn setting(&self, sql: &str) -> Statement {
        effect(&sql.replace("{graph}", self.graph))
    }
}

impl Engine for DuckGql {
    fn embedded(&self) -> bool {
        true
    }

    fn setup(&mut self, schema: &Schema, undirected: &Schema, profile: &Profile, _load: bool) -> Result<()> {
        let graphs = [("fuzz", schema, false), ("fuzzu", undirected, false), ("fuzz_wide", schema, true), ("fuzzu_wide", undirected, true)];
        let decimal =
            schema.nodes.iter().flat_map(|node| &node.props).chain(undirected.edges.iter().flat_map(|edge| &edge.props)).any(|prop| prop.ty == Ty::Decimal);
        if decimal && self.findings.is_empty() {
            // Whether the default layout takes DECIMAL shows without any data, which takes seconds to load.
            let empty = schema.clone().with_fixture(crate::schema::Fixture::default());
            let store = Store { name: "fuzz".to_string(), id: 1, schema: &empty, wide: false, decimal_as_float: false };
            let setup = store.statements(profile).iter().map(|sql| effect(sql)).collect();
            let probe = [effect("SESSION SET GRAPH fuzz"), reading("MATCH (n) RETURN count(n.id) AS c0")];
            match Worker::new(vec!["duckgql".to_string()], setup, self.timeout).run(&probe) {
                Err(error) => self.decimal_fails(&error.to_string()),
                Ok(outcome) => {
                    if let Outcome::Error(error) = worker_outcomes(outcome, 2).remove(1) {
                        self.decimal_fails(&error);
                    }
                }
            }
        }
        for decimal_as_float in [false, true] {
            if !decimal_as_float && decimal && !self.findings.is_empty() {
                continue;
            }
            let mut setup = Vec::new();
            // A fresh database numbers its graphs from 1, in the order they are created.
            let wanted = graphs
                .into_iter()
                .filter(|(name, _, wide)| self.only.is_none_or(|variants| name.trim_end_matches("_wide") == self.graph && (variants || !wide)));
            for (position, (name, schema, wide)) in wanted.enumerate() {
                let store = Store { name: name.to_string(), id: position + 1, schema, wide, decimal_as_float: decimal_as_float && !wide };
                setup.extend(store.statements(profile).iter().map(|sql| effect(sql)));
            }
            let mut worker = Worker::new(vec!["duckgql".to_string()], setup, self.timeout);
            let probe = [self.select(), reading("MATCH (n) RETURN count(n.id) AS c0")];
            let failure = match worker.run(&probe) {
                Err(error) => error.to_string(),
                Ok(outcome) => match worker_outcomes(outcome, 2).remove(1) {
                    Outcome::Error(error) => error,
                    _ => {
                        self.worker = Some(worker);
                        return Ok(());
                    }
                },
            };
            if decimal_as_float || !decimal || !failure.contains("INTERNAL Error") {
                bail!("loading the DuckGQL fixture failed: {failure}");
            }
            self.decimal_fails(&failure);
        }
        unreachable!("the second attempt returns either way")
    }

    fn read(&mut self, query: &str) -> Result<Outcome> {
        let statements = [self.select(), reading(query)];
        Ok(worker_outcomes(self.worker().run(&statements)?, 2).remove(1))
    }

    fn supports_settings(&self) -> bool {
        true
    }

    fn read_with(&mut self, before: &[String], query: &str, after: &[String]) -> Result<Outcome> {
        let mut statements = vec![self.select()];
        statements.extend(before.iter().map(|sql| self.setting(sql)));
        statements.push(reading(query));
        statements.extend(after.iter().map(|sql| self.setting(sql)));
        setting_outcome(worker_outcomes(self.worker().run(&statements)?, statements.len()), before.len() + 1)
    }

    fn transactional(&self) -> bool {
        true
    }

    fn rolled_back(&mut self, steps: &[String], reads: &[String], outside: &[String]) -> Result<Trial> {
        let select = self.select();
        let mut other = Vec::new();
        if !outside.is_empty() {
            other.push(Statement { outside: true, ..select.clone() });
            other.extend(outside.iter().map(|sql| Statement { outside: true, ..reading(sql) }));
        }
        let mut trial = worker_trial(self.worker(), vec![select], other, "BEGIN", steps, reads)?;
        if !outside.is_empty() {
            trial.outside.remove(0);
        }
        Ok(trial)
    }

    fn sandboxed(&mut self, statement: &str) -> Result<Outcome> {
        let statements = [self.select(), effect("BEGIN"), reading(statement), effect("ROLLBACK")];
        Ok(worker_outcomes(self.worker().run(&statements)?, 4).remove(2))
    }

    fn execute(&mut self, statement: &str) -> Result<Outcome> {
        let statements = [self.select(), effect(statement)];
        Ok(worker_outcomes(self.worker().run(&statements)?, 2).remove(1))
    }

    fn plan(&mut self, query: &str) -> Result<Option<Plan>> {
        let Outcome::Rows { rows, .. } = self.read(&format!("EXPLAIN (FORMAT JSON) {query}"))? else { return Ok(None) };
        let Some(Val::Str(text)) = rows.first().and_then(|row| row.last()) else { return Ok(None) };
        Ok(serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|value| value.as_array().and_then(|roots| roots.first()).and_then(|root| Plan::from_json(root, "name"))))
    }

    fn indexes(&self, schema: &Schema) -> (Vec<String>, Vec<String>) {
        let mut create = Vec::new();
        let mut drop = Vec::new();
        for (index, node) in schema.nodes.iter().enumerate() {
            for prop in &node.props {
                let name = format!("graphfuzz_v{index}_{}", prop.name);
                let unique = if prop.name == "id" { "UNIQUE " } else { "" };
                create.push(format!("CREATE {unique}INDEX {name} ON gql_data.graph_1_v_{index}(\"{}\")", prop.name));
                drop.push(format!("DROP INDEX gql_data.{name}"));
            }
        }
        for (index, edge) in schema.edges.iter().enumerate() {
            for prop in &edge.props {
                let name = format!("graphfuzz_e{index}_{}", prop.name);
                create.push(format!("CREATE INDEX {name} ON gql_data.graph_1_e_{index}(\"{}\")", prop.name));
                drop.push(format!("DROP INDEX gql_data.{name}"));
            }
        }
        (create, drop)
    }

    fn variants(&self) -> Vec<(String, Variant)> {
        let before = vec!["SESSION SET GRAPH {graph}_wide".to_string()];
        vec![("wide_storage".to_string(), Variant { before, ..Variant::default() })]
    }

    fn findings(&self) -> Vec<String> {
        self.findings.clone()
    }

    fn load_only(&mut self, variants: Option<bool>) {
        self.only = variants;
    }

    fn use_undirected(&mut self, undirected: bool) {
        self.graph = if undirected { "fuzzu" } else { "fuzz" };
    }

    fn restarts(&self) -> usize {
        self.worker.as_ref().map(|worker| worker.restarts).unwrap_or(0)
    }
}

// ------------------------------------------------------------------------- Ladybug

/// Ladybug through the lbug crate, in a worker. It needs node and relationship tables declared first.
struct Ladybug {
    worker: Option<Worker>,
    timeout: Duration,
    path: PathBuf,
}

fn ladybug_type(ty: Ty) -> &'static str {
    match ty {
        Ty::Int => "INT64",
        Ty::Float => "DOUBLE",
        Ty::Str => "STRING",
        Ty::Bool => "BOOLEAN",
        Ty::Date => "DATE",
        Ty::LocalDateTime => "TIMESTAMP",
        Ty::ZonedDateTime => "TIMESTAMP_TZ",
        Ty::Decimal => "DECIMAL(18,3)",
    }
}

impl Ladybug {
    fn worker(&mut self) -> &mut Worker {
        self.worker.as_mut().expect("setup comes first")
    }
}

impl Engine for Ladybug {
    fn embedded(&self) -> bool {
        true
    }

    fn setup(&mut self, schema: &Schema, _undirected: &Schema, profile: &Profile, _load: bool) -> Result<()> {
        let mut statements = Vec::new();
        for node in &schema.nodes {
            let columns: Vec<String> = node.props.iter().map(|prop| format!("{} {}", prop.name, ladybug_type(prop.ty))).collect();
            statements.push(format!("CREATE NODE TABLE {}({}, PRIMARY KEY(id))", node.label, columns.join(", ")));
        }
        for edge in &schema.edges {
            let mut columns = vec![format!("FROM {} TO {}", edge.source, edge.target)];
            columns.extend(edge.props.iter().map(|prop| format!("{} {}", prop.name, ladybug_type(prop.ty))));
            statements.push(format!("CREATE REL TABLE {}({})", edge.label, columns.join(", ")));
        }
        statements.extend(schema.statements(|_| true).iter().map(|query| render::render(query, profile)));
        let setup = statements.iter().map(|sql| effect(sql)).collect();
        let args = vec!["ladybug".to_string(), "--path".to_string(), self.path.display().to_string()];
        self.worker = Some(Worker::new(args, setup, self.timeout));
        Ok(())
    }

    fn read(&mut self, query: &str) -> Result<Outcome> {
        Ok(worker_outcomes(self.worker().run(&[reading(query)])?, 1).remove(0))
    }

    fn supports_settings(&self) -> bool {
        true
    }

    fn read_with(&mut self, before: &[String], query: &str, after: &[String]) -> Result<Outcome> {
        let mut statements: Vec<Statement> = before.iter().map(|sql| effect(sql)).collect();
        statements.push(reading(query));
        statements.extend(after.iter().map(|sql| effect(sql)));
        setting_outcome(worker_outcomes(self.worker().run(&statements)?, statements.len()), before.len())
    }

    fn transactional(&self) -> bool {
        true
    }

    fn rolled_back(&mut self, steps: &[String], reads: &[String], outside: &[String]) -> Result<Trial> {
        let other = outside.iter().map(|sql| Statement { outside: true, ..reading(sql) }).collect();
        worker_trial(self.worker(), vec![], other, "BEGIN TRANSACTION", steps, reads)
    }

    fn sandboxed(&mut self, statement: &str) -> Result<Outcome> {
        let statements = [effect("BEGIN TRANSACTION"), reading(statement), effect("ROLLBACK")];
        Ok(worker_outcomes(self.worker().run(&statements)?, 3).remove(1))
    }

    fn execute(&mut self, statement: &str) -> Result<Outcome> {
        Ok(worker_outcomes(self.worker().run(&[effect(statement)])?, 1).remove(0))
    }

    fn restarts(&self) -> usize {
        self.worker.as_ref().map(|worker| worker.restarts).unwrap_or(0)
    }
}

// ------------------------------------------------------------------------- Neo4j

struct Neo4jHttp {
    neo: Neo,
}

/// The statements that empty a Cypher database and load the schema's data into it.
pub fn cypher_load(schema: &Schema, profile: &Profile) -> Vec<String> {
    let mut statements = vec!["MATCH (n) DETACH DELETE n".to_string()];
    statements.extend(schema.statements(|_| true).iter().map(|query| render::render(query, profile)));
    statements
}

/// Neo4j's indexes and constraints: a uniqueness constraint on each node type's id, a composite index, and one
/// index per other property, text and range where a property can have both.
pub fn neo4j_indexes(schema: &Schema) -> (Vec<String>, Vec<String>) {
    let mut create = Vec::new();
    let mut drop = Vec::new();
    for node in &schema.nodes {
        let label = node.label;
        create.push(format!("CREATE CONSTRAINT graphfuzz_{label}_id IF NOT EXISTS FOR (n:{label}) REQUIRE n.id IS UNIQUE"));
        drop.push(format!("DROP CONSTRAINT graphfuzz_{label}_id IF EXISTS"));
        let others: Vec<_> = node.props.iter().filter(|prop| prop.name != "id").collect();
        for prop in &others {
            create.push(format!("CREATE INDEX graphfuzz_{label}_{0} IF NOT EXISTS FOR (n:{label}) ON (n.{0})", prop.name));
            drop.push(format!("DROP INDEX graphfuzz_{label}_{} IF EXISTS", prop.name));
            if prop.ty == Ty::Str {
                create.push(format!("CREATE TEXT INDEX graphfuzz_{label}_{0}_text IF NOT EXISTS FOR (n:{label}) ON (n.{0})", prop.name));
                drop.push(format!("DROP INDEX graphfuzz_{label}_{}_text IF EXISTS", prop.name));
            }
        }
        if let [first, second, ..] = others.as_slice() {
            create.push(format!("CREATE INDEX graphfuzz_{label}_pair IF NOT EXISTS FOR (n:{label}) ON (n.{}, n.{})", first.name, second.name));
            drop.push(format!("DROP INDEX graphfuzz_{label}_pair IF EXISTS"));
        }
    }
    for edge in schema.edges.iter().filter(|edge| !edge.undirected) {
        for prop in &edge.props {
            let label = edge.label;
            create.push(format!("CREATE INDEX graphfuzz_{label}_{0} IF NOT EXISTS FOR ()-[e:{label}]-() ON (e.{0})", prop.name));
            drop.push(format!("DROP INDEX graphfuzz_{label}_{} IF EXISTS", prop.name));
        }
    }
    create.push("CALL db.awaitIndexes(60)".to_string());
    (create, drop)
}

impl Neo4jHttp {
    fn run(&self, statement: &str) -> Result<Outcome> {
        // Another job's transaction may hold the locks this one wants; Neo4j says to try again.
        for _ in 0..5 {
            match self.neo.run(statement)? {
                StatementResult::Error(message) if message.starts_with("Neo.TransientError") => std::thread::sleep(Duration::from_millis(50)),
                result => return Ok(Outcome::from_statement(result)),
            }
        }
        Ok(Outcome::from_statement(self.neo.run(statement)?))
    }
}

impl Engine for Neo4jHttp {
    fn setup(&mut self, schema: &Schema, _undirected: &Schema, profile: &Profile, load: bool) -> Result<()> {
        if !load {
            return Ok(());
        }
        // An index a stopped run left behind would hide the difference the index oracle looks for.
        if let Outcome::Rows { rows, .. } =
            self.run("SHOW INDEXES YIELD name, owningConstraint WHERE name STARTS WITH 'graphfuzz_' RETURN name, owningConstraint")?
        {
            for row in rows {
                if let Some(Val::Str(name)) = row.first() {
                    let kind = if matches!(row.get(1), Some(Val::Str(_))) { "CONSTRAINT" } else { "INDEX" };
                    self.run(&format!("DROP {kind} `{name}` IF EXISTS"))?;
                }
            }
        }
        for statement in cypher_load(schema, profile) {
            if let Outcome::Error(error) | Outcome::Transport(error) = self.run(&statement)? {
                bail!("loading the Neo4j fixture failed: {error}\n{statement}");
            }
        }
        Ok(())
    }

    fn read(&mut self, query: &str) -> Result<Outcome> {
        self.run(query)
    }

    fn transactional(&self) -> bool {
        true
    }

    fn rolled_back(&mut self, steps: &[String], reads: &[String], outside: &[String]) -> Result<Trial> {
        for attempt in 0.. {
            let (results, seen) = self.neo.run_rolled_back(steps, reads, outside)?;
            let transient = results.iter().any(|result| matches!(result, StatementResult::Error(message) if message.starts_with("Neo.TransientError")));
            if transient && attempt < 5 {
                std::thread::sleep(Duration::from_millis(50 << attempt));
                continue;
            }
            let mut outcomes: Vec<Outcome> = results.into_iter().map(Outcome::from_statement).collect();
            let inside = outcomes.split_off(steps.len().min(outcomes.len()));
            return Ok(Trial { steps: outcomes, inside, outside: seen.into_iter().map(Outcome::from_statement).collect() });
        }
        unreachable!()
    }

    fn sandboxed(&mut self, statement: &str) -> Result<Outcome> {
        Ok(self.rolled_back(&[statement.to_string()], &[], &[])?.steps.into_iter().next().unwrap_or(Outcome::Done))
    }

    fn execute(&mut self, statement: &str) -> Result<Outcome> {
        self.run(statement)
    }

    fn plan(&mut self, query: &str) -> Result<Option<Plan>> {
        Ok(self.neo.plan(query)?.and_then(|value| Plan::from_json(&value, "operatorType")))
    }

    fn indexes(&self, schema: &Schema) -> (Vec<String>, Vec<String>) {
        neo4j_indexes(schema)
    }
}

// ------------------------------------------------------------------------- openCypher over HTTP

/// An openCypher HTTP endpoint such as Amazon Neptune's `/openCypher`: one query per form-encoded POST,
/// answered with `{"results": [{column: value}, ...]}`. It has no transactions, so data modification is skipped.
struct OpenCypherHttp {
    agent: ureq::Agent,
    url: String,
    headers: BTreeMap<String, String>,
}

impl OpenCypherHttp {
    fn new(url: String, headers: BTreeMap<String, String>, timeout: Duration) -> OpenCypherHttp {
        let config = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(timeout)).build();
        OpenCypherHttp { agent: config.into(), url, headers }
    }

    fn post(&self, query: &str) -> Outcome {
        let mut request = self.agent.post(&self.url);
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        let body: Value = match request.send_form([("query", query)]) {
            Ok(mut response) => match response.body_mut().with_config().limit(256 * 1024 * 1024).read_json() {
                Ok(body) => body,
                Err(error) => return Outcome::Transport(error.to_string()),
            },
            Err(error) => return Outcome::Transport(error.to_string()),
        };
        if let Some(results) = body.get("results").and_then(Value::as_array) {
            let columns: Vec<String> = results.first().and_then(Value::as_object).map(|row| row.keys().cloned().collect()).unwrap_or_default();
            let rows = results.iter().map(|row| columns.iter().map(|column| row.get(column).map(Val::from_json).unwrap_or(Val::Null)).collect()).collect();
            return Outcome::Rows { columns, rows };
        }
        let code = body.get("code").and_then(Value::as_str).unwrap_or("error");
        let message = body.get("detailedMessage").or_else(|| body.get("message")).and_then(Value::as_str).unwrap_or("");
        Outcome::Error(format!("{code}: {message}"))
    }
}

impl Engine for OpenCypherHttp {
    fn setup(&mut self, schema: &Schema, _undirected: &Schema, profile: &Profile, load: bool) -> Result<()> {
        if !load {
            return Ok(());
        }
        for statement in cypher_load(schema, profile) {
            match self.post(&statement) {
                Outcome::Error(error) | Outcome::Transport(error) => bail!("loading the fixture failed: {error}\n{statement}"),
                _ => {}
            }
        }
        Ok(())
    }

    fn read(&mut self, query: &str) -> Result<Outcome> {
        Ok(self.post(query))
    }

    fn transactional(&self) -> bool {
        false
    }

    fn rolled_back(&mut self, _steps: &[String], _reads: &[String], _outside: &[String]) -> Result<Trial> {
        bail!("openCypher over HTTP has no transactions to roll back")
    }

    fn sandboxed(&mut self, _statement: &str) -> Result<Outcome> {
        // A grammar's sentences may modify data, which this endpoint could not undo.
        Ok(Outcome::Transport("no transactions to contain arbitrary sentences".to_string()))
    }

    fn execute(&mut self, statement: &str) -> Result<Outcome> {
        Ok(self.post(statement))
    }
}
