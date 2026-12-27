//! FalkorDB over RESP, the Redis protocol, with its `--compact` answers, which say each value's type. It has no
//! transactions, but it copies a graph in one command: data modification runs on a copy that is then deleted.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::engine::{Engine, Outcome, Trial, cypher_load};
use crate::plan::{self, Plan};
use crate::profile::Profile;
use crate::schema::Schema;
use crate::value::{Val, date_text, datetime_text};

/// A RESP reply.
#[derive(Clone, Debug, PartialEq)]
enum Reply {
    Nil,
    Int(i64),
    Text(String),
    Error(String),
    List(Vec<Reply>),
}

impl Reply {
    fn list(&self) -> &[Reply] {
        match self {
            Reply::List(items) => items,
            _ => &[],
        }
    }

    fn text(&self) -> &str {
        match self {
            Reply::Text(text) => text,
            _ => "",
        }
    }

    fn int(&self) -> i64 {
        match self {
            Reply::Int(value) => *value,
            Reply::Text(text) => text.parse().unwrap_or(0),
            _ => 0,
        }
    }

    /// The first error in the reply: a query that fails halfway reports it after the rows it had.
    fn error(&self) -> Option<&str> {
        match self {
            Reply::Error(message) => Some(message),
            Reply::List(items) => items.iter().find_map(Reply::error),
            _ => None,
        }
    }
}

/// The names FalkorDB's compact answers refer to by number.
#[derive(Default)]
struct Names {
    labels: Vec<String>,
    types: Vec<String>,
    properties: Vec<String>,
}

pub struct Falkor {
    address: String,
    user: String,
    password: String,
    graph: String,
    job: usize,
    timeout: Duration,
    connection: Option<BufReader<TcpStream>>,
    names: Names,
    restarts: usize,
}

fn read_reply(stream: &mut BufReader<TcpStream>) -> std::io::Result<Reply> {
    let mut line = String::new();
    if stream.read_line(&mut line)? == 0 {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    let line = line.trim_end();
    let (kind, rest) = line.split_at(1.min(line.len()));
    let size = || rest.parse::<i64>().map_err(|_| std::io::Error::new(ErrorKind::InvalidData, format!("not RESP: {line}")));
    Ok(match kind {
        "+" => Reply::Text(rest.to_string()),
        "-" => Reply::Error(rest.to_string()),
        ":" => Reply::Int(size()?),
        "$" => match size()? {
            ..0 => Reply::Nil,
            size => {
                let mut bytes = vec![0; size as usize + 2];
                stream.read_exact(&mut bytes)?;
                bytes.truncate(size as usize);
                Reply::Text(String::from_utf8_lossy(&bytes).into_owned())
            }
        },
        "*" => match size()? {
            ..0 => Reply::Nil,
            size => Reply::List((0..size).map(|_| read_reply(stream)).collect::<std::io::Result<_>>()?),
        },
        _ => return Err(std::io::Error::new(ErrorKind::InvalidData, format!("not RESP: {line}"))),
    })
}

impl Falkor {
    pub fn new(url: &str, user: &str, password: &str, graph: Option<String>, timeout: Duration, job: usize) -> Result<Falkor> {
        let address = match url.split_once("://") {
            Some(("redis" | "falkor", address)) => address.trim_end_matches('/'),
            Some((scheme, _)) => bail!("a FalkorDB url starts with redis://, not {scheme}://"),
            None => url,
        };
        Ok(Falkor {
            address: if address.contains(':') { address.to_string() } else { format!("{address}:6379") },
            user: user.to_string(),
            password: password.to_string(),
            graph: graph.unwrap_or_else(|| "graphfuzz".to_string()),
            job,
            timeout,
            connection: None,
            names: Names::default(),
            restarts: 0,
        })
    }

    fn connect(&self) -> Result<BufReader<TcpStream>> {
        let address = self.address.to_socket_addrs()?.next().with_context(|| format!("no address for {}", self.address))?;
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(5)).with_context(|| format!("connecting to {}", self.address))?;
        stream.set_nodelay(true)?;
        // The server stops a query at the timeout itself; the socket gives up only if it does not.
        stream.set_read_timeout(Some(self.timeout + Duration::from_secs(5)))?;
        Ok(BufReader::new(stream))
    }

    fn exchange(&mut self, arguments: &[&str]) -> std::io::Result<Reply> {
        let stream = self.connection.as_mut().expect("connected");
        let mut request = format!("*{}\r\n", arguments.len()).into_bytes();
        for argument in arguments {
            request.extend(format!("${}\r\n{argument}\r\n", argument.len()).bytes());
        }
        stream.get_mut().write_all(&request)?;
        read_reply(stream)
    }

    /// Sends one command; an outcome instead of a reply when there is none to have.
    fn command(&mut self, arguments: &[&str]) -> Result<std::result::Result<Reply, Outcome>> {
        if self.connection.is_none() {
            let mut attempt = 0;
            // Right after a crash the server may still be starting.
            self.connection = Some(loop {
                match self.connect() {
                    Ok(stream) => break stream,
                    Err(error) if attempt >= 10 || self.restarts == 0 => return Err(error),
                    Err(_) => std::thread::sleep(Duration::from_millis(500)),
                }
                attempt += 1;
            });
            if !self.password.is_empty() {
                let (user, password) = (if self.user.is_empty() { "default".to_string() } else { self.user.clone() }, self.password.clone());
                if let Reply::Error(message) = self.exchange(&["AUTH", &user, &password])? {
                    bail!("{} refused the login: {message}", self.address);
                }
            }
        }
        Ok(match self.exchange(arguments) {
            Ok(reply) => Ok(reply),
            Err(error) => {
                self.connection = None;
                self.restarts += 1;
                Err(match error.kind() {
                    ErrorKind::WouldBlock | ErrorKind::TimedOut => Outcome::Timeout,
                    _ => Outcome::Crash(format!("the server closed the connection: {error}")),
                })
            }
        })
    }

    fn query(&mut self, graph: &str, text: &str) -> Result<Outcome> {
        let limit = self.timeout.as_millis().to_string();
        let reply = match self.command(&["GRAPH.QUERY", graph, text, "--compact", "timeout", &limit])? {
            Ok(reply) => reply,
            Err(outcome) => return Ok(outcome),
        };
        if let Some(message) = reply.error() {
            return Ok(if message.contains("timed out") { Outcome::Timeout } else { Outcome::Error(message.to_string()) });
        }
        let [header, rows, _] = reply.list() else { return Ok(Outcome::Done) };
        let columns = header.list().iter().map(|column| column.list().last().map(|name| name.text().to_string()).unwrap_or_default()).collect();
        let mut result = Vec::new();
        for row in rows.list() {
            let mut values = Vec::new();
            for cell in row.list() {
                let value = match self.value(cell) {
                    Some(value) => value,
                    // A name added since the names were read.
                    None => {
                        self.read_names(graph)?;
                        self.value(cell).unwrap_or_else(|| Val::Other(format!("{cell:?}")))
                    }
                };
                values.push(value);
            }
            result.push(values);
        }
        Ok(Outcome::Rows { columns, rows: result })
    }

    fn read_names(&mut self, graph: &str) -> Result<()> {
        let mut read = |call: &str| -> Result<Vec<String>> {
            Ok(match self.command(&["GRAPH.QUERY", graph, call])? {
                Ok(reply) => reply.list().get(1).map(|rows| rows.list().iter().map(|row| row.list()[0].text().to_string()).collect()).unwrap_or_default(),
                Err(_) => vec![],
            })
        };
        let names = Names { labels: read("CALL db.labels()")?, types: read("CALL db.relationshipTypes()")?, properties: read("CALL db.propertyKeys()")? };
        self.names = names;
        Ok(())
    }

    /// A compact cell, `[type, value]`; None if it uses a name not read yet.
    fn value(&self, cell: &Reply) -> Option<Val> {
        let [kind, value] = cell.list() else { return Some(Val::Other(format!("{cell:?}"))) };
        let instant = |seconds: i64| {
            time::OffsetDateTime::from_unix_timestamp(seconds)
                .map(|value| Val::Str(datetime_text(value)))
                .unwrap_or_else(|_| Val::Other(format!("instant {seconds}")))
        };
        let properties = |entries: &Reply| -> Option<Vec<(String, Val)>> {
            let entry = |entry: &Reply| {
                let [name, kind, value] = entry.list() else { return None };
                Some((self.names.properties.get(name.int() as usize)?.clone(), self.value(&Reply::List(vec![kind.clone(), value.clone()]))?))
            };
            entries.list().iter().map(entry).collect()
        };
        Some(match kind.int() {
            1 => Val::Null,
            2 => Val::Str(value.text().to_string()),
            3 => Val::int(value.int() as i128),
            4 => Val::Bool(value.text() == "true"),
            5 => Val::Num(value.text().trim_start_matches('+').parse().unwrap_or(f64::NAN)),
            6 => Val::List(value.list().iter().map(|item| self.value(item)).collect::<Option<_>>()?),
            7 => match value.list() {
                [_, label, _, _, entries] => Val::relationship(self.names.types.get(label.int() as usize)?, properties(entries)?),
                _ => Val::Other(format!("{value:?}")),
            },
            8 => match value.list() {
                [_, labels, entries] => {
                    let labels = labels.list().iter().map(|label| self.names.labels.get(label.int() as usize).cloned()).collect::<Option<_>>()?;
                    Val::node(labels, properties(entries)?)
                }
                _ => Val::Other(format!("{value:?}")),
            },
            // A list of nodes and a list of edges, each a cell.
            9 => match value.list().get(1).and_then(|edges| edges.list().get(1)) {
                Some(edges) => Val::path(edges.list().iter().map(|edge| self.value(edge)).collect::<Option<_>>()?),
                None => Val::Other(format!("{value:?}")),
            },
            10 => {
                let pairs = value.list().chunks(2).map(|pair| Some((pair[0].text().to_string(), self.value(pair.get(1)?)?)));
                Val::Map(pairs.collect::<Option<_>>()?)
            }
            13 => instant(value.int()),
            14 => match time::OffsetDateTime::from_unix_timestamp(value.int()) {
                Ok(value) => Val::Str(date_text(value.date())),
                Err(_) => Val::Other(format!("date {}", value.int())),
            },
            other => Val::Other(format!("type {other}: {value:?}")),
        })
    }

    fn scratch(&self) -> String {
        format!("{}:{}", self.graph, self.job)
    }
}

impl Engine for Falkor {
    fn setup(&mut self, schema: &Schema, _undirected: &Schema, profile: &Profile, load: bool) -> Result<()> {
        let graph = self.graph.clone();
        if load {
            // By default a result ends silently at 10,000 rows. This holds until the server restarts.
            let _ = self.command(&["GRAPH.CONFIG", "SET", "RESULTSET_SIZE", "-1"])?;
            // Deletes only graphfuzz's own graph; there may be none.
            let _ = self.command(&["GRAPH.DELETE", &graph])?;
            for statement in cypher_load(schema, profile) {
                match self.query(&graph, &statement)? {
                    Outcome::Rows { .. } | Outcome::Done => {}
                    other => bail!("loading the FalkorDB fixture failed: {other:?}\n{statement}"),
                }
            }
        }
        self.read_names(&graph)
    }

    fn read(&mut self, query: &str) -> Result<Outcome> {
        let graph = self.graph.clone();
        self.query(&graph, query)
    }

    fn transactional(&self) -> bool {
        true
    }

    fn rolled_back(&mut self, steps: &[String], reads: &[String], outside: &[String]) -> Result<Trial> {
        let (graph, scratch) = (self.graph.clone(), self.scratch());
        let _ = self.command(&["GRAPH.DELETE", &scratch])?;
        let mut trial = Trial { steps: vec![], inside: vec![], outside: vec![] };
        match self.command(&["GRAPH.COPY", &graph, &scratch])? {
            Ok(reply) => {
                if let Some(message) = reply.error() {
                    bail!("GRAPH.COPY failed: {message}");
                }
            }
            Err(outcome) => {
                trial.steps.push(outcome);
                return Ok(trial);
            }
        }
        for (index, statement) in steps.iter().chain(reads).enumerate() {
            let outcome = self.query(&scratch, statement)?;
            let failed = !matches!(outcome, Outcome::Rows { .. } | Outcome::Done);
            if index < steps.len() { &mut trial.steps } else { &mut trial.inside }.push(outcome);
            if failed && index < steps.len() {
                break;
            }
        }
        for statement in outside {
            trial.outside.push(self.query(&graph, statement)?);
        }
        let _ = self.command(&["GRAPH.DELETE", &scratch])?;
        // A modification may have added names, whose numbers differ in the copy.
        self.read_names(&graph)?;
        Ok(trial)
    }

    fn sandboxed(&mut self, statement: &str) -> Result<Outcome> {
        Ok(self.rolled_back(&[statement.to_string()], &[], &[])?.steps.into_iter().next().unwrap_or(Outcome::Done))
    }

    fn execute(&mut self, statement: &str) -> Result<Outcome> {
        self.read(statement)
    }

    fn plan(&mut self, query: &str) -> Result<Option<Plan>> {
        let graph = self.graph.clone();
        Ok(match self.command(&["GRAPH.EXPLAIN", &graph, query])? {
            Ok(reply) => plan::from_indented(&reply.list().iter().map(|line| line.text().to_string()).collect::<Vec<_>>(), 4),
            Err(_) => None,
        })
    }

    fn indexes(&self, schema: &Schema) -> (Vec<String>, Vec<String>) {
        let nodes = schema.nodes.iter().flat_map(|node| node.props.iter().map(move |prop| format!("(n:{}) ON (n.{})", node.label, prop.name)));
        let edges = schema.edges.iter().filter(|edge| !edge.undirected);
        let edges = edges.flat_map(|edge| edge.props.iter().map(move |prop| format!("()-[n:{}]-() ON (n.{})", edge.label, prop.name)));
        nodes.chain(edges).map(|target| (format!("CREATE INDEX FOR {target}"), format!("DROP INDEX FOR {target}"))).unzip()
    }

    fn restarts(&self) -> usize {
        self.restarts
    }
}
