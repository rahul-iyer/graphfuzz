//! Spanner Graph over Cloud Spanner's REST API, or its emulator's. Each node and edge type is a table, and one
//! property graph covers them all. Its GQL only reads, so data modification is skipped.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::ast::Lit;
use crate::engine::{Engine, Outcome, Trial};
use crate::profile::Profile;
use crate::schema::{Schema, Ty};
use crate::value::{Val, canonical_temporal};

pub struct Spanner {
    agent: ureq::Agent,
    /// Up to the version: `http://localhost:9020/v1`.
    root: String,
    /// `projects/p/instances/i`.
    instance: String,
    /// graphfuzz's own database, dropped and created again for each schema.
    database: String,
    headers: BTreeMap<String, String>,
    session: Option<String>,
}

fn sql_type(ty: Ty) -> &'static str {
    match ty {
        Ty::Int => "INT64",
        Ty::Float => "FLOAT64",
        Ty::Str => "STRING(MAX)",
        Ty::Bool => "BOOL",
        Ty::Date => "DATE",
        // Spanner has one datetime type, an instant; local ones are taken to be in UTC.
        Ty::LocalDateTime | Ty::ZonedDateTime => "TIMESTAMP",
        Ty::Decimal => "NUMERIC",
    }
}

/// A value as a mutation writes it: 64-bit integers, decimals and the odd doubles as text.
fn cell(value: &Lit) -> Value {
    match value {
        Lit::Int(value) => json!(value.to_string()),
        Lit::Float(value) if value.is_nan() => json!("NaN"),
        Lit::Float(value) if value.is_infinite() => json!(if *value > 0.0 { "Infinity" } else { "-Infinity" }),
        Lit::Float(value) => json!(value),
        Lit::Str(value) | Lit::Decimal(value) | Lit::Date(value) => json!(value),
        Lit::LocalDateTime(value) => json!(format!("{}Z", value.trim_end_matches('Z'))),
        Lit::ZonedDateTime(value) => json!(value),
        Lit::Bool(value) => json!(value),
        Lit::Null | Lit::Duration(_) => Value::Null,
    }
}

/// A result cell, read by its column's type.
fn value(cell: &Value, ty: &Value) -> Val {
    if cell.is_null() {
        return Val::Null;
    }
    let text = || cell.as_str().unwrap_or_default().to_string();
    match ty["code"].as_str().unwrap_or("") {
        "INT64" => text().parse::<i64>().map(|value| Val::int(value as i128)).unwrap_or_else(|_| Val::Other(cell.to_string())),
        "FLOAT64" | "FLOAT32" | "NUMERIC" => Val::Num(cell.as_f64().or_else(|| text().parse().ok()).unwrap_or(f64::NAN)),
        "DATE" | "TIMESTAMP" => Val::Str(canonical_temporal(&text()).unwrap_or_else(text)),
        "STRING" => Val::Str(text()),
        "ARRAY" => Val::List(cell.as_array().map(|items| items.iter().map(|item| value(item, &ty["arrayElementType"])).collect()).unwrap_or_default()),
        "BOOL" => Val::Bool(cell.as_bool().unwrap_or(false)),
        _ => Val::Other(cell.to_string()),
    }
}

impl Spanner {
    /// `url` ends in the instance: `http://localhost:9020/v1/projects/test/instances/test`.
    pub fn new(url: &str, database: Option<String>, headers: BTreeMap<String, String>, timeout: Duration) -> Result<Spanner> {
        let (host, rest) = url.trim_end_matches('/').split_once("/v1/").context("a Spanner url reads https://host/v1/projects/P/instances/I")?;
        if !rest.starts_with("projects/") || !rest.contains("/instances/") {
            bail!("a Spanner url reads https://host/v1/projects/P/instances/I, not {url}");
        }
        let config = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(timeout)).build();
        let mut headers = headers;
        if let (Ok(token), false) = (std::env::var("SPANNER_TOKEN"), headers.contains_key("Authorization")) {
            headers.insert("Authorization".to_string(), format!("Bearer {token}"));
        }
        Ok(Spanner {
            agent: config.into(),
            root: format!("{host}/v1"),
            instance: rest.to_string(),
            database: database.unwrap_or_else(|| "graphfuzz".to_string()),
            headers,
            session: None,
        })
    }

    fn database_path(&self) -> String {
        format!("{}/databases/{}", self.instance, self.database)
    }

    fn send(&self, method: &str, path: &str, body: &Value) -> Result<Value> {
        let url = format!("{}/{path}", self.root);
        let mut response = if method == "POST" {
            let mut request = self.agent.post(&url);
            for (name, value) in &self.headers {
                request = request.header(name, value);
            }
            request.send_json(body)?
        } else {
            let mut request = if method == "DELETE" { self.agent.delete(&url) } else { self.agent.get(&url) };
            for (name, value) in &self.headers {
                request = request.header(name, value);
            }
            request.call()?
        };
        Ok(response.body_mut().with_config().limit(256 * 1024 * 1024).read_json()?)
    }

    /// Sends a request that has to work, and waits for the operation it may start.
    fn must(&self, what: &str, path: &str, body: &Value) -> Result<Value> {
        let mut answer = self.send("POST", path, body).with_context(|| what.to_string())?;
        for _ in 0..600 {
            // The REST API puts an error in `error`; the emulator puts its fields at the top.
            if let Some(error) = answer.get("error").or_else(|| answer.get("code").map(|_| &answer)) {
                bail!("{what} failed: {error}");
            }
            let operation = answer["name"].as_str().filter(|name| name.contains("/operations/")).map(String::from);
            match operation {
                Some(name) if answer["done"] != json!(true) => {
                    std::thread::sleep(Duration::from_millis(500));
                    answer = self.send("GET", &name, &Value::Null)?;
                }
                _ => return Ok(answer),
            }
        }
        bail!("{what} did not finish")
    }

    fn session(&mut self) -> Result<String> {
        if let Some(session) = &self.session {
            return Ok(session.clone());
        }
        let answer = self.must("opening a Spanner session", &format!("{}/sessions", self.database_path()), &json!({}))?;
        let name = answer["name"].as_str().context("Spanner gave no session")?.to_string();
        self.session = Some(name.clone());
        Ok(name)
    }

    /// The tables and the property graph over them.
    fn definitions(schema: &Schema) -> Vec<String> {
        let quoted = |names: &mut dyn Iterator<Item = &str>| names.map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", ");
        let mut statements = Vec::new();
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        for node in &schema.nodes {
            let columns: Vec<String> =
                node.props.iter().map(|prop| format!("`{}` {}{}", prop.name, sql_type(prop.ty), if prop.required { " NOT NULL" } else { "" })).collect();
            statements.push(format!("CREATE TABLE `{}` ({}) PRIMARY KEY (id)", node.label, columns.join(", ")));
            let props = quoted(&mut node.props.iter().map(|prop| prop.name));
            nodes.push(format!("`{0}` KEY (id) LABEL `{0}` PROPERTIES ({props})", node.label));
        }
        for edge in schema.edges.iter().filter(|edge| !edge.undirected) {
            let columns: String = edge.props.iter().map(|prop| format!(", `{}` {}", prop.name, sql_type(prop.ty))).collect();
            let key = "graphfuzz_source, graphfuzz_target, graphfuzz_key";
            statements.push(format!(
                "CREATE TABLE `{}` (graphfuzz_source INT64 NOT NULL, graphfuzz_target INT64 NOT NULL, graphfuzz_key INT64 NOT NULL{columns}) PRIMARY KEY ({key})",
                edge.label
            ));
            let props = quoted(&mut edge.props.iter().map(|prop| prop.name));
            let props = if props.is_empty() { "NO PROPERTIES".to_string() } else { format!("PROPERTIES ({props})") };
            edges.push(format!(
                "`{0}` KEY ({key}) SOURCE KEY (graphfuzz_source) REFERENCES `{1}` (id) DESTINATION KEY (graphfuzz_target) REFERENCES `{2}` (id) LABEL `{0}` {props}",
                edge.label, edge.source, edge.target
            ));
        }
        let edges = if edges.is_empty() { String::new() } else { format!(" EDGE TABLES ({})", edges.join(", ")) };
        statements.push(format!("CREATE PROPERTY GRAPH graphfuzz NODE TABLES ({}){edges}", nodes.join(", ")));
        statements
    }

    fn mutations(schema: &Schema) -> Vec<Value> {
        let insert = |table: &str, cells: Vec<(&str, Value)>| {
            let (columns, values): (Vec<&str>, Vec<Value>) = cells.into_iter().unzip();
            json!({"insert": {"table": table, "columns": columns, "values": [values]}})
        };
        let nodes = schema.data.nodes.iter().map(|node| insert(node.label, node.props.iter().map(|(name, value)| (*name, cell(value))).collect()));
        let edges = schema.data.edges.iter().filter(|edge| !edge.undirected).enumerate().map(|(index, edge)| {
            let mut cells = vec![
                ("graphfuzz_source", json!(edge.source.1.to_string())),
                ("graphfuzz_target", json!(edge.target.1.to_string())),
                ("graphfuzz_key", json!(index.to_string())),
            ];
            cells.extend(edge.props.iter().map(|(name, value)| (*name, cell(value))));
            insert(edge.label, cells)
        });
        nodes.chain(edges).collect()
    }
}

impl Engine for Spanner {
    fn setup(&mut self, schema: &Schema, _undirected: &Schema, _profile: &Profile, load: bool) -> Result<()> {
        self.session = None;
        if !load {
            return Ok(());
        }
        // An emulator starts without instances; in the cloud the instance is the user's to make.
        if !self.root.contains("googleapis.com") {
            let (project, id) = self.instance.split_once("/instances/").unwrap_or((&self.instance, "graphfuzz"));
            let config = format!("{project}/instanceConfigs/emulator-config");
            let body = json!({"instanceId": id, "instance": {"config": config, "displayName": id, "nodeCount": 1}});
            let _ = self.send("POST", &format!("{project}/instances"), &body)?;
        }
        let _ = self.send("DELETE", &self.database_path(), &Value::Null)?;
        let body = json!({"createStatement": format!("CREATE DATABASE `{}`", self.database), "extraStatements": Spanner::definitions(schema)});
        self.must("creating the Spanner database", &format!("{}/databases", self.instance), &body)?;
        let session = self.session()?;
        for mutations in Spanner::mutations(schema).chunks(500) {
            let body = json!({"singleUseTransaction": {"readWrite": {}}, "mutations": mutations});
            self.must("loading the Spanner fixture", &format!("{session}:commit"), &body)?;
        }
        Ok(())
    }

    fn read(&mut self, query: &str) -> Result<Outcome> {
        let session = self.session()?;
        let answer = match self.send("POST", &format!("{session}:executeSql"), &json!({ "sql": query })) {
            Ok(answer) => answer,
            Err(error) if error.to_string().contains("timeout") => return Ok(Outcome::Timeout),
            Err(error) => return Ok(Outcome::Transport(error.to_string())),
        };
        if let Some(error) = answer.get("error").or_else(|| answer.get("code").map(|_| &answer)) {
            let message = error["message"].as_str().unwrap_or("");
            // 4 is DEADLINE_EXCEEDED.
            return Ok(if error["code"] == json!(4) { Outcome::Timeout } else { Outcome::Error(format!("{}: {message}", error["code"])) });
        }
        let fields = answer["metadata"]["rowType"]["fields"].as_array().cloned().unwrap_or_default();
        let columns = fields.iter().map(|field| field["name"].as_str().unwrap_or("").to_string()).collect();
        let rows = answer["rows"].as_array().map(Vec::as_slice).unwrap_or_default();
        let rows = rows.iter().map(|row| fields.iter().enumerate().map(|(index, field)| value(&row[index], &field["type"])).collect()).collect();
        Ok(Outcome::Rows { columns, rows })
    }

    fn transactional(&self) -> bool {
        false
    }

    fn rolled_back(&mut self, _steps: &[String], _reads: &[String], _outside: &[String]) -> Result<Trial> {
        bail!("Spanner Graph's GQL does not modify data")
    }

    fn sandboxed(&mut self, statement: &str) -> Result<Outcome> {
        // Its GQL cannot modify anything, so any sentence is safe.
        self.read(statement)
    }

    fn execute(&mut self, statement: &str) -> Result<Outcome> {
        let path = format!("{}/ddl", self.database_path());
        let body = json!({ "statements": [statement] });
        // The API changes a schema with PATCH.
        let mut request = self.agent.patch(format!("{}/{path}", self.root));
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        let mut answer: Value = request.send_json(&body)?.body_mut().read_json()?;
        while let Some(name) = answer["name"].as_str().filter(|_| answer["done"] != json!(true)).map(String::from) {
            std::thread::sleep(Duration::from_millis(500));
            answer = self.send("GET", &name, &Value::Null)?;
        }
        Ok(match answer.get("error").or_else(|| answer.get("code").map(|_| &answer)) {
            Some(error) => Outcome::Error(error.to_string()),
            None => Outcome::Done,
        })
    }

    fn indexes(&self, schema: &Schema) -> (Vec<String>, Vec<String>) {
        let nodes = schema.nodes.iter().map(|node| (node.label, &node.props));
        let edges = schema.edges.iter().filter(|edge| !edge.undirected).map(|edge| (edge.label, &edge.props));
        nodes
            .chain(edges)
            .flat_map(|(label, props)| props.iter().map(move |prop| (label, prop.name)))
            .map(|(label, prop)| (format!("CREATE INDEX graphfuzz_{label}_{prop} ON `{label}` (`{prop}`)"), format!("DROP INDEX graphfuzz_{label}_{prop}")))
            .unzip()
    }
}
