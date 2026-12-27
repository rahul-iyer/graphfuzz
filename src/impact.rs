//! What a change of an engine reaches. The changed lines name the functions they are in, and a code graph names the
//! callers of those, and their callers. That is what a model needs to aim the fuzzer, in a few thousand tokens where
//! the whole diff would take a hundred thousand, and enough to aim it without a model.
//!
//! The graph is [Graphify](https://github.com/Graphify-Labs/graphify)'s graph.json, which it builds from source
//! with tree-sitter, on this machine and without a model.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// How many calls away from a changed function another still counts as reached.
const DEPTH: usize = 3;

#[derive(Deserialize)]
struct GraphFile {
    nodes: Vec<Node>,
    #[serde(alias = "edges")]
    links: Vec<Link>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    source_file: Option<String>,
    /// `L42`.
    #[serde(default)]
    source_location: Option<String>,
    /// A C++ name with its namespaces: a declaration and its definition are two nodes with one of these.
    #[serde(default)]
    _cpp_qualified: Option<String>,
}

#[derive(Deserialize)]
struct Link {
    source: String,
    target: String,
    #[serde(default)]
    relation: String,
}

/// An engine's functions and types: where each starts, and what uses it.
#[derive(Default)]
pub struct CodeGraph {
    names: Vec<String>,
    /// The symbols of each file by the line they start on.
    files: BTreeMap<String, Vec<(usize, usize)>>,
    /// Who calls or extends each symbol, and who mentions it otherwise.
    callers: Vec<BTreeSet<usize>>,
    mentions: Vec<BTreeSet<usize>>,
}

/// A name with its class, without namespaces and call brackets.
fn short(name: &str) -> String {
    let name = name.trim_start_matches('.').trim_end_matches("()");
    let parts: Vec<&str> = name.split("::").collect();
    let kept = &parts[parts.len().saturating_sub(2)..];
    // Classes are capitalized, namespaces are not.
    let namespace = kept.len() == 2 && kept[0].chars().next().is_none_or(char::is_lowercase);
    kept[usize::from(namespace)..].join("::")
}

impl CodeGraph {
    pub fn load(path: &Path) -> Result<CodeGraph> {
        let text = fs::read_to_string(path).with_context(|| format!("reading the code graph {}", path.display()))?;
        CodeGraph::parse(&text).with_context(|| format!("{} is not a graph.json of Graphify", path.display()))
    }

    fn parse(text: &str) -> Result<CodeGraph> {
        let file: GraphFile = serde_json::from_str(text)?;
        let mut graph = CodeGraph::default();
        let mut by_name: HashMap<String, usize> = HashMap::new();
        let mut by_id: HashMap<String, usize> = HashMap::new();
        for node in file.nodes {
            let source = node.source_file.unwrap_or_default();
            // Files are nodes too, and so are anonymous namespaces.
            let unnamed = short(node._cpp_qualified.as_deref().unwrap_or(&node.label)).is_empty();
            if unnamed || source.is_empty() || source.rsplit('/').next() == Some(node.label.as_str()) {
                continue;
            }
            let key = node._cpp_qualified.clone().unwrap_or_else(|| node.id.clone());
            let index = *by_name.entry(key).or_insert_with(|| {
                graph.names.push(short(node._cpp_qualified.as_deref().unwrap_or(&node.label)));
                graph.names.len() - 1
            });
            by_id.insert(node.id, index);
            if let Some(line) = node.source_location.and_then(|location| location.trim_start_matches('L').parse().ok()) {
                graph.files.entry(source).or_default().push((line, index));
            }
        }
        graph.files.values_mut().for_each(|symbols| symbols.sort());
        graph.callers = vec![BTreeSet::new(); graph.names.len()];
        graph.mentions = graph.callers.clone();
        for link in file.links {
            let (Some(&source), Some(&target)) = (by_id.get(&link.source), by_id.get(&link.target)) else { continue };
            match link.relation.as_str() {
                _ if source == target => {}
                "calls" | "inherits" => {
                    graph.callers[target].insert(source);
                }
                "references" | "uses" => {
                    graph.mentions[target].insert(source);
                }
                _ => {}
            }
        }
        Ok(graph)
    }

    /// The function or type a line of a file is in: the last to start before it.
    fn at(&self, file: &str, line: usize) -> Option<usize> {
        let symbols = self.files.get(file).or_else(|| {
            // The graph may have been built from a directory of the repository, or from above it.
            let same = |other: &str| file.ends_with(&format!("/{other}")) || other.ends_with(&format!("/{file}"));
            self.files.iter().find(|(other, _)| same(other)).map(|(_, symbols)| symbols)
        })?;
        symbols[..symbols.partition_point(|(start, _)| *start <= line)].last().map(|(_, symbol)| *symbol)
    }
}

/// Builds the graph of a repository's HEAD with a Graphify command, once per commit, from an exported copy: nothing
/// is written to the repository, and its submodules and build directories are left out.
pub fn build(command: &str, repo: &Path, cache: &Path) -> Result<PathBuf> {
    let git = |arguments: &[&str]| -> Result<String> {
        let output = Command::new("git").arg("-C").arg(repo).args(arguments).output().context("running git")?;
        if !output.status.success() {
            bail!("git {} failed: {}", arguments.join(" "), String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let commit = git(&["rev-parse", "HEAD"])?;
    let graph = cache.join(format!("{commit}.json"));
    if graph.exists() {
        return Ok(graph);
    }
    fs::create_dir_all(cache)?;
    let copy = cache.canonicalize()?.join(format!("{commit}-{}", std::process::id()));
    fs::create_dir_all(&copy)?;
    let built = (|| {
        let archive = copy.join("source.tar");
        git(&["archive", "--format=tar", "-o", &archive.to_string_lossy(), "HEAD"])?;
        let source = copy.join("source");
        fs::create_dir_all(&source)?;
        if !Command::new("tar").arg("xf").arg(&archive).arg("-C").arg(&source).status().context("running tar")?.success() {
            bail!("tar could not unpack the repository's files");
        }
        // Its progress is not the user's concern, unless it fails.
        let output = Command::new("sh")
            .args(["-c", &format!("{command} extract . --code-only")])
            .current_dir(&source)
            .env("GRAPHIFY_BACKEND", "none")
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("running {command}"))?;
        if !output.status.success() {
            let errors = String::from_utf8_lossy(&output.stderr).into_owned();
            bail!("{command} failed: {}", errors.lines().last().unwrap_or(""));
        }
        // Atomic rename within `cache`, so concurrent runs never read a half-written graph.
        fs::rename(source.join("graphify-out/graph.json"), &graph).context("Graphify wrote no graph.json")?;
        Ok(graph.clone())
    })();
    fs::remove_dir_all(&copy).ok();
    built
}

/// One hunk of a diff.
pub struct Hunk<'a> {
    pub file: &'a str,
    /// The function git names after the hunk's line numbers.
    context: &'a str,
    text: &'a str,
    /// The changed lines, by their number in the new file.
    changed: Vec<usize>,
    /// Lines it takes away or replaces: they change what worked before.
    removed: usize,
}

/// Whether a file can change what a query answers, by its name: tests, documents and generated code do not.
fn is_source(file: &str) -> bool {
    const CODE: &[&str] =
        &["c", "cc", "cpp", "cxx", "h", "hh", "hpp", "hxx", "rs", "go", "java", "kt", "scala", "py", "ts", "js", "cs", "swift", "zig", "g4", "y", "l", "yy"];
    const NOT: &[&str] = &["test", "tests", "testing", "doc", "docs", "benchmark", "benchmarks", "generated", "third_party", "vendor", "examples", ".github"];
    let name = file.rsplit('/').next().unwrap_or(file);
    file.rsplit_once('.').is_some_and(|(_, extension)| CODE.contains(&extension))
        && !file.split('/').any(|part| NOT.contains(&part) || part.ends_with("_generated"))
        && !["test_", "Test"].iter().any(|start| name.starts_with(start))
        && !name.rsplit_once('.').is_some_and(|(stem, _)| stem.ends_with("_test") || stem.ends_with("Test") || stem.ends_with("Tests"))
}

/// The hunks of a diff's source files, and the names of its other files.
pub fn hunks(diff: &str) -> (Vec<Hunk<'_>>, Vec<&str>) {
    let (mut hunks, mut others): (Vec<Hunk>, Vec<&str>) = (Vec::new(), Vec::new());
    let mut file = "";
    let mut kept = false;
    let mut start = None;
    let mut line_number = 0;
    let mut at = 0;
    for line in diff.split_inclusive('\n') {
        let begin = at;
        at += line.len();
        let text = line.trim_end();
        if text.starts_with("diff --git ") {
            file = text.rsplit_once(" b/").map_or("the diff", |(_, name)| name);
            kept = is_source(file);
            if !kept {
                others.push(file);
            }
            start = None;
        } else if let Some(rest) = text.strip_prefix("@@ ").filter(|_| kept) {
            // @@ -10,7 +12,9 @@ int Function()
            let mut parts = rest.splitn(2, " @@");
            let numbers = parts.next().unwrap_or("");
            line_number = numbers.split('+').nth(1).and_then(|new| new.split(',').next()).and_then(|line| line.trim().parse().ok()).unwrap_or(1);
            hunks.push(Hunk { file, context: parts.next().unwrap_or("").trim(), text: "", changed: vec![], removed: 0 });
            start = Some(begin);
        } else if let (Some(start), Some(hunk)) = (start, hunks.last_mut()) {
            hunk.text = &diff[start..at];
            match text.as_bytes().first() {
                Some(b'+') => {
                    hunk.changed.push(line_number);
                    line_number += 1;
                }
                Some(b'-') => {
                    hunk.removed += 1;
                    hunk.changed.push(line_number);
                }
                Some(b'\\') => {}
                _ => line_number += 1,
            }
        }
    }
    (hunks, others)
}

/// A function or type the change touches, with what reaches it.
pub struct Touched {
    pub name: String,
    pub file: String,
    pub lines: usize,
    /// Its callers and theirs, nearest first, each with the number of calls between.
    pub reached: Vec<(String, usize)>,
}

pub struct Impact<'a> {
    pub touched: Vec<Touched>,
    /// The most telling hunks first.
    hunks: Vec<Hunk<'a>>,
    others: Vec<&'a str>,
}

impl<'a> Impact<'a> {
    /// Without a graph, the functions git names are all that is known.
    pub fn of(diff: &'a str, graph: Option<&CodeGraph>) -> Impact<'a> {
        let (mut hunks, others) = hunks(diff);
        // Each touched symbol by its graph identity (or file and name without one), so same-named functions in
        // different files keep their own callers while declarations and definitions of one symbol merge.
        let mut touched: BTreeMap<(Option<usize>, String, String), (String, usize)> = BTreeMap::new();
        let mut weights: Vec<usize> = Vec::new();
        for hunk in &hunks {
            let mut reach = 0;
            for line in &hunk.changed {
                let symbol = graph.and_then(|graph| graph.at(hunk.file, *line));
                let name = match (graph, symbol) {
                    (Some(graph), Some(symbol)) => graph.names[symbol].clone(),
                    _ if !hunk.context.is_empty() => hunk.context.to_string(),
                    _ => continue,
                };
                reach = reach.max(symbol.and_then(|symbol| graph.map(|graph| graph.callers[symbol].len())).unwrap_or(0));
                let scope = if symbol.is_some() { String::new() } else { hunk.file.to_string() };
                touched.entry((symbol, scope, name)).or_insert_with(|| (hunk.file.to_string(), 0)).1 += 1;
            }
            // Changed behavior of what much else calls tells the most; new code that nothing called before, less.
            weights.push((1 + 2 * hunk.removed.min(20) + hunk.changed.len().min(40)) * (1 + reach.min(20)));
        }
        // The best hunk of every file, the most changed file first, then the second best of each, and so on.
        let mut by_file: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        hunks.iter().enumerate().for_each(|(index, hunk)| by_file.entry(hunk.file).or_default().push(index));
        let mut order: Vec<(usize, std::cmp::Reverse<usize>, usize)> = Vec::new();
        for indexes in by_file.values_mut() {
            let lines: usize = indexes.iter().map(|index| hunks[*index].changed.len()).sum();
            indexes.sort_by_key(|index| std::cmp::Reverse(weights[*index]));
            order.extend(indexes.iter().enumerate().map(|(rank, index)| (rank, std::cmp::Reverse(lines), *index)));
        }
        order.sort();
        let mut slots: Vec<Option<Hunk>> = hunks.drain(..).map(Some).collect();
        let hunks = order.into_iter().filter_map(|(_, _, index)| slots[index].take()).collect();
        let changed: BTreeSet<usize> = touched.keys().filter_map(|(symbol, _, _)| *symbol).collect();
        let mut touched: Vec<Touched> = touched
            .into_iter()
            .map(|((symbol, _, name), (file, lines))| {
                let reached = match (graph, symbol) {
                    (Some(graph), Some(symbol)) => reached(graph, symbol, &changed),
                    _ => vec![],
                };
                Touched { name, file, lines, reached }
            })
            .collect();
        let weight = |touched: &Touched| (2.0 + touched.reached.len().min(20) as f64) * (touched.lines as f64).ln_1p();
        touched.sort_by(|a, b| weight(b).total_cmp(&weight(a)));
        Impact { touched, hunks, others }
    }

    /// Whether the change can make a difference to any query.
    pub fn is_empty(&self) -> bool {
        self.hunks.is_empty()
    }

    /// The names the change touches and reaches, each with a weight that halves with every call between.
    pub fn names(&self) -> Vec<(&str, f64)> {
        let mut names: Vec<(&str, f64)> = Vec::new();
        for touched in &self.touched {
            // A long function counts more than a one-line edit, but not without end.
            let weight = 1.0 + (touched.lines as f64).ln_1p();
            names.push((&touched.name, 2.0 * weight));
            names.extend(touched.reached.iter().map(|(name, distance)| (name.as_str(), 0.5f64.powi(*distance as i32))));
        }
        let files: BTreeSet<&str> = self.hunks.iter().map(|hunk| hunk.file).collect();
        names.extend(files.into_iter().map(|file| (file, 2.0)));
        names
    }

    /// The changed lines of the source files.
    pub fn changed_text(&self) -> String {
        let lines = self.hunks.iter().flat_map(|hunk| hunk.text.lines()).filter(|line| line.starts_with(['+', '-']));
        lines.collect::<Vec<_>>().join("\n")
    }

    /// The change for a model to read, in at most about `limit` bytes: what it touches and reaches, then the most
    /// telling hunks, each cut to a fair share.
    pub fn brief(&self, limit: usize) -> String {
        const NAMES: usize = 60;
        let mut out = String::from("<impact>\nChanged functions and types, and after <- the callers they are reached from, nearest first:\n");
        // Parts of one algorithm are reached from the same place, which is said once.
        let mut groups: Vec<(String, Vec<String>)> = Vec::new();
        for touched in self.touched.iter().take(NAMES) {
            let shown: Vec<&str> = touched.reached.iter().take(6).map(|(name, _)| name.as_str()).collect();
            let more = touched.reached.len() - shown.len();
            let from = shown.join(", ") + &if more > 0 { format!(" and {more} more") } else { String::new() };
            let name = format!("{} ({}, {} lines)", clip(&touched.name, 100), touched.file.rsplit('/').next().unwrap_or(""), touched.lines);
            match groups.iter_mut().find(|(known, _)| *known == from) {
                Some((_, names)) => names.push(name),
                None => groups.push((from, vec![name])),
            }
        }
        for (from, names) in groups {
            if out.len() > limit / 3 {
                break;
            }
            let _ = writeln!(out, "- {}{}{from}", names.join("; "), if from.is_empty() { "" } else { " <- " });
        }
        if self.touched.len() > NAMES {
            let _ = writeln!(out, "and {} more", self.touched.len() - NAMES);
        }
        out.push_str("</impact>\n\n<hunks>\n");
        let share = (limit / 16).max(1_200);
        let (mut shown, mut file) = (0, "");
        for hunk in &self.hunks {
            let text = clip(hunk.text, share);
            if out.len() + text.len() > limit {
                continue;
            }
            if hunk.file != file {
                file = hunk.file;
                let _ = writeln!(out, "--- {file}");
            }
            out.push_str(text);
            out.push_str(if text.len() < hunk.text.len() { "\n[cut]\n" } else { "" });
            shown += 1;
        }
        let _ = writeln!(out, "</hunks>\n{shown} of {} source hunks shown.", self.hunks.len());
        if !self.others.is_empty() {
            let names = self.others.iter().take(20).copied().collect::<Vec<_>>().join(", ");
            let _ = writeln!(out, "Tests, documents and other files changed too: {names}{}", if self.others.len() > 20 { ", ..." } else { "" });
        }
        out
    }
}

/// A text's first bytes, cut between characters.
fn clip(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// What calls a symbol, directly or through others, leaving out what the change touches itself.
fn reached(graph: &CodeGraph, symbol: usize, changed: &BTreeSet<usize>) -> Vec<(String, usize)> {
    let mut seen = BTreeSet::from([symbol]);
    let mut queue = VecDeque::from([(symbol, 0)]);
    let mut result = Vec::new();
    while let Some((at, distance)) = queue.pop_front() {
        if distance == DEPTH {
            continue;
        }
        // A type is mostly mentioned; that is followed one step only, as types are mentioned everywhere.
        let mentions = graph.mentions[at].iter().filter(|_| distance == 0);
        for &next in graph.callers[at].iter().chain(mentions) {
            if seen.insert(next) {
                queue.push_back((next, distance + 1));
                if !changed.contains(&next) {
                    result.push((graph.names[next].clone(), distance + 1));
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "diff --git a/src/limit.cpp b/src/limit.cpp\n--- a/src/limit.cpp\n+++ b/src/limit.cpp\n@@ -10,3 +10,4 @@ void Limit::Push()\n a\n-old\n+new\n+more\n b\n\
        diff --git a/test/limit.test b/test/limit.test\n@@ -1 +1 @@\n-x\n+y\n";
    const GRAPH: &str = r#"{"nodes": [
        {"id": "nameless", "label": "", "source_file": "src/limit.cpp", "source_location": "L9"},
        {"id": "file", "label": "limit.cpp", "source_file": "src/limit.cpp", "source_location": "L1"},
        {"id": "push", "label": "Limit::Push()", "_cpp_qualified": "db::Limit::Push", "source_file": "src/limit.cpp", "source_location": "L8"},
        {"id": "declared", "label": ".Push()", "_cpp_qualified": "db::Limit::Push", "source_file": "src/limit.hpp", "source_location": "L3"},
        {"id": "after", "label": "After()", "source_file": "src/limit.cpp", "source_location": "L40"},
        {"id": "lower", "label": "LowerAggregate()", "source_file": "src/lower.cpp", "source_location": "L5"},
        {"id": "plan", "label": "PlanQuery()", "source_file": "src/plan.cpp", "source_location": "L5"}],
        "links": [{"source": "lower", "target": "declared", "relation": "calls"}, {"source": "plan", "target": "lower", "relation": "calls"}]}"#;

    #[test]
    fn a_change_reaches_the_callers_of_what_it_touches() {
        let graph = CodeGraph::parse(GRAPH).unwrap();
        let impact = Impact::of(DIFF, Some(&graph));
        assert_eq!(impact.touched.len(), 1);
        assert_eq!(impact.touched[0].name, "Limit::Push");
        assert_eq!(impact.touched[0].reached, [("LowerAggregate".to_string(), 1), ("PlanQuery".to_string(), 2)]);
        let brief = impact.brief(10_000);
        assert!(brief.contains("+more") && brief.contains("test/limit.test") && !brief.contains("+y"), "{brief}");
        // Without a graph, git's own function names are left.
        assert_eq!(Impact::of(DIFF, None).touched[0].name, "void Limit::Push()");
    }

    #[test]
    fn a_change_of_tests_and_documents_reaches_nothing() {
        let diff = "diff --git a/README.md b/README.md\n@@ -1 +1 @@\n-x\n+y\ndiff --git a/src/parser/generated/P.cpp b/src/parser/generated/P.cpp\n@@ -1 +1 @@\n-x\n+y\n";
        assert!(Impact::of(diff, None).is_empty());
    }

    #[test]
    fn a_brief_stays_within_its_limit() {
        let hunk = |index: usize| format!("@@ -{0},1 +{0},9 @@ f{index}()\n{1}", index * 100 + 1, "+é long line of code\n".repeat(200));
        let diff = format!("diff --git a/a.rs b/a.rs\n{}", (0..50).map(hunk).collect::<String>());
        assert!(Impact::of(&diff, None).brief(20_000).len() < 21_000);
    }

    #[test]
    fn same_named_symbols_in_different_files_keep_their_own_callers() {
        let diff = "diff --git a/src/a.rs b/src/a.rs\n@@ -5,1 +5,2 @@ fn parse()\n+a\n\
            diff --git a/src/b.rs b/src/b.rs\n@@ -5,1 +5,2 @@ fn parse()\n+b\n";
        let graph = CodeGraph::parse(
            r#"{"nodes": [
                {"id": "pa", "label": "parse", "source_file": "src/a.rs", "source_location": "L1"},
                {"id": "pb", "label": "parse", "source_file": "src/b.rs", "source_location": "L1"},
                {"id": "ca", "label": "CallerA", "source_file": "src/ca.rs", "source_location": "L1"},
                {"id": "cb", "label": "CallerB", "source_file": "src/cb.rs", "source_location": "L1"}],
                "links": [
                    {"source": "ca", "target": "pa", "relation": "calls"},
                    {"source": "cb", "target": "pb", "relation": "calls"}]}"#,
        )
        .unwrap();
        let impact = Impact::of(diff, Some(&graph));
        assert_eq!(impact.touched.len(), 2);
        let callers: BTreeSet<&str> = impact.touched.iter().flat_map(|t| t.reached.iter().map(|(name, _)| name.as_str())).collect();
        assert_eq!(callers, BTreeSet::from(["CallerA", "CallerB"]));
        assert_eq!(Impact::of(diff, None).touched.len(), 2);
    }
}
