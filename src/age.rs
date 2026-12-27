//! Apache AGE: openCypher inside PostgreSQL. A query travels as `SELECT * FROM cypher('graph', $$ ... $$) AS (...)`,
//! which has to name as many columns as the query returns, and answers in AGE's own text form of JSON.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use postgres::{Client, NoTls, SimpleQueryMessage};

use crate::engine::{Engine, Outcome, Trial, cypher_load};
use crate::plan::Plan;
use crate::profile::Profile;
use crate::schema::Schema;
use crate::value::{Val, canonical_temporal};

pub struct Age {
    /// What `postgres` takes: `host=localhost port=5432 user=postgres password=...` or a postgres:// url.
    connection: String,
    graph: String,
    timeout: Duration,
    /// The engine's own session, and one that looks at its transactions from outside.
    clients: [Option<Client>; 2],
    restarts: usize,
}

/// How many columns a query returns: the items of its last RETURN outside every bracket and string.
pub fn width(query: &str) -> usize {
    let chars: Vec<char> = query.chars().collect();
    let (mut depth, mut at, mut items, mut returning) = (0i32, 0, 0, false);
    while at < chars.len() {
        match chars[at] {
            quote @ ('\'' | '"') => {
                at += 1;
                while at < chars.len() && chars[at] != quote {
                    at += if chars[at] == '\\' { 2 } else { 1 };
                }
            }
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 && returning => items += 1,
            c if c.is_ascii_alphabetic() => {
                let start = at;
                while at < chars.len() && (chars[at].is_ascii_alphanumeric() || chars[at] == '_') {
                    at += 1;
                }
                if depth == 0 {
                    match chars[start..at].iter().collect::<String>().as_str() {
                        "RETURN" => (items, returning) = (1, true),
                        "ORDER" | "SKIP" | "LIMIT" | "UNION" => returning = false,
                        _ => {}
                    }
                }
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    items
}

/// Reads agtype's text: JSON with bare NaN and Infinity, and `::vertex`, `::edge`, `::path` or `::numeric` after a
/// value it describes.
struct Reader<'a> {
    text: &'a str,
}

impl Reader<'_> {
    fn eat(&mut self, token: &str) -> bool {
        self.text = self.text.trim_start();
        match self.text.strip_prefix(token) {
            Some(rest) => {
                self.text = rest;
                true
            }
            None => false,
        }
    }

    fn string(&mut self) -> Option<String> {
        self.text = self.text.trim_start();
        // The string ends at the first quote no backslash escapes.
        let mut escaped = false;
        let end = self.text.char_indices().skip(1).find(|(_, c)| {
            let ends = *c == '"' && !escaped;
            escaped = *c == '\\' && !escaped;
            ends
        });
        let (quoted, rest) = self.text.split_at(end?.0 + 1);
        self.text = rest;
        serde_json::from_str(quoted).ok()
    }

    fn value(&mut self) -> Option<Val> {
        self.text = self.text.trim_start();
        let value = match self.text.chars().next()? {
            '"' => {
                let text = self.string()?;
                Val::Str(canonical_temporal(&text).unwrap_or(text))
            }
            '[' => {
                self.eat("[");
                let mut items = Vec::new();
                while !self.eat("]") {
                    items.push(self.value()?);
                    self.eat(",");
                }
                Val::List(items)
            }
            '{' => {
                self.eat("{");
                let mut fields = Vec::new();
                while !self.eat("}") {
                    let name = self.string()?;
                    self.eat(":");
                    fields.push((name, self.value()?));
                    self.eat(",");
                }
                Val::Map(fields)
            }
            _ => {
                let end = self.text.find([',', ']', '}', ' ', ':']).unwrap_or(self.text.len());
                let (token, rest) = self.text.split_at(end);
                self.text = rest;
                match token {
                    "null" => Val::Null,
                    "true" => Val::Bool(true),
                    "false" => Val::Bool(false),
                    token => match token.parse::<i64>() {
                        Ok(value) => Val::int(value as i128),
                        Err(_) => Val::Num(token.parse().ok()?),
                    },
                }
            }
        };
        let field = |name: &str| match &value {
            Val::Map(fields) => fields.iter().find(|(field, _)| field == name).map(|(_, value)| value.clone()),
            _ => None,
        };
        let label = || if let Some(Val::Str(label)) = field("label") { label } else { String::new() };
        let properties = || if let Some(Val::Map(fields)) = field("properties") { fields } else { vec![] };
        Some(if self.eat("::vertex") {
            Val::node(Some(label()).filter(|label| !label.is_empty()).into_iter().collect(), properties())
        } else if self.eat("::edge") {
            Val::relationship(&label(), properties())
        } else if self.eat("::path") {
            // Nodes and edges by turns.
            match value {
                Val::List(elements) => Val::path(elements.into_iter().skip(1).step_by(2).collect()),
                other => other,
            }
        } else {
            self.eat("::numeric");
            value
        })
    }
}

pub fn agtype(text: &str) -> Val {
    let mut reader = Reader { text };
    reader.value().filter(|_| reader.text.trim().is_empty()).unwrap_or_else(|| Val::Other(text.to_string()))
}

impl Age {
    pub fn new(connection: &str, graph: Option<String>, timeout: Duration) -> Age {
        Age { connection: connection.to_string(), graph: graph.unwrap_or_else(|| "graphfuzz".to_string()), timeout, clients: [None, None], restarts: 0 }
    }

    fn client(&mut self, index: usize) -> Result<&mut Client> {
        if self.clients[index].is_none() {
            let mut attempt = 0;
            let mut client = loop {
                match Client::connect(&self.connection, NoTls) {
                    Ok(client) => break client,
                    // After a crash PostgreSQL recovers before it takes connections.
                    Err(error) if attempt >= 20 || self.restarts == 0 => return Err(error).context("connecting to PostgreSQL"),
                    Err(_) => std::thread::sleep(Duration::from_millis(500)),
                }
                attempt += 1;
            };
            client
                .batch_execute(&format!(
                    "SET client_min_messages = error; CREATE EXTENSION IF NOT EXISTS age; LOAD 'age'; SET search_path = ag_catalog, \"$user\", public; \
                     SET statement_timeout = {}",
                    self.timeout.as_millis()
                ))
                .context("loading the age extension")?;
            self.clients[index] = Some(client);
        }
        Ok(self.clients[index].as_mut().expect("just connected"))
    }

    fn sql(&mut self, index: usize, sql: &str) -> Result<Outcome> {
        let answer = self.client(index)?.simple_query(sql);
        let messages = match answer {
            Ok(messages) => messages,
            Err(error) => {
                if let Some(error) = error.as_db_error() {
                    // 57014 is a cancelled statement; the classes 57P and 58 are the server going down.
                    return Ok(match error.code().code() {
                        "57014" => Outcome::Timeout,
                        code if code.starts_with("57P") => {
                            self.clients = [None, None];
                            self.restarts += 1;
                            Outcome::Crash(error.message().to_string())
                        }
                        code => Outcome::Error(format!("{code}: {}", error.message())),
                    });
                }
                self.clients = [None, None];
                self.restarts += 1;
                return Ok(Outcome::Crash(format!("the server closed the connection: {error}")));
            }
        };
        let mut columns = Vec::new();
        let mut rows = Vec::new();
        for message in &messages {
            if let SimpleQueryMessage::Row(row) = message {
                columns = row.columns().iter().map(|column| column.name().to_string()).collect();
                rows.push((0..row.len()).map(|column| row.get(column).map(agtype).unwrap_or(Val::Null)).collect());
            }
        }
        Ok(Outcome::Rows { columns, rows })
    }

    fn wrapped(&self, query: &str) -> String {
        let columns: Vec<String> = (0..width(query).max(1)).map(|column| format!("c{column} agtype")).collect();
        format!("SELECT * FROM cypher('{}', $graphfuzz$ {query} $graphfuzz$) AS ({})", self.graph, columns.join(", "))
    }
}

impl Engine for Age {
    fn setup(&mut self, schema: &Schema, _undirected: &Schema, profile: &Profile, load: bool) -> Result<()> {
        self.client(0)?;
        if !load {
            return Ok(());
        }
        // Drops only graphfuzz's own graph; there may be none.
        self.sql(0, &format!("SELECT drop_graph('{}', true)", self.graph))?;
        let mut statements = vec![format!("SELECT create_graph('{}')", self.graph)];
        statements.extend(cypher_load(schema, profile).iter().map(|query| self.wrapped(query)));
        for statement in statements {
            match self.sql(0, &statement)? {
                Outcome::Rows { .. } | Outcome::Done => {}
                other => bail!("loading the AGE fixture failed: {other:?}\n{statement}"),
            }
        }
        Ok(())
    }

    fn read(&mut self, query: &str) -> Result<Outcome> {
        let sql = self.wrapped(query);
        self.sql(0, &sql)
    }

    fn supports_settings(&self) -> bool {
        true
    }

    fn read_with(&mut self, before: &[String], query: &str, after: &[String]) -> Result<Outcome> {
        for setting in before {
            if let Outcome::Error(message) = self.sql(0, setting)? {
                return Ok(Outcome::Error(message));
            }
        }
        let outcome = self.read(query)?;
        for setting in after {
            self.sql(0, setting)?;
        }
        Ok(outcome)
    }

    fn transactional(&self) -> bool {
        true
    }

    fn rolled_back(&mut self, steps: &[String], reads: &[String], outside: &[String]) -> Result<Trial> {
        let mut trial = Trial { steps: vec![], inside: vec![], outside: vec![] };
        self.sql(0, "BEGIN")?;
        for (index, statement) in steps.iter().chain(reads).enumerate() {
            let sql = self.wrapped(statement);
            let outcome = self.sql(0, &sql)?;
            let failed = !matches!(outcome, Outcome::Rows { .. } | Outcome::Done);
            if index < steps.len() { &mut trial.steps } else { &mut trial.inside }.push(outcome);
            if failed {
                break;
            }
        }
        if trial.inside.len() == reads.len() {
            for statement in outside {
                let sql = self.wrapped(statement);
                trial.outside.push(self.sql(1, &sql)?);
            }
        }
        self.sql(0, "ROLLBACK")?;
        Ok(trial)
    }

    fn sandboxed(&mut self, statement: &str) -> Result<Outcome> {
        Ok(self.rolled_back(&[statement.to_string()], &[], &[])?.steps.into_iter().next().unwrap_or(Outcome::Done))
    }

    /// SQL, not Cypher: AGE's indexes are PostgreSQL's.
    fn execute(&mut self, statement: &str) -> Result<Outcome> {
        self.sql(0, statement)
    }

    fn plan(&mut self, query: &str) -> Result<Option<Plan>> {
        let sql = format!("EXPLAIN (FORMAT JSON, COSTS OFF) {}", self.wrapped(query));
        let messages = match self.client(0)?.simple_query(&sql) {
            Ok(messages) => messages,
            Err(_) => return Ok(None),
        };
        let text = messages.iter().find_map(|message| if let SimpleQueryMessage::Row(row) = message { row.get(0) } else { None });
        let plan = text.and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
        Ok(plan.and_then(|plan| Plan::from_json(plan.get(0)?.get("Plan")?, "Node Type")))
    }

    fn indexes(&self, schema: &Schema) -> (Vec<String>, Vec<String>) {
        let mut create = Vec::new();
        let mut drop = Vec::new();
        let labels = schema.nodes.iter().map(|node| (node.label, &node.props)).chain(schema.edges.iter().map(|edge| (edge.label, &edge.props)));
        for (label, props) in labels {
            create.push(format!("CREATE INDEX \"graphfuzz_{label}_all\" ON {}.\"{label}\" USING gin (properties)", self.graph));
            drop.push(format!("DROP INDEX IF EXISTS {}.\"graphfuzz_{label}_all\"", self.graph));
            for prop in props {
                create.push(format!(
                    "CREATE INDEX \"graphfuzz_{label}_{0}\" ON {1}.\"{label}\" USING btree (agtype_access_operator(VARIADIC ARRAY[properties, '\"{0}\"'::agtype]))",
                    prop.name, self.graph
                ));
                drop.push(format!("DROP INDEX IF EXISTS {}.\"graphfuzz_{label}_{}\"", self.graph, prop.name));
            }
        }
        (create, drop)
    }

    fn restarts(&self) -> usize {
        self.restarts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_querys_width_ignores_strings_brackets_and_earlier_returns() {
        assert_eq!(width("MATCH (n) RETURN n.a AS c0, [1, 2] AS c1, 'a, b\\', c' AS c2 ORDER BY c0, c1"), 3);
        assert_eq!(width("MATCH (n) RETURN n.a AS c0, 1 AS c1 UNION ALL MATCH (n) RETURN 1 AS c0, 2 AS c1"), 2);
        assert_eq!(width("CREATE (n {a: 1, b: 2})"), 0);
    }

    #[test]
    fn agtype_text_becomes_values() {
        let node = r#"{"id": 1, "label": "P", "properties": {"s": "it's \"q\"", "x": 1.5}}::vertex"#;
        let properties = vec![("s".to_string(), Val::Str("it's \"q\"".to_string())), ("x".to_string(), Val::Num(1.5))];
        assert_eq!(agtype(node), Val::node(vec!["P".to_string()], properties));
        assert_eq!(agtype("[1, 2.0, null, 1.5::numeric]"), Val::List(vec![Val::Num(1.0), Val::Num(2.0), Val::Null, Val::Num(1.5)]));
        assert_eq!(agtype("-Infinity"), Val::Num(f64::NEG_INFINITY));
        assert!(matches!(agtype("{broken"), Val::Other(_)));
    }
}
