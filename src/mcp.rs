//! `graphfuzz mcp`: the fuzzer as tools for a coding agent, over the Model Context Protocol on stdin and stdout.
//! Every tool runs graphfuzz again as a process of its own, so a crash or a hang ends one call and not the server.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::config::FileConfig;
use crate::corpus::Bug;
use crate::generate::{FEATURES, GROUPS};
use crate::runner::{REGRESSION, Schemas};

/// Protocol versions whose initialize, tools/list and tools/call are the ones below, newest first.
const VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// The longest a tool call may fuzz.
const MOST_SECONDS: u64 = 1800;

pub fn serve(config: &Path) -> Result<()> {
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let answer = match serde_json::from_str::<Value>(&line) {
            Ok(message) => answer(&message, |tool, arguments| call(config, tool, arguments)),
            Err(error) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": error.to_string()}})),
        };
        if let Some(answer) = answer {
            writeln!(out, "{answer}")?;
            out.flush()?;
        }
    }
    Ok(())
}

/// The response to one message; None for a notification, which gets none.
fn answer(message: &Value, call: impl Fn(&str, &Value) -> Result<Value>) -> Option<Value> {
    let id = message.get("id")?.clone();
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let result = match message["method"].as_str().unwrap_or("") {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or("");
            let version = VERSIONS.iter().find(|version| **version == asked).unwrap_or(&VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "graphfuzz", "version": env!("CARGO_PKG_VERSION")},
                "instructions": "Finds wrong answers and crashes in graph query engines. After changing an engine: replay_corpus for known bugs, describe for the feature names and the graph of a seed, then fuzz_focus on what the change touches, or check_query for one query.",
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => match call(params["name"].as_str().unwrap_or(""), &params["arguments"]) {
            Ok(value) => json!({"content": [{"type": "text", "text": value.to_string()}], "structuredContent": value, "isError": false}),
            Err(error) => json!({"content": [{"type": "text", "text": format!("{error:#}")}], "isError": true}),
        },
        method => return Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("no method {method}")}})),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn tools() -> Value {
    let seed = json!({"type": "integer", "description": "Decides the graph, its data and the generated queries. The configuration's when omitted."});
    json!([
        {
            "name": "fuzz_focus",
            "description": "Fuzz the configured engines for a limited time, using the given features wherever possible. Returns the distinct bugs, each reduced to a small graph and query. Given a baseline, tells new bugs from known ones.",
            "inputSchema": {"type": "object", "properties": {
                "features": {"type": "array", "items": {"type": "string"}, "description": "Feature or group names, from describe. Everything when omitted."},
                "budget_seconds": {"type": "integer", "minimum": 5, "maximum": MOST_SECONDS, "description": "600 when omitted: ten minutes. Give less if you cannot wait that long."},
                "queries": {"type": "array", "items": {"type": "string"}, "description": "GQL queries over the seed's graph to check first, through every oracle."},
                "max_new_bugs": {"type": "integer", "minimum": 1, "description": "Stop early once this many were found."},
                "baseline": {"type": "string", "description": "A corpus directory or an earlier bugs.json with the bugs already known."},
                "save_to": {"type": "string", "description": "A corpus directory to write new bugs to, for replay_corpus."},
                "seed": seed,
            }},
        },
        {
            "name": "check_query",
            "description": "Run one query on every engine over the seed's graph and check it with every oracle: the reference engine, the answer computed from the data, planner variants, and rewrites that must not change the answer.",
            "inputSchema": {"type": "object", "required": ["gql"], "properties": {
                "gql": {"type": "string", "description": "The query in ISO GQL."},
                "cypher": {"type": "string", "description": "The same query for Cypher engines, if the GQL text does not run there and graphfuzz cannot translate it."},
                "seed": seed,
            }},
        },
        {
            "name": "replay_corpus",
            "description": "Run every saved bug again on its own small graph. Says which still fail, and whether one marked fixed fails again.",
            "inputSchema": {"type": "object", "properties": {
                "corpus": {"type": "string", "description": "The corpus directory; 'corpus' when omitted."},
                "engines": {"type": "array", "items": {"type": "string"}},
                "update": {"type": "boolean", "description": "Record which bugs are now fixed."},
            }},
        },
        {
            "name": "describe",
            "description": "The feature and group names fuzz_focus takes, and the graph (labels, properties, data shapes) of a seed that queries can use.",
            "inputSchema": {"type": "object", "properties": {"seed": seed}},
        },
    ])
}

/// The command line that does a tool's work, after the configuration.
fn command_line(tool: &str, arguments: &Value) -> Result<Vec<String>> {
    let text = |name: &str| arguments[name].as_str().map(String::from);
    let list = |name: &str| -> Vec<String> { arguments[name].as_array().into_iter().flatten().filter_map(|item| item.as_str().map(String::from)).collect() };
    let mut line = Vec::new();
    let mut option = |name: &str, value: Option<String>| line.extend(value.map(|value| format!("--{name}={value}")));
    let seed = arguments["seed"].as_u64().map(|seed| seed.to_string());
    match tool {
        "fuzz_focus" => {
            option("budget", Some(format!("{}s", arguments["budget_seconds"].as_u64().unwrap_or(600).clamp(5, MOST_SECONDS))));
            option("focus", Some(list("features").join(",")).filter(|names| !names.is_empty()));
            option("max-new-bugs", arguments["max_new_bugs"].as_u64().map(|count| count.to_string()));
            option("baseline", text("baseline"));
            option("corpus", text("save_to"));
            option("seed", seed);
            list("queries").into_iter().for_each(|query| option("query", Some(query)));
            line.splice(0..0, ["run".to_string(), "--json".to_string()]);
        }
        "check_query" => {
            option("gql", Some(text("gql").context("check_query needs gql")?));
            option("cypher", text("cypher"));
            option("seed", seed);
            line.splice(0..0, ["check".to_string(), "--json".to_string()]);
        }
        "replay_corpus" => {
            option("corpus", text("corpus"));
            option("engines", Some(list("engines").join(",")).filter(|names| !names.is_empty()));
            if arguments["update"].as_bool() == Some(true) {
                line.push("--update".to_string());
            }
            line.splice(0..0, ["replay".to_string(), "--json".to_string()]);
        }
        other => bail!("no tool named {other}"),
    }
    Ok(line)
}

fn call(config: &Path, tool: &str, arguments: &Value) -> Result<Value> {
    if tool == "describe" {
        return describe(config, arguments["seed"].as_u64());
    }
    let line = command_line(tool, arguments)?;
    let output = Command::new(std::env::current_exe()?)
        .args(&line)
        .arg("--config")
        .arg(config)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("starting graphfuzz")?;
    // A regression is an answer, not a failure to answer.
    if !output.status.success() && output.status.code() != Some(REGRESSION) {
        let errors = String::from_utf8_lossy(&output.stderr);
        let last: Vec<&str> = errors.lines().rev().take(20).collect();
        bail!("graphfuzz {} failed:\n{}", line[0], last.into_iter().rev().collect::<Vec<_>>().join("\n"));
    }
    let mut value: Value = serde_json::from_slice(&output.stdout).context("reading graphfuzz's answer")?;
    if let Some(bugs) = value.get_mut("bugs").and_then(Value::as_array_mut) {
        for bug in bugs {
            if let Ok(whole) = serde_json::from_value::<Bug>(bug.clone()) {
                *bug = whole.brief();
            }
        }
    }
    if value.is_array() {
        value = json!({"bugs": value, "regressed": output.status.code() == Some(REGRESSION)});
    }
    Ok(value)
}

fn describe(config: &Path, seed: Option<u64>) -> Result<Value> {
    let file = FileConfig::load_seeded(Some(config), seed)?;
    let schemas = Schemas::of(&file, config)?;
    let named = |pairs: Vec<(&str, Value)>| pairs.into_iter().map(|(name, value)| (name.to_string(), value)).collect::<serde_json::Map<_, _>>();
    Ok(json!({
        "seed": file.seed,
        "engines": file.engines.iter().filter(|(_, engine)| engine.enabled).map(|(name, _)| name).collect::<Vec<_>>(),
        "reference": file.reference,
        "graph": format!("{}\n\n{}", schemas.compared.describe(), schemas.compared.traits.describe()),
        "features": named(FEATURES.iter().map(|(name, what)| (*name, json!(what))).collect()),
        "groups": named(GROUPS.iter().map(|(name, members)| (*name, json!(members))).collect()),
    }))
}

/// The configuration as an absolute path: an agent may start the server anywhere.
pub fn absolute(config: &Path) -> Result<PathBuf> {
    config.canonicalize().with_context(|| format!("no configuration at {}", config.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_protocol_is_answered() {
        let ask = |message: Value| answer(&message, |tool, _| if tool == "good" { Ok(json!({"bugs": []})) } else { bail!("no tool named {tool}") });
        let hello = ask(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}})).unwrap();
        assert_eq!(hello["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(ask(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})), None);
        let listed = ask(json!({"jsonrpc": "2.0", "id": "a", "method": "tools/list"})).unwrap();
        assert_eq!(listed["id"], "a");
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 4);
        let good = ask(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "good", "arguments": {}}})).unwrap();
        assert_eq!(good["result"]["structuredContent"], json!({"bugs": []}));
        let bad = ask(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "bad"}})).unwrap();
        assert_eq!(bad["result"]["isError"], true);
        assert_eq!(ask(json!({"jsonrpc": "2.0", "id": 4, "method": "nope"})).unwrap()["error"]["code"], -32601);
    }

    #[test]
    fn arguments_cannot_become_options() {
        let line = command_line("check_query", &json!({"gql": "--config=evil", "seed": 3})).unwrap();
        assert_eq!(line, ["check", "--json", "--gql=--config=evil", "--seed=3"]);
        let line = command_line("fuzz_focus", &json!({"features": ["optional", "exists"], "budget_seconds": 99999, "queries": ["RETURN 1 AS x"]})).unwrap();
        assert_eq!(line, ["run", "--json", "--budget=1800s", "--focus=optional,exists", "--query=RETURN 1 AS x"]);
        assert!(command_line("check_query", &json!({})).is_err());
    }
}
