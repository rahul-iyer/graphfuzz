//! `graphfuzz scorecard`: what each engine can express, and how much of that it answers right, from the results of
//! one run or several. An answer counts as verified when it is the one computed from the data, or the reference's.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;

use crate::check::Verdict;
use crate::generate::{FEATURES, GROUPS};
use crate::report::html;

/// What a feature came to on one engine.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Some answers were verified, and none was wrong because of it.
    Correct,
    /// It runs, but nothing could say whether the answers are right.
    Unverified,
    /// Wrong answers, crashes or hangs reduce to queries that need it.
    Wrong,
    /// The engine rejects it, alone or in every query.
    Rejected,
    /// Its dialect has no way to say it.
    Unsupported,
    Untested,
}

impl State {
    fn symbol(self) -> &'static str {
        match self {
            State::Correct => "✅",
            State::Unverified => "➖",
            State::Wrong => "❌",
            State::Rejected => "🚫",
            State::Unsupported => "·",
            State::Untested => "?",
        }
    }

    fn runs(self) -> bool {
        matches!(self, State::Correct | State::Unverified | State::Wrong)
    }
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct Cell {
    /// Queries with the feature the engine answered, those whose answer was verified, and those rejected.
    pub ran: usize,
    pub verified: usize,
    pub rejected: usize,
    /// Failures whose reduced query has the feature.
    pub wrong: usize,
    unsupported: usize,
    /// Of the queries that had only this feature: how many were rejected, and how many there were.
    #[serde(skip)]
    alone: (usize, usize),
    /// The smallest failing query with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub example: Option<String>,
}

impl Cell {
    pub fn state(&self) -> State {
        if self.wrong > 0 {
            State::Wrong
        } else if self.alone.1 > 0 && self.alone.0 == self.alone.1 {
            State::Rejected
        } else if self.verified > 0 {
            State::Correct
        } else if self.ran > 0 {
            State::Unverified
        } else if self.rejected > 0 {
            State::Rejected
        } else if self.unsupported > 0 {
            State::Unsupported
        } else {
            State::Untested
        }
    }
}

#[derive(Serialize, Default)]
pub struct Totals {
    pub queries: usize,
    pub answered: usize,
    pub verified: usize,
    pub wrong: usize,
    /// Features the engine runs, and those it runs with no wrong answer, of all features tested or unsupported.
    pub features_run: usize,
    pub features_correct: usize,
    pub features: usize,
}

#[derive(Serialize, Default)]
pub struct Scorecard {
    pub engines: BTreeMap<String, BTreeMap<String, Cell>>,
    pub states: BTreeMap<String, BTreeMap<String, State>>,
    pub totals: BTreeMap<String, Totals>,
    /// By grammar, then engine: grammar choices whose own sentence the engine accepts, and all of them.
    pub grammars: BTreeMap<String, BTreeMap<String, (usize, usize)>>,
}

fn lines(path: &Path) -> Result<Vec<Value>> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.lines().map(|line| serde_json::from_str(line).with_context(|| format!("parsing {}", path.display()))).collect()
}

fn names(value: &Value) -> BTreeSet<&str> {
    value.as_array().into_iter().flatten().filter_map(Value::as_str).collect()
}

impl Scorecard {
    pub fn load(dirs: &[impl AsRef<Path>]) -> Result<Scorecard> {
        let mut card = Scorecard::default();
        for dir in dirs {
            let dir = dir.as_ref();
            for case in lines(&dir.join("results.jsonl"))? {
                card.add(&case)?;
            }
            let grammar = dir.join("grammar.jsonl");
            if grammar.exists() {
                lines(&grammar)?.iter().for_each(|target| card.add_target(target));
            }
        }
        if card.engines.is_empty() {
            bail!("the results name no engine");
        }
        card.finish();
        Ok(card)
    }

    fn add(&mut self, case: &Value) -> Result<()> {
        let tags = names(&case["tags"]);
        let verified = names(&case["verified"]);
        let alone = case["phase"].as_str().and_then(|phase| phase.strip_prefix("isolate:"));
        for (engine, verdict) in case["verdicts"].as_object().into_iter().flatten() {
            let verdict: Verdict = serde_json::from_value(verdict.clone()).context("a verdict of another version of graphfuzz")?;
            let cells = self.engines.entry(engine.clone()).or_default();
            let totals = self.totals.entry(engine.clone()).or_default();
            totals.queries += 1;
            let bug = verdict.is_bug();
            let rejected = matches!(verdict, Verdict::TargetRejects { .. } | Verdict::TargetOnlyError { .. }) && !bug;
            let ran = matches!(
                verdict,
                Verdict::Agree | Verdict::MatchMode { .. } | Verdict::ReferenceWrong { .. } | Verdict::TargetOnlyOk | Verdict::SelfChecked | Verdict::Ambiguous
            );
            let right = ran && (matches!(verdict, Verdict::Agree) || verified.contains(engine.as_str()));
            totals.answered += usize::from(ran || bug);
            totals.verified += usize::from(right);
            totals.wrong += usize::from(bug);
            for tag in &tags {
                let cell = cells.entry(tag.to_string()).or_default();
                cell.ran += usize::from(ran);
                cell.verified += usize::from(right);
                cell.rejected += usize::from(rejected);
                if let Verdict::Unsupported(missing) = &verdict {
                    cell.unsupported += usize::from(missing.iter().any(|name| name == tag));
                }
                if alone == Some(*tag) && (ran || rejected || bug) {
                    cell.alone.0 += usize::from(rejected);
                    cell.alone.1 += 1;
                }
            }
            // Only the features the failure still needs once reduced are to blame for it.
            let reduced = &case["reduced"][engine.as_str()];
            if bug && let Some(query) = reduced["query"].as_str() {
                for feature in names(&reduced["features"]) {
                    let cell = cells.entry(feature.to_string()).or_default();
                    cell.wrong += 1;
                    if cell.example.as_ref().is_none_or(|example| example.len() > query.len()) {
                        cell.example = Some(query.to_string());
                    }
                }
            }
        }
        Ok(())
    }

    fn add_target(&mut self, target: &Value) {
        let failed = names(&target["own_failures"]);
        let engines = self.grammars.entry(target["grammar"].as_str().unwrap_or("").to_string()).or_default();
        for (engine, answer) in target["answers"].as_object().into_iter().flatten() {
            if answer.get("Skipped").is_none() {
                let (accepted, all) = engines.entry(engine.clone()).or_default();
                *accepted += usize::from(!failed.contains(engine.as_str()));
                *all += 1;
            }
        }
    }

    fn finish(&mut self) {
        for (engine, cells) in &self.engines {
            let states: BTreeMap<String, State> =
                FEATURES.iter().map(|(feature, _)| (feature.to_string(), cells.get(*feature).map(Cell::state).unwrap_or(State::Untested))).collect();
            let count = |keep: &dyn Fn(State) -> bool| states.values().filter(|state| keep(**state)).count();
            let totals = self.totals.get_mut(engine).expect("every engine has totals");
            totals.features = count(&|state| state != State::Untested);
            totals.features_run = count(&State::runs);
            totals.features_correct = count(&|state| state == State::Correct);
            self.states.insert(engine.clone(), states);
        }
    }

    fn state(&self, engine: &str, feature: &str) -> State {
        self.states[engine][feature]
    }

    /// The groups' features in the generator's order, each under the first group that has it.
    fn sections() -> Vec<(&'static str, Vec<(&'static str, &'static str)>)> {
        let home = |feature: &str| {
            let direct = ["composite", "results", "aggregates", "types", "mutations", "statements", "optional", "predicates"];
            let has = |name: &str| GROUPS.iter().any(|(group, members)| *group == name && members.contains(&feature));
            direct.into_iter().find(|name| has(name)).or_else(|| GROUPS.iter().find(|(_, members)| members.contains(&feature)).map(|(group, _)| *group))
        };
        let mut sections: Vec<(&str, Vec<_>)> = Vec::new();
        for (feature, description) in FEATURES {
            let name = home(feature).unwrap_or("other");
            match sections.iter_mut().find(|(section, _)| *section == name) {
                Some((_, members)) => members.push((*feature, *description)),
                None => sections.push((name, vec![(*feature, *description)])),
            }
        }
        sections
    }

    pub fn markdown(&self) -> String {
        let engines: Vec<&String> = self.engines.keys().collect();
        let mut out = String::from("# Graph query scorecard\n\n");
        let _ = writeln!(
            out,
            "| engine | features it runs | of those, never wrong and verified | queries answered | verified | wrong |\n|---|---|---|---|---|---|"
        );
        for engine in &engines {
            let totals = &self.totals[*engine];
            let _ = writeln!(
                out,
                "| {engine} | {} of {} ({}) | {} ({}) | {} | {} ({}) | {} |",
                totals.features_run,
                totals.features,
                percent(totals.features_run, totals.features),
                totals.features_correct,
                percent(totals.features_correct, totals.features_run),
                totals.answered,
                totals.verified,
                percent(totals.verified, totals.answered),
                totals.wrong
            );
        }
        if !self.grammars.is_empty() {
            let _ = writeln!(out, "\n| grammar | engine | choices accepted |\n|---|---|---|");
            for (grammar, engines) in &self.grammars {
                for (engine, (accepted, all)) in engines {
                    let _ = writeln!(out, "| {grammar} | {engine} | {accepted} of {all} ({}) |", percent(*accepted, *all));
                }
            }
        }
        let _ = writeln!(
            out,
            "\n✅ verified and never wrong, ➖ runs but was not verified, ❌ wrong answers, crashes or hangs reduce to it, 🚫 rejected, · the dialect lacks it, ? not tested. A verified answer is the one computed from the data, or the reference engine's. A wrong answer counts against every feature its reduced query needs, so it can mark a feature that only accompanies the faulty one."
        );
        for (section, features) in Scorecard::sections() {
            let header: Vec<&str> = engines.iter().map(|engine| engine.as_str()).collect();
            let _ = writeln!(out, "\n## {section}\n\n| feature | {} |\n|---|{}", header.join(" | "), "---|".repeat(engines.len()));
            for (feature, description) in features {
                let cells: Vec<&str> = engines.iter().map(|engine| self.state(engine, feature).symbol()).collect();
                let _ = writeln!(out, "| {} | {} |", description.replace('|', "\\|"), cells.join(" | "));
            }
        }
        out
    }

    pub fn html(&self) -> String {
        let engines: Vec<&String> = self.engines.keys().collect();
        let mut body = String::from(
            "<h1>Graph query scorecard</h1>\n<div class=\"scroll\"><table>\n<tr><th>engine<th>features it runs<th>verified and never wrong<th>queries answered<th>verified<th>wrong</tr>\n",
        );
        for engine in &engines {
            let totals = &self.totals[*engine];
            let _ = writeln!(
                body,
                "<tr><th>{}<td>{} of {}<td>{}<td>{}<td>{}<td>{}</tr>",
                html(engine),
                totals.features_run,
                totals.features,
                totals.features_correct,
                totals.answered,
                percent(totals.verified, totals.answered),
                totals.wrong
            );
        }
        body.push_str("</table></div>\n");
        if !self.grammars.is_empty() {
            body.push_str("<h2>Grammar</h2>\n<div class=\"scroll\"><table>\n<tr><th>grammar<th>engine<th>choices accepted</tr>\n");
            for (grammar, engines) in &self.grammars {
                for (engine, (accepted, all)) in engines {
                    let _ = writeln!(body, "<tr><td>{}<td>{}<td>{accepted} of {all} ({})</tr>", html(grammar), html(engine), percent(*accepted, *all));
                }
            }
            body.push_str("</table></div>\n");
        }
        body.push_str("<h2>Features</h2>\n<p class=\"key\">");
        for (class, what) in [
            ("correct", "verified, never wrong"),
            ("unverified", "runs, not verified"),
            ("wrong", "wrong answers, crashes or hangs reduce to it"),
            ("rejected", "rejected"),
            ("unsupported", "not in the dialect"),
            ("untested", "not tested"),
        ] {
            let _ = write!(body, "<span class=\"{class}\">{what}</span> ");
        }
        body.push_str("</p>\n<div class=\"scroll\"><table>\n<tr><th>feature");
        engines.iter().for_each(|engine| body.push_str(&format!("<th>{}", html(engine))));
        body.push_str("</tr>\n");
        for (section, features) in Scorecard::sections() {
            let _ = writeln!(body, "<tr class=\"section\"><th colspan=\"{}\">{section}</tr>", engines.len() + 1);
            for (feature, description) in features {
                let _ = write!(body, "<tr><th>{}", html(description));
                for engine in &engines {
                    let state = self.state(engine, feature);
                    let class = serde_json::to_value(state).ok().and_then(|value| value.as_str().map(String::from)).unwrap_or_default();
                    let cell = self.engines[*engine].get(feature).cloned().unwrap_or_default();
                    let text = match state {
                        State::Correct | State::Unverified => format!("{} / {}", cell.verified, cell.ran),
                        State::Wrong => format!("{} wrong", cell.wrong),
                        State::Rejected => "rejected".to_string(),
                        State::Unsupported => "–".to_string(),
                        State::Untested => "?".to_string(),
                    };
                    let title = cell.example.filter(|_| state == State::Wrong).map(|query| format!(" title=\"{}\"", html(&query))).unwrap_or_default();
                    let _ = write!(body, "<td class=\"{class}\"{title}>{text}");
                }
                body.push_str("</tr>\n");
            }
        }
        body.push_str("</table></div>\n<p>Numbers are verified answers out of all answers. A verified answer is the one computed from the data, or the reference engine's. A wrong answer counts against every feature its reduced query needs; hover a red cell for the smallest one.</p>");
        format!(
            "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>Graph query scorecard</title>\n<style>{STYLE}</style></head>\n<body>\n{body}\n</body></html>\n"
        )
    }
}

const STYLE: &str = "
:root { color-scheme: light dark; --line: #8884; --good: #1a7f3733; --bad: #cf222e40; --odd: #bf870033; --off: #8882; }
body { font: 15px/1.5 system-ui, sans-serif; max-width: 70rem; margin: 2rem auto; padding: 0 1rem; }
.scroll { overflow-x: auto; }
table { border-collapse: collapse; font-variant-numeric: tabular-nums; }
th, td { border-bottom: 1px solid var(--line); padding: .3rem .7rem; text-align: left; font-weight: normal; }
tr:first-child th, .section th, h1, h2 { font-weight: 600; }
.section th { padding-top: 1.2rem; }
.key span { padding: .15rem .5rem; margin-right: .3rem; display: inline-block; }
.correct { background: var(--good); } .wrong { background: var(--bad); } .rejected { background: var(--odd); }
.unverified { background: var(--off); } .unsupported, .untested { opacity: .6; }
";

fn percent(part: usize, whole: usize) -> String {
    if whole == 0 { "–".to_string() } else { format!("{:.0}%", 100.0 * part as f64 / whole as f64) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn features_are_judged_by_what_failures_need() {
        let mut card = Scorecard::default();
        let good = json!({"phase": "compare", "tags": ["union", "limit"], "verified": ["x"], "verdicts": {"x": "Agree"}, "reduced": {}});
        let bad = json!({"phase": "compare", "tags": ["union", "limit", "xor"], "verified": [], "verdicts": {"x": "Timeout"},
            "reduced": {"x": {"query": "RETURN 1 AS c0 LIMIT 1", "features": ["limit"]}}});
        let rejected = json!({"phase": "isolate:mod", "tags": ["mod"], "verified": [], "reduced": {},
            "verdicts": {"x": {"TargetRejects": {"kind": "Binder", "message": "no mod"}}}});
        let lacking = json!({"phase": "compare", "tags": ["power"], "verified": [], "verdicts": {"x": {"Unsupported": ["power"]}}, "reduced": {}});
        for case in [good, bad, rejected, lacking] {
            card.add(&case).unwrap();
        }
        card.finish();
        assert_eq!(
            ["union", "limit", "mod", "power", "xor", "let"].map(|feature| card.state("x", feature)),
            [State::Correct, State::Wrong, State::Rejected, State::Unsupported, State::Untested, State::Untested]
        );
        assert_eq!(card.totals["x"].features_run, 2);
        assert!(card.markdown().contains("| x | 2 of 4 (50%) | 1 (50%) |"));
        assert!(card.html().contains("RETURN 1 AS c0 LIMIT 1"));
        let listed: usize = Scorecard::sections().iter().map(|(_, features)| features.len()).sum();
        assert_eq!(listed, FEATURES.len());
    }
}
