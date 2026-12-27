//! graphfuzz: generates graph queries from one AST, prints each in every engine's dialect (ISO GQL,
//! Cypher 25, openCypher, ...), runs them on every configured engine, and reports where engines disagree
//! with the reference engine or with themselves.

mod acp;
#[cfg(feature = "age")]
mod age;
mod ast;
mod bolt;
mod check;
mod config;
mod corpus;
mod derive;
mod diff_fuzz;
mod engine;
mod falkor;
mod features;
mod g4;
mod generate;
mod grammar_run;
mod guard;
mod impact;
mod mcp;
mod neo;
mod parse;
mod plan;
mod profile;
mod reduce;
mod render;
mod report;
mod rewrite;
mod rng;
mod runner;
mod schema;
mod scorecard;
mod shrink;
mod spanner;
#[cfg(test)]
mod tests;
mod truth;
mod value;
mod worker;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};

use config::FileConfig;
use generate::{Config, FEATURES, Gen, IMPLEMENTATION_DEFINED};
use profile::Profile;
use runner::{Extra, Options, REGRESSION, Schemas, connect_all, features_named};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// What `run` takes beside its configuration.
#[derive(Args, Clone, Debug)]
struct RunArgs {
    /// Overrides the configuration's seed, which also decides a random schema and its fixture.
    #[arg(long)]
    seed: Option<u64>,
    /// Workers running at once; overrides the configuration's.
    #[arg(long)]
    jobs: Option<usize>,
    /// Keep starting rounds with new schemas until this much time has passed: 60s, 10m, 8h.
    #[arg(long, value_parser = duration)]
    budget: Option<Duration>,
    /// With --budget, stop after a round once this many new bugs are found.
    #[arg(long)]
    max_new_bugs: Option<usize>,
    /// Also check these queries, one per line: GQL text, or JSON as {"gql": "...", "cypher": "..."}.
    #[arg(long)]
    extra_queries: Option<PathBuf>,
    /// Bugs already known: an earlier run's bugs.json, or a corpus directory.
    #[arg(long)]
    baseline: Option<PathBuf>,
    /// Count only a bug of the same id as known, not one whose query has a known bug's features and more.
    #[arg(long)]
    strict_baseline: bool,
    /// Write each new bug to this directory, for replay.
    #[arg(long)]
    corpus: Option<PathBuf>,
    /// Features or groups to use wherever the generator can, comma-separated.
    #[arg(long, value_delimiter = ',')]
    focus: Vec<String>,
    /// Also check this GQL query first; may be repeated.
    #[arg(long = "query")]
    queries: Vec<String>,
    /// Print the outcome as JSON on stdout.
    #[arg(long)]
    json: bool,
}

impl From<RunArgs> for Options {
    fn from(args: RunArgs) -> Options {
        let RunArgs { seed, jobs, budget, max_new_bugs, extra_queries, baseline, strict_baseline, corpus, focus, queries, json } = args;
        let queries = queries.into_iter().map(Extra::Text).collect();
        Options { seed, jobs, budget, max_new_bugs, extra_queries, baseline, strict_baseline, corpus, focus, queries, json, ..Options::default() }
    }
}

/// `90`, `90s`, `10m` or `8h`.
fn duration(text: &str) -> Result<Duration, String> {
    let digits = text.trim_end_matches(char::is_alphabetic);
    let unit = match &text[digits.len()..] {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        other => return Err(format!("unknown unit '{other}' (s, m, h)")),
    };
    digits.parse::<u64>().map(|count| Duration::from_secs(count * unit)).map_err(|error| error.to_string())
}

#[derive(Subcommand)]
enum Command {
    /// Print generated queries in one dialect, one per line.
    Generate {
        /// The configuration file; its seed and generator settings apply.
        #[arg(long)]
        config: Option<PathBuf>,
        /// A built-in dialect profile (gql, cypher25, opencypher) or a profile file.
        #[arg(long, default_value = "gql")]
        dialect: String,
        #[arg(long, default_value_t = 20)]
        count: usize,
        /// Print the features each query uses after it.
        #[arg(long)]
        tags: bool,
        /// Overrides the configuration's seed, which also decides a random schema and its fixture.
        #[arg(long)]
        seed: Option<u64>,
    },
    /// List the features and feature groups the configuration can name.
    Features,
    /// Run generated queries on the configured engines and write a report. With --baseline, exits 3 if it finds a
    /// bug the baseline does not have.
    Run {
        #[arg(long, default_value = "config.yml")]
        config: PathBuf,
        #[command(flatten)]
        options: RunArgs,
    },
    /// Run every bug of a corpus again, each on its own small graph. Exits 3 if a bug marked fixed fails again.
    Replay {
        #[arg(long, default_value = "config.yml")]
        config: PathBuf,
        /// The directory of bug files.
        #[arg(long, default_value = "corpus")]
        corpus: PathBuf,
        /// Only bugs of these engines, comma-separated.
        #[arg(long)]
        engines: Option<String>,
        /// Mark the bugs that no longer fail as fixed, and those that do as open.
        #[arg(long)]
        update: bool,
        #[arg(long, default_value_t = 8)]
        jobs: usize,
        /// Print the results as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run one query on the configured engines over the seed's fixture and print every answer.
    Repro {
        #[arg(long, default_value = "config.yml")]
        config: PathBuf,
        /// The query for GQL engines.
        #[arg(long)]
        gql: String,
        /// The query for Cypher engines; the GQL text when omitted, which Cypher 25 mostly accepts.
        #[arg(long)]
        cypher: Option<String>,
        /// Only these engines, comma-separated.
        #[arg(long)]
        engines: Option<String>,
        /// Overrides the configuration's seed, which also decides a random schema and its fixture.
        #[arg(long)]
        seed: Option<u64>,
    },
    /// Check one query with every oracle over the seed's graph, and print what each engine made of it. Exits 3 if an
    /// engine fails.
    Check {
        #[arg(long, default_value = "config.yml")]
        config: PathBuf,
        #[arg(long)]
        gql: String,
        /// The query for Cypher engines, where graphfuzz cannot translate the GQL text.
        #[arg(long)]
        cypher: Option<String>,
        #[arg(long)]
        seed: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Fuzz what a change to an engine touches: a model reads the diff once and picks features and queries, the corpus
    /// is replayed, and what is new becomes a comment for the pull request. Exits 3 if something is.
    DiffFuzz {
        #[arg(long, default_value = "config.yml")]
        config: PathBuf,
        /// The engine's repository.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// The commit or branch the change starts from.
        #[arg(long, default_value = "origin/main")]
        base: String,
        /// Read this diff instead of asking git.
        #[arg(long)]
        diff: Option<PathBuf>,
        /// Use this plan (an earlier run's plan.json) instead of asking a model.
        #[arg(long)]
        plan: Option<PathBuf>,
        /// Ask this shell command, which reads the prompt on stdin and prints JSON, instead of the Claude API.
        #[arg(long)]
        llm_command: Option<String>,
        /// Ask a coding agent on this machine instead, with the login it has: claude, codex, antigravity, or the
        /// command that starts another agent's ACP server.
        #[arg(long, conflicts_with_all = ["llm_command", "plan", "no_llm"])]
        agent: Option<String>,
        /// The model to ask: claude-opus-5-5 when omitted, or with --agent, the agent's own choice.
        #[arg(long)]
        model: Option<String>,
        /// Ask no model: focus on the features the diff names.
        #[arg(long)]
        no_llm: bool,
        /// Graphify's graph.json of the engine's source, which tells what a changed function is reached from.
        #[arg(long)]
        code_graph: Option<PathBuf>,
        /// Without --code-graph, the command that runs Graphify to build one, once per commit; empty for none.
        #[arg(long, default_value = "graphify")]
        graphify: String,
        /// Bugs already known, to replay first.
        #[arg(long, default_value = "corpus")]
        corpus: PathBuf,
        #[arg(long)]
        seed: Option<u64>,
        #[arg(long, value_parser = duration, default_value = "10m")]
        budget: Duration,
        #[arg(long)]
        max_new_bugs: Option<usize>,
        /// Where to write the comment; comment.md in the output directory when omitted.
        #[arg(long)]
        comment: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Serve the fuzzer to coding agents over the Model Context Protocol, on stdin and stdout.
    Mcp {
        #[arg(long, default_value = "config.yml")]
        config: PathBuf,
    },
    /// Turn the results of runs into a table of features and engines: scorecard.md, .html and .json.
    Scorecard {
        /// Output directories of runs; engines of all of them share one table.
        #[arg(default_value = "runs/latest")]
        runs: Vec<PathBuf>,
        /// Where to write; the first run's directory when omitted.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Run only the configured grammars' systematic sentences.
    Grammar {
        #[arg(long, default_value = "config.yml")]
        config: PathBuf,
    },
    /// Show a configured grammar's coverage targets and the sentences that make them, without running them.
    Sentences {
        #[arg(long, default_value = "config.yml")]
        config: PathBuf,
        #[arg(long)]
        grammar: String,
        #[arg(long, default_value_t = 20)]
        count: usize,
        /// Instead, list this rule's alternatives and elements, as `present` and `types` number them.
        #[arg(long)]
        rule: Option<String>,
    },
    #[command(hide = true)]
    Worker {
        backend: String,
        #[arg(long)]
        path: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Worker { backend, path } => worker::worker_main(&backend, path),
        Command::Features => {
            for (feature, description) in FEATURES {
                println!("{feature:24} {description}");
            }
            println!("\nGroups:");
            for (group, members) in generate::GROUPS {
                println!("{group:24} {}", members.join(", "));
            }
            Ok(())
        }
        Command::Generate { config, dialect, count, tags, seed } => {
            let file = FileConfig::load_seeded(config.as_deref(), seed)?;
            let base = config.as_deref().and_then(Path::parent).unwrap_or(Path::new(".")).to_path_buf();
            let profile = Profile::load(&dialect, &base, &[], &[], None)?;
            let gql = profile.name == "gql";
            let mut exclude: BTreeSet<&'static str> = features_named(&profile.unsupported);
            if !gql {
                exclude.extend(IMPLEMENTATION_DEFINED);
            }
            let schema = file.schema.build(gql)?.with_values(file.seed);
            let config = Config { exclude, undirected: gql, isolate: None, weights: file.weights()? };
            let mut generator = Gen::new(file.seed, &schema, &config);
            for _ in 0..count {
                let generated = generator.generate();
                println!("{}", render::render(&generated.query, &profile));
                if tags {
                    println!("-- features: {}", generated.tags.iter().copied().collect::<Vec<_>>().join(", "));
                }
            }
            Ok(())
        }
        Command::Run { config, options } => {
            let options = Options::from(options);
            let summary = runner::run(&config, &options)?;
            if options.json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            }
            if options.baseline.is_some() && summary.regressed() {
                std::process::exit(REGRESSION);
            }
            Ok(())
        }
        Command::Replay { config, corpus, engines, update, jobs, json } => {
            let results = runner::replay(&config, &corpus, named(engines).as_ref(), jobs, update)?;
            let regressed = results.iter().any(|result| result.was == corpus::Status::Fixed && result.now == "fails");
            if json {
                println!("{}", serde_json::to_string_pretty(&results)?);
            } else {
                for result in &results {
                    println!("{:8} {} ({}): {}", result.now, result.id, result.oracle, result.query);
                }
                let count = |now: &str| results.iter().filter(|result| result.now == now).count();
                println!("{} bugs: {} fail, {} pass", results.len(), count("fails"), count("passes"));
            }
            if regressed {
                std::process::exit(REGRESSION);
            }
            Ok(())
        }
        Command::Check { config, gql, cypher, seed, json } => {
            let query = if cypher.is_some() { Extra::Query { gql, cypher, note: None } } else { Extra::Text(gql) };
            let summary = runner::run(&config, &Options { seed, jobs: Some(1), queries: vec![query], only_given: true, json, ..Options::default() })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                print_checked(&summary);
            }
            if summary.regressed() {
                std::process::exit(REGRESSION);
            }
            Ok(())
        }
        Command::DiffFuzz {
            config,
            repo,
            base,
            diff,
            plan,
            llm_command,
            agent,
            model,
            no_llm,
            code_graph,
            graphify,
            corpus,
            seed,
            budget,
            max_new_bugs,
            comment,
            json,
        } => {
            let settings = diff_fuzz::Settings {
                config,
                repo,
                base,
                diff,
                plan,
                llm_command,
                agent,
                model,
                no_llm,
                code_graph,
                graphify,
                corpus,
                seed,
                budget,
                max_new_bugs,
                comment,
            };
            let outcome = diff_fuzz::run(&settings)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                println!("{}", outcome.comment);
            }
            if outcome.regressed() {
                std::process::exit(REGRESSION);
            }
            Ok(())
        }
        Command::Mcp { config } => mcp::serve(&mcp::absolute(&config)?),
        Command::Scorecard { runs, out } => {
            let card = scorecard::Scorecard::load(&runs)?;
            let out = out.unwrap_or_else(|| runs[0].clone());
            fs::create_dir_all(&out)?;
            fs::write(out.join("scorecard.md"), card.markdown())?;
            fs::write(out.join("scorecard.html"), card.html())?;
            fs::write(out.join("scorecard.json"), serde_json::to_string_pretty(&card)? + "\n")?;
            println!("wrote {}, .html and .json", out.join("scorecard.md").display());
            Ok(())
        }
        Command::Grammar { config } => {
            let file = FileConfig::load(Some(&config))?;
            fs::create_dir_all(&file.out)?;
            let schemas = Schemas::of(&file, &config)?;
            let mut slots = connect_all(&file, &config, &schemas, 0)?;
            grammar_run::run_grammars(&file, &mut slots, &schemas, &file.out)
        }
        Command::Sentences { config, grammar, count, rule } => {
            let file = FileConfig::load(Some(&config))?;
            let Some(settings) = file.grammars.get(&grammar) else { bail!("no grammar named {grammar} in the configuration") };
            let parsed = g4::Grammar::load(&settings.file)?;
            let start = settings.start.clone().unwrap_or_else(|| parsed.order[0].clone());
            let deriver = derive::Deriver::new(&parsed, &start, &settings.separator, &settings.vocabulary, &settings.prefer, &settings.typing);
            if let Some(rule) = &rule {
                print!("{}", deriver.describe_rule(rule));
                return Ok(());
            }
            let targets = deriver.targets(settings.coverage);
            let parser_rules = parsed.rules.values().filter(|rule| !rule.lexer).count();
            let reachable = parsed.rules.keys().filter(|name| !parsed.rules[*name].lexer && deriver.reachable(name)).count();
            println!("{}: {} parser rules (with lifted groups), {} reachable from {}, {} targets", parsed.name, parser_rules, reachable, start, targets.len());
            let mut seen = BTreeSet::new();
            let mut covered = BTreeSet::new();
            let mut sentences = 0;
            for target in &targets {
                if covered.contains(target) {
                    continue;
                }
                let sentence = deriver.sentence(target);
                covered.extend(sentence.covered.iter().cloned());
                if seen.insert(sentence.text.clone()) {
                    if sentences < count {
                        println!("{:60} {}", target.describe(&parsed), sentence.text);
                    }
                    sentences += 1;
                }
            }
            println!(
                "{} distinct sentences cover {} of {} targets",
                sentences,
                targets.iter().filter(|target| covered.contains(*target)).count(),
                targets.len()
            );
            Ok(())
        }
        Command::Repro { config, gql, cypher, engines, seed } => {
            let file = FileConfig::load_seeded(Some(&config), seed)?;
            let only = named(engines);
            let schemas = Schemas::of(&file, &config)?;
            let mut slots = connect_all(&file, &config, &schemas, 0)?;
            for slot in &mut slots {
                if only.as_ref().is_some_and(|only| !only.contains(&slot.name)) {
                    continue;
                }
                let text = if slot.profile.name == "gql" { gql.clone() } else { cypher.clone().unwrap_or_else(|| gql.clone()) };
                match slot.engine.read(&format!("{}{}", slot.profile.prefix, text))? {
                    engine::Outcome::Rows { columns, rows } => {
                        println!("{}: {} rows ({})", slot.name, rows.len(), columns.join(", "));
                        for key in value::multiset(&rows) {
                            println!("  {key}");
                        }
                    }
                    other => println!("{}: {other:?}", slot.name),
                }
            }
            Ok(())
        }
    }
}

/// Each engine's verdict on the queries `check` was given, and the bugs they came to.
fn print_checked(summary: &runner::Summary) {
    for result in &summary.given {
        for (engine, verdict) in &result.verdicts {
            let verified = if result.verified.contains(engine) { ", the answer computed from the data" } else { "" };
            println!("{engine}: {}{verified}", verdict.name());
            if let check::Verdict::Unsupported(what) = verdict {
                println!("  its dialect lacks {}", what.join(", "));
            }
        }
    }
    for text in &summary.texts {
        println!("{}", serde_json::to_string_pretty(text).unwrap_or_default());
    }
    for bug in &summary.bugs {
        println!("\n{}", bug.script().unwrap_or_else(|error| error.to_string()));
    }
}

/// The names of a comma-separated list.
fn named(list: Option<String>) -> Option<BTreeSet<String>> {
    list.map(|names| names.split(',').map(|name| name.trim().to_string()).collect())
}
