//! Bugs as files. Each has the shrunken data, the query, what was expected and what came back, and the oracle
//! that noticed, so it can be replayed without the run that found it, compared with bugs already known, and
//! read by a person. `corpus/<id>.json` is the bug, and `corpus/<id>.gql` the same as statements to paste.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::ast::{Expr, Query};
use crate::check::{Verdict, signature};
use crate::features;
use crate::generate::Generated;
use crate::render;
use crate::schema::{Fixture, FixtureFile, Schema, SchemaConfig};
use crate::shrink::Failure;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The engine still fails.
    #[default]
    Open,
    /// It did not on the last `replay --update`; from then on, failing again is a regression.
    Fixed,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Bug {
    /// The same for the same bug: a hash of the engine, the oracle, and the reduced query's shape.
    pub id: String,
    pub engine: String,
    /// The verdict's name: mismatch, metamorphic, internal_error, crash or timeout.
    pub class: String,
    /// The oracle that noticed, or a mismatch's cause; for a crash or an error, its message without names.
    pub oracle: String,
    /// The reduced query with its names and values replaced by placeholders.
    pub skeleton: String,
    /// The reduced query's features.
    pub features: Vec<String>,
    /// What the failing plan has that the right one lacks, for oracles that compare plans.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plan_diff: String,
    #[serde(default)]
    pub status: Status,
    /// Time ran out while its query was reduced, so its id says little: the same bug reduced fully has another.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut_short: bool,
    /// The statements in the engine's dialect, and the variant or rewrite that contradicts them.
    pub sent: String,
    pub expected: Vec<String>,
    pub actual: Vec<String>,
    /// How many cases of the run failed this way.
    pub cases: usize,
    /// The seed whose run found it.
    pub seed: u64,
    pub replay: Replay,
}

/// What it takes to run a bug again.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Replay {
    pub schema: SchemaConfig,
    pub fixture: FixtureFile,
    pub statements: Vec<Query>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition: Option<Expr>,
    pub verdict: Verdict,
    /// Whether judging it takes the reference engine.
    pub reference: bool,
}

impl Replay {
    pub fn schema(&self) -> Result<Schema> {
        Ok(self.schema.build(true)?.with_fixture(Fixture::from(&self.fixture)))
    }

    pub fn generated(&self) -> Generated {
        Generated::of(self.statements.clone(), self.partition.clone())
    }
}

/// A query's shape: its text with every name of the schema and every value replaced, and variables numbered in
/// the order they appear, so the same query over another schema reads the same.
pub fn skeleton(statements: &[Query], schema: &Schema) -> String {
    let labels: BTreeSet<&str> = schema
        .nodes
        .iter()
        .flat_map(|node| std::iter::once(node.label).chain(node.extra.iter().copied()))
        .chain(schema.edges.iter().map(|edge| edge.label))
        .collect();
    let props: BTreeSet<&str> =
        schema.nodes.iter().flat_map(|node| &node.props).chain(schema.edges.iter().flat_map(|edge| &edge.props)).map(|prop| prop.name).collect();
    let text = statements.iter().map(render::gql).collect::<Vec<_>>().join("; ");
    let chars: Vec<char> = text.chars().collect();
    let mut vars: Vec<String> = Vec::new();
    let mut result = String::new();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        if c == '\'' {
            at += 1;
            while at < chars.len() && (chars[at] != '\'' || chars.get(at + 1) == Some(&'\'')) {
                at += if chars[at] == '\'' { 2 } else { 1 };
            }
            at += 1;
            result.push('1');
        } else if c.is_ascii_digit() {
            while at < chars.len() && (chars[at].is_ascii_alphanumeric() || chars[at] == '.') {
                at += 1;
            }
            result.push('1');
        } else if c.is_alphabetic() || c == '_' {
            let start = at;
            while at < chars.len() && (chars[at].is_alphanumeric() || chars[at] == '_') {
                at += 1;
            }
            let word: String = chars[start..at].iter().collect();
            let after_dot = start > 0 && chars[start - 1] == '.';
            if labels.contains(word.as_str()) {
                result.push('L');
            } else if matches!(word.as_str(), "TRUE" | "FALSE") {
                result.push('1');
            } else if after_dot || (props.contains(word.as_str()) && chars.get(at) == Some(&':')) {
                result.push_str(if word == "id" { "id" } else { "p" });
            } else if word.chars().all(|c| c.is_uppercase() || c == '_' || c.is_ascii_digit()) || chars.get(at) == Some(&'(') {
                result.push_str(&word);
            } else {
                let index = vars.iter().position(|var| *var == word).unwrap_or_else(|| {
                    vars.push(word);
                    vars.len() - 1
                });
                result.push_str(&format!("v{index}"));
            }
        } else {
            result.push(c);
            at += 1;
        }
    }
    result
}

/// FNV-1a: ids are kept in files, so the hash must not change with the Rust version.
pub fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ byte as u64).wrapping_mul(0x0100_0000_01b3))
}

/// A verdict's part in a bug's identity.
fn oracle(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Metamorphic { oracle, detail, .. } if oracle.starts_with("internal_error") => signature(detail),
        // A reading with a name is one difference, whichever oracle came upon it.
        Verdict::Metamorphic { oracle, .. } => oracle.split_once('@').map_or(oracle.as_str(), |(_, reading)| reading).to_string(),
        Verdict::Mismatch { cause, .. } => cause.clone().unwrap_or_else(|| "differential".to_string()),
        Verdict::TargetRejects { message, .. } | Verdict::TargetOnlyError { message, .. } => signature(message),
        Verdict::Crash(detail) => signature(detail),
        other => other.name().to_string(),
    }
}

impl Bug {
    pub fn new(engine: &str, failure: &Failure, sent: String, plan_diff: String, cases: usize, seed: u64, reference: bool) -> Bug {
        let statements: Vec<Query> = failure.generated.all().cloned().collect();
        let class = failure.verdict.name().to_string();
        let oracle = oracle(&failure.verdict);
        let skeleton = skeleton(&statements, &failure.schema);
        // An internal error is one bug however it is reached; a wrong answer is told apart by its query.
        let named = matches!(&failure.verdict, Verdict::Metamorphic { oracle, .. } if oracle.contains('@'));
        let shape = if class == "internal_error" || named { "" } else { skeleton.as_str() };
        let id = format!("{engine}-{:012x}", fnv(&[engine, &class, &oracle, shape, &plan_diff].join("\u{1}")) & 0xffff_ffff_ffff);
        let (expected, actual) = match &failure.verdict {
            Verdict::Metamorphic { expected, actual, .. } => (expected.clone(), actual.clone()),
            Verdict::Mismatch { target, reference, .. } => (reference.clone(), target.clone()),
            Verdict::Crash(detail) => (vec![], vec![format!("crash: {detail}")]),
            Verdict::Timeout => (vec![], vec!["timeout".to_string()]),
            Verdict::TargetRejects { message, .. } | Verdict::TargetOnlyError { message, .. } => (vec![], vec![message.clone()]),
            _ => (vec![], vec![]),
        };
        let detail = match &failure.verdict {
            Verdict::Metamorphic { variant, detail, .. } if *variant != sent => format!("{sent}\n-- {detail}:\n{variant}"),
            Verdict::Metamorphic { detail, .. } => format!("{sent}\n-- {detail}"),
            _ => sent,
        };
        Bug {
            id,
            engine: engine.to_string(),
            class,
            oracle,
            skeleton,
            features: statements.iter().flat_map(features::of).collect::<BTreeSet<_>>().into_iter().map(String::from).collect(),
            plan_diff,
            status: Status::Open,
            cut_short: failure.cut_short,
            sent: detail,
            expected,
            actual,
            cases,
            seed,
            replay: Replay {
                schema: failure.schema.to_config(),
                fixture: FixtureFile::from(&failure.schema.data),
                statements,
                partition: failure.generated.partition.clone(),
                verdict: failure.verdict.clone(),
                reference,
            },
        }
    }

    /// Whether a baseline without this bug cannot tell that it is new: a wrong answer whose reduction was cut short.
    /// A crash or an internal error is told by its message.
    pub fn unsettled(&self) -> bool {
        self.cut_short && !matches!(self.class.as_str(), "crash" | "internal_error")
    }

    /// What a person or an agent needs of a bug, without what only a replay reads.
    pub fn brief(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id, "engine": self.engine, "class": self.class, "oracle": self.oracle, "cases": self.cases, "features": self.features,
            "query": self.replay.statements.iter().map(render::gql).collect::<Vec<_>>(),
            "expected": self.expected, "actual": self.actual,
            "script": self.script().unwrap_or_else(|error| error.to_string()),
        })
    }

    /// The bug as statements: the graph, the data in one INSERT, and the query, with what came back.
    pub fn script(&self) -> Result<String> {
        let schema = self.replay.schema()?;
        let rows = |rows: &[String]| rows.iter().map(|row| format!("--   {row}\n")).collect::<String>();
        let mut text = format!("-- {}: {} on {}, noticed by {}\n", self.id, self.class, self.engine, self.oracle);
        text.push_str(&format!("{};\nSESSION SET GRAPH g;\n", schema.gql_create_graph("g", crate::schema::Ty::gql_name)));
        if let Some(insert) = schema.one_insert(|_| true) {
            text.push_str(&format!("{};\n", render::gql(&insert)));
        }
        for statement in &self.replay.statements {
            text.push_str(&format!("{};\n", render::gql(statement)));
        }
        let compared = match &self.replay.verdict {
            Verdict::Metamorphic { variant, detail, .. } => {
                text.push_str(&format!("-- {detail}\n"));
                let own = self.replay.statements.iter().any(|statement| variant.ends_with(&render::gql(statement)));
                if !own && !variant.is_empty() {
                    text.push_str(&format!("{variant};\n"));
                }
                !own
            }
            _ => false,
        };
        let (left, right) = if compared { ("the first answer", "the second") } else { ("expected", "actual") };
        text.push_str(&format!("-- {left} ({} rows shown):\n{}", self.expected.len(), rows(&self.expected)));
        text.push_str(&format!("-- {right} ({} rows shown):\n{}", self.actual.len(), rows(&self.actual)));
        Ok(text)
    }
}

/// Bugs already known, by a baseline file or a corpus directory.
#[derive(Default)]
pub struct Known {
    bugs: Vec<Bug>,
    /// Only the same id counts as known; otherwise a query that contains a known bug's features does too.
    strict: bool,
}

/// The fields of a bug that identify it, which is all a baseline needs to have.
#[derive(Deserialize)]
#[serde(untagged)]
enum BaselineFile {
    Bugs(Vec<Bug>),
    Run { bugs: Vec<Bug> },
}

impl Known {
    pub fn load(path: &Path, strict: bool) -> Result<Known> {
        let bugs = if path.is_dir() {
            read_dir(path)?.into_iter().map(|(_, bug)| bug).collect()
        } else {
            let text = fs::read_to_string(path).with_context(|| format!("reading the baseline {}", path.display()))?;
            match serde_json::from_str(&text).with_context(|| format!("parsing the baseline {}", path.display()))? {
                BaselineFile::Bugs(bugs) | BaselineFile::Run { bugs } => bugs,
            }
        };
        Ok(Known { bugs, strict })
    }

    /// The known bug this is: the same id, or the same oracle on a query that has all of the known one's features
    /// and more, as a reduction may stop early. A bug marked fixed is never known: its return is a regression.
    pub fn find(&self, bug: &Bug) -> Option<&Bug> {
        let includes = |known: &Bug| {
            let features: BTreeSet<&String> = bug.features.iter().collect();
            known.engine == bug.engine
                && known.class == bug.class
                && known.oracle == bug.oracle
                && (known.class == "internal_error" || (!known.features.is_empty() && known.features.iter().all(|feature| features.contains(feature))))
        };
        self.bugs.iter().filter(|known| known.status == Status::Open).find(|known| known.id == bug.id || (!self.strict && includes(known)))
    }
}

/// Every bug file of a directory, sorted by name.
pub fn read_dir(dir: &Path) -> Result<Vec<(PathBuf, Bug)>> {
    let mut paths: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(entries) => entries.flatten().map(|entry| entry.path()).filter(|path| path.extension().is_some_and(|extension| extension == "json")).collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path)?;
            let bug = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
            Ok((path, bug))
        })
        .collect()
}

pub fn write(dir: &Path, bug: &Bug) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}.json", bug.id));
    fs::write(&path, serde_json::to_string_pretty(bug)? + "\n")?;
    fs::write(dir.join(format!("{}.gql", bug.id)), bug.script()?)?;
    Ok(path)
}

/// Groups bugs that probably have one cause: a wrong answer whose query needs all that another's needs, and more, is
/// filed under that one. The first bugs given lead where they can. Only a guess, so every bug keeps its own id.
pub fn families<'a>(first: &[&'a Bug], rest: &[&'a Bug]) -> Vec<(&'a Bug, Vec<&'a Bug>)> {
    // A difference with a name is told apart by it; other wrong answers may be noticed by one oracle or another.
    let kind = |bug: &Bug| match &bug.replay.verdict {
        Verdict::Metamorphic { oracle, .. } if !oracle.contains('@') && !oracle.starts_with("internal_error") => "wrong".to_string(),
        Verdict::Mismatch { cause: None, .. } => "wrong".to_string(),
        _ => bug.oracle.clone(),
    };
    let mut families: Vec<(&Bug, Vec<&Bug>)> = Vec::new();
    for bugs in [first, rest] {
        let mut bugs = bugs.to_vec();
        bugs.sort_by_key(|bug| (bug.features.len(), bug.skeleton.len()));
        for bug in bugs {
            let leads = |leader: &Bug| {
                leader.engine == bug.engine
                    && kind(leader) == kind(bug)
                    && !leader.features.is_empty()
                    && leader.features.iter().all(|feature| bug.features.contains(feature))
            };
            match families.iter_mut().find(|(leader, _)| leads(leader)) {
                Some((_, members)) => members.push(bug),
                None => families.push((bug, vec![])),
            }
        }
    }
    families
}

/// Bugs of a run, one per id, with the cases that led to each added up.
pub fn dedup(bugs: Vec<Bug>) -> Vec<Bug> {
    let mut by_id: BTreeMap<String, Bug> = BTreeMap::new();
    for bug in bugs {
        match by_id.get_mut(&bug.id) {
            Some(known) => known.cases += bug.cases,
            None => {
                by_id.insert(bug.id.clone(), bug);
            }
        }
    }
    by_id.into_values().collect()
}
