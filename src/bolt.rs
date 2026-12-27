//! Neo4j and Memgraph over Bolt, their native protocol: PackStream values in chunked messages on one TCP
//! connection. It is quicker than HTTP and returns every value with its type. `bolt://` only: a server that
//! insists on TLS needs a proxy, or its HTTP endpoint.

use std::io::{BufReader, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::engine::{Engine, Outcome, Trial, cypher_load, neo4j_indexes};
use crate::plan::Plan;
use crate::profile::Profile;
use crate::schema::Schema;
use crate::value::{Val, date_text, datetime_text};

/// A PackStream value. Integers keep their type, which `Val` does not need but the protocol does.
#[derive(Clone, Debug, PartialEq)]
enum Pack {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    List(Vec<Pack>),
    Map(Vec<(String, Pack)>),
    Struct(u8, Vec<Pack>),
}

impl Pack {
    fn text(value: &str) -> Pack {
        Pack::Str(value.to_string())
    }

    fn get(&self, key: &str) -> Option<&Pack> {
        match self {
            Pack::Map(fields) => fields.iter().find(|(name, _)| name == key).map(|(_, value)| value),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Pack::Str(value) => Some(value),
            _ => None,
        }
    }

    fn as_int(&self) -> Option<i64> {
        match self {
            Pack::Int(value) => Some(*value),
            _ => None,
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        // A size after its marker: in the marker itself when small, else in one, two or four bytes.
        fn sized(out: &mut Vec<u8>, tiny: Option<u8>, markers: [u8; 3], size: usize) {
            match (tiny, size) {
                (Some(tiny), 0..=15) => out.push(tiny | size as u8),
                (_, 0..=0xff) => out.extend([markers[0], size as u8]),
                (_, 0x100..=0xffff) => {
                    out.push(markers[1]);
                    out.extend((size as u16).to_be_bytes());
                }
                _ => {
                    out.push(markers[2]);
                    out.extend((size as u32).to_be_bytes());
                }
            }
        }
        match self {
            Pack::Null => out.push(0xc0),
            Pack::Bool(value) => out.push(if *value { 0xc3 } else { 0xc2 }),
            Pack::Int(value) => match *value {
                -16..=127 => out.push(*value as i8 as u8),
                -128..=-17 => out.extend([0xc8, *value as i8 as u8]),
                -32_768..=32_767 => {
                    out.push(0xc9);
                    out.extend((*value as i16).to_be_bytes());
                }
                -2_147_483_648..=2_147_483_647 => {
                    out.push(0xca);
                    out.extend((*value as i32).to_be_bytes());
                }
                _ => {
                    out.push(0xcb);
                    out.extend(value.to_be_bytes());
                }
            },
            Pack::Float(value) => {
                out.push(0xc1);
                out.extend(value.to_be_bytes());
            }
            Pack::Str(value) => {
                sized(out, Some(0x80), [0xd0, 0xd1, 0xd2], value.len());
                out.extend(value.as_bytes());
            }
            Pack::Bytes(value) => {
                sized(out, None, [0xcc, 0xcd, 0xce], value.len());
                out.extend(value);
            }
            Pack::List(items) => {
                sized(out, Some(0x90), [0xd4, 0xd5, 0xd6], items.len());
                items.iter().for_each(|item| item.write(out));
            }
            Pack::Map(fields) => {
                sized(out, Some(0xa0), [0xd8, 0xd9, 0xda], fields.len());
                for (name, value) in fields {
                    Pack::text(name).write(out);
                    value.write(out);
                }
            }
            Pack::Struct(tag, fields) => {
                out.extend([0xb0 | fields.len() as u8, *tag]);
                fields.iter().for_each(|field| field.write(out));
            }
        }
    }

    /// Reads one value from the front of `bytes`.
    fn read(bytes: &mut &[u8]) -> Result<Pack> {
        fn take<'a>(bytes: &mut &'a [u8], count: usize) -> Result<&'a [u8]> {
            if bytes.len() < count {
                bail!("a Bolt message ends inside a value");
            }
            let (head, rest) = bytes.split_at(count);
            *bytes = rest;
            Ok(head)
        }
        fn size(bytes: &mut &[u8], width: usize) -> Result<usize> {
            Ok(take(bytes, width)?.iter().fold(0, |size, byte| size << 8 | *byte as usize))
        }
        fn text(bytes: &mut &[u8], size: usize) -> Result<Pack> {
            Ok(Pack::Str(String::from_utf8(take(bytes, size)?.to_vec()).context("a Bolt string is not UTF-8")?))
        }
        fn list(bytes: &mut &[u8], size: usize) -> Result<Vec<Pack>> {
            (0..size).map(|_| Pack::read(bytes)).collect()
        }
        fn map(bytes: &mut &[u8], size: usize) -> Result<Pack> {
            let entry = |bytes: &mut &[u8]| {
                let name = Pack::read(bytes)?;
                Ok((name.as_str().context("a Bolt map key is not a string")?.to_string(), Pack::read(bytes)?))
            };
            Ok(Pack::Map((0..size).map(|_| entry(bytes)).collect::<Result<_>>()?))
        }
        let marker = take(bytes, 1)?[0];
        let low = (marker & 0x0f) as usize;
        Ok(match marker {
            0x00..=0x7f | 0xf0..=0xff => Pack::Int(marker as i8 as i64),
            0x80..=0x8f => text(bytes, low)?,
            0x90..=0x9f => Pack::List(list(bytes, low)?),
            0xa0..=0xaf => map(bytes, low)?,
            0xb0..=0xbf => {
                let tag = take(bytes, 1)?[0];
                Pack::Struct(tag, list(bytes, low)?)
            }
            0xc0 => Pack::Null,
            0xc1 => Pack::Float(f64::from_be_bytes(take(bytes, 8)?.try_into()?)),
            0xc2 => Pack::Bool(false),
            0xc3 => Pack::Bool(true),
            0xc8 => Pack::Int(take(bytes, 1)?[0] as i8 as i64),
            0xc9 => Pack::Int(i16::from_be_bytes(take(bytes, 2)?.try_into()?) as i64),
            0xca => Pack::Int(i32::from_be_bytes(take(bytes, 4)?.try_into()?) as i64),
            0xcb => Pack::Int(i64::from_be_bytes(take(bytes, 8)?.try_into()?)),
            0xcc..=0xce => {
                let size = size(bytes, 1 << (marker - 0xcc))?;
                Pack::Bytes(take(bytes, size)?.to_vec())
            }
            0xd0..=0xd2 => {
                let size = size(bytes, 1 << (marker - 0xd0))?;
                text(bytes, size)?
            }
            0xd4..=0xd6 => {
                let size = size(bytes, 1 << (marker - 0xd4))?;
                Pack::List(list(bytes, size)?)
            }
            0xd8..=0xda => {
                let size = size(bytes, 1 << (marker - 0xd8))?;
                map(bytes, size)?
            }
            other => bail!("unknown PackStream marker {other:#x}"),
        })
    }

    /// The value as graphfuzz compares it.
    fn value(&self) -> Val {
        let properties = |value: &Pack| match value {
            Pack::Map(fields) => fields.iter().map(|(name, value)| (name.clone(), value.value())).collect(),
            _ => vec![],
        };
        let labels = |value: &Pack| match value {
            Pack::List(items) => items.iter().filter_map(|item| item.as_str().map(String::from)).collect(),
            _ => vec![],
        };
        let instant = |seconds: i64, nanos: i64| {
            time::OffsetDateTime::from_unix_timestamp_nanos(seconds as i128 * 1_000_000_000 + nanos as i128)
                .map(|value| Val::Str(datetime_text(value)))
                .unwrap_or_else(|_| Val::Other(format!("instant {seconds}.{nanos}")))
        };
        match self {
            Pack::Null => Val::Null,
            Pack::Bool(value) => Val::Bool(*value),
            Pack::Int(value) => Val::int(*value as i128),
            Pack::Float(value) => Val::Num(*value),
            Pack::Str(value) => Val::Str(value.clone()),
            Pack::Bytes(value) => Val::Other(format!("{value:?}")),
            Pack::List(items) => Val::List(items.iter().map(Pack::value).collect()),
            Pack::Map(fields) => Val::Map(fields.iter().map(|(name, value)| (name.clone(), value.value())).collect()),
            Pack::Struct(tag, fields) => match (tag, fields.as_slice()) {
                (b'N', [_, names, props, ..]) => Val::node(labels(names), properties(props)),
                (b'R', [_, _, _, label, props, ..]) => Val::relationship(label.as_str().unwrap_or(""), properties(props)),
                (b'r', [_, label, props, ..]) => Val::relationship(label.as_str().unwrap_or(""), properties(props)),
                // A path lists its distinct relationships once, and the ones it takes by number: from 1, and
                // negative against their direction.
                (b'P', [_, Pack::List(relationships), Pack::List(indices)]) => {
                    let taken = indices.iter().step_by(2).filter_map(|index| relationships.get((index.as_int()?.unsigned_abs() as usize).wrapping_sub(1)));
                    Val::path(taken.map(Pack::value).collect())
                }
                (b'D', [Pack::Int(days)]) => {
                    let date = time::Date::from_calendar_date(1970, time::Month::January, 1).unwrap().checked_add(time::Duration::days(*days));
                    date.map(|date| Val::Str(date_text(date))).unwrap_or_else(|| Val::Other(format!("day {days}")))
                }
                // A local datetime, and a zoned one, which since Bolt 5 counts in UTC.
                (b'd', [Pack::Int(seconds), Pack::Int(nanos)]) | (b'I' | b'i', [Pack::Int(seconds), Pack::Int(nanos), _]) => instant(*seconds, *nanos),
                // Before Bolt 5 a zoned datetime counted in its own zone.
                (b'F', [Pack::Int(seconds), Pack::Int(nanos), Pack::Int(offset)]) => instant(seconds - offset, *nanos),
                (b'E', [Pack::Int(months), Pack::Int(days), Pack::Int(seconds), Pack::Int(nanos)]) => {
                    Val::Str(format!("P{months}M{days}DT{seconds}.{nanos:09}S"))
                }
                (tag, fields) => Val::Other(format!("struct {} {fields:?}", *tag as char)),
            },
        }
    }
}

const HELLO: u8 = 0x01;
const GOODBYE: u8 = 0x02;
const RESET: u8 = 0x0f;
const RUN: u8 = 0x10;
const BEGIN: u8 = 0x11;
const ROLLBACK: u8 = 0x13;
const PULL: u8 = 0x3f;
const LOGON: u8 = 0x6a;
const SUCCESS: u8 = 0x70;
const RECORD: u8 = 0x71;
const IGNORED: u8 = 0x7e;
const FAILURE: u8 = 0x7f;

/// An answer with more rows than this counts as one that never ends.
const MOST_ROWS: usize = 1_000_000;

/// Why an exchange stopped.
enum Broken {
    /// The server answered with a failure; the session goes on after a RESET.
    Failure(String),
    /// Nothing came back in time.
    Timeout,
    /// The connection is gone.
    Lost(String),
}

impl From<std::io::Error> for Broken {
    fn from(error: std::io::Error) -> Broken {
        match error.kind() {
            ErrorKind::WouldBlock | ErrorKind::TimedOut => Broken::Timeout,
            _ => Broken::Lost(error.to_string()),
        }
    }
}

impl From<anyhow::Error> for Broken {
    fn from(error: anyhow::Error) -> Broken {
        Broken::Lost(error.to_string())
    }
}

/// One Bolt session.
struct Session {
    stream: BufReader<TcpStream>,
    /// How long one statement may take, its rows included.
    timeout: Duration,
    /// What the server calls itself.
    server: String,
    database: Option<String>,
}

/// What one statement returned: its columns, its rows, and the summary after them.
type Answer = (Vec<String>, Vec<Vec<Val>>, Pack);

impl Session {
    fn open(address: &str, user: &str, password: &str, database: Option<String>, timeout: Duration) -> Result<Session> {
        let target = address.to_socket_addrs().with_context(|| format!("resolving {address}"))?.next().with_context(|| format!("no address for {address}"))?;
        let mut stream = TcpStream::connect_timeout(&target, Duration::from_secs(5)).with_context(|| format!("connecting to {address}"))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        // Versions 5.0 to 5.4, 5.2 alone for servers that ignore ranges, 4.4, and 4.3.
        stream.write_all(&[0x60, 0x60, 0xb0, 0x17, 0, 4, 4, 5, 0, 0, 2, 5, 0, 0, 4, 4, 0, 0, 3, 4])?;
        let mut version = [0; 4];
        stream.read_exact(&mut version).context("no Bolt handshake: is this a Bolt port without TLS?")?;
        let (major, minor) = (version[3], version[2]);
        if major == 0 {
            bail!("{address} speaks no Bolt version from 4.3 to 5.4");
        }
        let mut session = Session { stream: BufReader::new(stream), timeout, server: String::new(), database };
        let credentials = vec![
            ("scheme".to_string(), Pack::text(if user.is_empty() { "none" } else { "basic" })),
            ("principal".to_string(), Pack::text(user)),
            ("credentials".to_string(), Pack::text(password)),
        ];
        let mut hello = vec![("user_agent".to_string(), Pack::text("graphfuzz/0.1"))];
        // Required since 5.3.
        if (major, minor) >= (5, 3) {
            hello.push(("bolt_agent".to_string(), Pack::Map(vec![("product".to_string(), Pack::text("graphfuzz/0.1"))])));
        }
        // Since 5.1 the credentials have a message of their own.
        let logon = (major, minor) >= (5, 1);
        if !logon {
            hello.extend(credentials.clone());
        }
        let mut exchange = || -> std::result::Result<Pack, Broken> {
            let greeting = session.ask(HELLO, vec![Pack::Map(hello.clone())])?;
            if logon {
                session.ask(LOGON, vec![Pack::Map(credentials.clone())])?;
            }
            Ok(greeting)
        };
        match exchange() {
            Ok(greeting) => session.server = greeting.get("server").and_then(Pack::as_str).unwrap_or("").to_string(),
            Err(Broken::Failure(message) | Broken::Lost(message)) => bail!("{address} refused the session: {message}"),
            Err(Broken::Timeout) => bail!("{address} did not answer the greeting"),
        }
        Ok(session)
    }

    fn send(&mut self, tag: u8, fields: Vec<Pack>) -> std::result::Result<(), Broken> {
        let mut message = Vec::new();
        Pack::Struct(tag, fields).write(&mut message);
        let mut framed = Vec::with_capacity(message.len() + 4);
        for chunk in message.chunks(0xffff) {
            framed.extend((chunk.len() as u16).to_be_bytes());
            framed.extend(chunk);
        }
        framed.extend([0, 0]);
        Ok(self.stream.get_mut().write_all(&framed)?)
    }

    fn receive(&mut self) -> std::result::Result<(u8, Pack), Broken> {
        let mut message = Vec::new();
        loop {
            let mut size = [0; 2];
            self.stream.read_exact(&mut size)?;
            let size = u16::from_be_bytes(size) as usize;
            if size == 0 {
                // An empty message keeps an idle connection open.
                if message.is_empty() {
                    continue;
                }
                break;
            }
            let start = message.len();
            message.resize(start + size, 0);
            self.stream.read_exact(&mut message[start..])?;
        }
        match Pack::read(&mut message.as_slice())? {
            Pack::Struct(FAILURE, fields) => {
                let part = |name: &str| fields.first().and_then(|fields| fields.get(name)).and_then(Pack::as_str).unwrap_or("").to_string();
                Err(Broken::Failure(format!("{}: {}", part("code"), part("message"))))
            }
            Pack::Struct(tag, mut fields) => Ok((tag, if fields.is_empty() { Pack::Null } else { fields.remove(0) })),
            other => Err(Broken::Lost(format!("not a Bolt message: {other:?}"))),
        }
    }

    /// Sends a message whose answer is a single success.
    fn ask(&mut self, tag: u8, fields: Vec<Pack>) -> std::result::Result<Pack, Broken> {
        self.send(tag, fields)?;
        match self.receive()? {
            (SUCCESS, details) => Ok(details),
            (other, _) => Err(Broken::Lost(format!("unexpected answer {other:#x}"))),
        }
    }

    fn extra(&self) -> Pack {
        // The server stops a statement at the timeout too; a closed connection alone would leave it running.
        let mut extra = vec![("tx_timeout".to_string(), Pack::Int(self.timeout.as_millis() as i64))];
        extra.extend(self.database.iter().map(|name| ("db".to_string(), Pack::text(name))));
        Pack::Map(extra)
    }

    /// Runs one statement, in the open transaction if there is one.
    fn run(&mut self, statement: &str, inside: bool) -> std::result::Result<Answer, Broken> {
        let started = Instant::now();
        let extra = if inside { Pack::Map(vec![]) } else { self.extra() };
        self.send(RUN, vec![Pack::text(statement), Pack::Map(vec![]), extra])?;
        self.send(PULL, vec![Pack::Map(vec![("n".to_string(), Pack::Int(-1))])])?;
        let details = match self.receive() {
            Ok((_, details)) => details,
            Err(Broken::Failure(message)) => {
                // The PULL is ignored; the failure is acknowledged with a RESET, which also ends a transaction.
                self.receive().ok();
                self.reset()?;
                return Err(Broken::Failure(message));
            }
            Err(other) => return Err(other),
        };
        let columns: Vec<String> = match details.get("fields") {
            Some(Pack::List(names)) => names.iter().filter_map(|name| name.as_str().map(String::from)).collect(),
            _ => vec![],
        };
        let mut rows = Vec::new();
        loop {
            // Rows may keep coming for much longer than any one of them takes.
            if rows.len() > MOST_ROWS || started.elapsed() > self.timeout {
                return Err(Broken::Timeout);
            }
            match self.receive() {
                Ok((RECORD, Pack::List(values))) => rows.push(values.iter().map(Pack::value).collect()),
                Ok((SUCCESS, summary)) => return Ok((columns, rows, summary)),
                Ok((IGNORED, _)) => return Err(Broken::Lost("the server ignored a request".to_string())),
                Ok((other, _)) => return Err(Broken::Lost(format!("unexpected message {other:#x}"))),
                Err(Broken::Failure(message)) => {
                    self.reset()?;
                    return Err(Broken::Failure(message));
                }
                Err(other) => return Err(other),
            }
        }
    }

    fn reset(&mut self) -> std::result::Result<(), Broken> {
        self.ask(RESET, vec![]).map(|_| ())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.send(GOODBYE, vec![]).ok();
    }
}

/// A Bolt server as an engine, with a second session to look at transactions from outside.
pub struct Bolt {
    address: String,
    user: String,
    password: String,
    database: Option<String>,
    timeout: Duration,
    sessions: [Option<Session>; 2],
    restarts: usize,
}

impl Bolt {
    pub fn new(url: &str, user: &str, password: &str, database: Option<String>, timeout: Duration) -> Result<Bolt> {
        let address = match url.split_once("://") {
            Some(("bolt" | "neo4j", address)) => address.trim_end_matches('/'),
            Some((scheme, _)) => bail!("a Bolt url starts with bolt://, not {scheme}://"),
            None => url,
        };
        let address = if address.contains(':') { address.to_string() } else { format!("{address}:7687") };
        Ok(Bolt { address, user: user.to_string(), password: password.to_string(), database, timeout, sessions: [None, None], restarts: 0 })
    }

    fn session(&mut self, index: usize) -> Result<&mut Session> {
        if self.sessions[index].is_none() {
            // Right after a crash the server may still be starting.
            let mut attempt = 0;
            let session = loop {
                match Session::open(&self.address, &self.user, &self.password, self.database.clone(), self.timeout) {
                    Ok(session) => break session,
                    Err(error) if attempt >= 10 || self.restarts == 0 => return Err(error),
                    Err(_) => std::thread::sleep(Duration::from_millis(500)),
                }
                attempt += 1;
            };
            self.sessions[index] = Some(session);
        }
        Ok(self.sessions[index].as_mut().expect("just opened"))
    }

    fn memgraph(&mut self) -> Result<bool> {
        Ok(self.session(0)?.server.contains("Memgraph"))
    }

    /// Turns a broken exchange into an outcome, leaving a session that can be used.
    fn broken(&mut self, index: usize, broken: Broken) -> Outcome {
        match broken {
            // Neo4j and Memgraph say this in their own ways when a statement runs into the transaction's timeout.
            Broken::Failure(message) if message.contains("TransactionTimedOut") || message.contains("transaction timeout") => Outcome::Timeout,
            Broken::Failure(message) => Outcome::Error(message),
            Broken::Timeout => {
                self.sessions[index] = None;
                self.restarts += 1;
                Outcome::Timeout
            }
            Broken::Lost(message) => {
                self.sessions[index] = None;
                self.restarts += 1;
                // Servers do not hang up in the middle of a query, unless they die of it.
                Outcome::Crash(format!("the server closed the connection: {message}"))
            }
        }
    }

    fn run(&mut self, index: usize, statement: &str, inside: bool) -> Result<Outcome> {
        for attempt in 0.. {
            let answer = self.session(index)?.run(statement, inside);
            return Ok(match answer {
                Ok((columns, rows, _)) => Outcome::Rows { columns, rows },
                // Another worker's transaction holds the locks: the server says to try again.
                Err(Broken::Failure(message)) if transient(&message) && !inside && attempt < 5 => {
                    std::thread::sleep(Duration::from_millis(50 << attempt));
                    continue;
                }
                Err(broken) => self.broken(index, broken),
            });
        }
        unreachable!()
    }

    fn trial(&mut self, steps: &[String], reads: &[String], outside: &[String]) -> Result<Trial> {
        let session = self.session(0)?;
        let extra = session.extra();
        let mut trial = Trial { steps: vec![], inside: vec![], outside: vec![] };
        if let Err(broken) = session.ask(BEGIN, vec![extra]) {
            let outcome = self.broken(0, broken);
            self.sessions[0] = None;
            trial.steps.push(outcome);
            return Ok(trial);
        }
        for (index, statement) in steps.iter().chain(reads).enumerate() {
            let outcome = self.run(0, statement, true)?;
            let failed = !matches!(outcome, Outcome::Rows { .. } | Outcome::Done);
            if index < steps.len() { &mut trial.steps } else { &mut trial.inside }.push(outcome);
            // A failure ends the transaction.
            if failed {
                return Ok(trial);
            }
        }
        for statement in outside {
            trial.outside.push(self.run(1, statement, false)?);
        }
        if let Err(broken) = self.session(0)?.ask(ROLLBACK, vec![]) {
            self.broken(0, broken);
            self.sessions[0] = None;
        }
        Ok(trial)
    }
}

fn transient(message: &str) -> bool {
    message.starts_with("Neo.TransientError") || message.starts_with("Memgraph.TransientError")
}

/// Memgraph's indexes: one per label and property, a composite one, edge indexes, and unique ids.
fn memgraph_indexes(schema: &Schema) -> (Vec<String>, Vec<String>) {
    let mut targets = Vec::new();
    let mut create = Vec::new();
    let mut drop = Vec::new();
    for node in &schema.nodes {
        create.push(format!("CREATE CONSTRAINT ON (n:{}) ASSERT n.id IS UNIQUE", node.label));
        drop.push(format!("DROP CONSTRAINT ON (n:{}) ASSERT n.id IS UNIQUE", node.label));
        targets.push(format!("INDEX ON :{}", node.label));
        targets.extend(node.props.iter().map(|prop| format!("INDEX ON :{}({})", node.label, prop.name)));
        if let [first, second, ..] = node.props.as_slice() {
            targets.push(format!("INDEX ON :{}({}, {})", node.label, first.name, second.name));
        }
    }
    for edge in schema.edges.iter().filter(|edge| !edge.undirected) {
        targets.push(format!("EDGE INDEX ON :{}", edge.label));
        targets.extend(edge.props.iter().map(|prop| format!("EDGE INDEX ON :{}({})", edge.label, prop.name)));
    }
    create.extend(targets.iter().map(|target| format!("CREATE {target}")));
    drop.extend(targets.iter().map(|target| format!("DROP {target}")));
    (create, drop)
}

/// Memgraph's EXPLAIN: one row per operator, `* Name (details)`, a branch's operators after `|\` and behind bars.
fn memgraph_plan(rows: &[Vec<Val>]) -> Option<Plan> {
    let mut plan: Option<Plan> = None;
    // Printed from the root down, so built from the last line up.
    for row in rows.iter().rev() {
        let Some(Val::Str(line)) = row.first() else { return None };
        let depth = line.chars().take_while(|c| *c == '|' || *c == ' ').filter(|c| *c == '|').count();
        let name = line.trim_start_matches(['|', ' ', '*', '\\']).split([' ', '(', '{']).next().unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let operator = format!("{}{name}", "|".repeat(depth));
        plan = Some(Plan { operator, children: plan.into_iter().collect() });
    }
    plan
}

/// Neo4j's plan, in the summary of an EXPLAIN.
fn neo4j_plan(plan: &Pack) -> Option<Plan> {
    let operator = plan.get("operatorType")?.as_str()?;
    let children = match plan.get("children") {
        Some(Pack::List(children)) => children.iter().filter_map(neo4j_plan).collect(),
        _ => vec![],
    };
    Some(Plan { operator: operator.split('@').next().unwrap_or(operator).trim().to_string(), children })
}

impl Engine for Bolt {
    fn setup(&mut self, schema: &Schema, _undirected: &Schema, profile: &Profile, load: bool) -> Result<()> {
        let memgraph = self.memgraph()?;
        if !load {
            return Ok(());
        }
        // Indexes a stopped run left behind would hide the difference the index oracle looks for.
        if memgraph {
            for statement in memgraph_indexes(schema).1 {
                self.run(0, &statement, false)?;
            }
        } else if let Outcome::Rows { rows, .. } =
            self.run(0, "SHOW INDEXES YIELD name, owningConstraint WHERE name STARTS WITH 'graphfuzz_' RETURN name, owningConstraint", false)?
        {
            for row in rows {
                if let Some(Val::Str(name)) = row.first() {
                    let kind = if matches!(row.get(1), Some(Val::Str(_))) { "CONSTRAINT" } else { "INDEX" };
                    self.run(0, &format!("DROP {kind} `{name}` IF EXISTS"), false)?;
                }
            }
        }
        for statement in cypher_load(schema, profile) {
            match self.run(0, &statement, false)? {
                Outcome::Rows { .. } | Outcome::Done => {}
                other => bail!("loading the fixture over Bolt failed: {other:?}\n{statement}"),
            }
        }
        Ok(())
    }

    fn read(&mut self, query: &str) -> Result<Outcome> {
        self.run(0, query, false)
    }

    fn transactional(&self) -> bool {
        true
    }

    fn rolled_back(&mut self, steps: &[String], reads: &[String], outside: &[String]) -> Result<Trial> {
        for attempt in 0.. {
            let trial = self.trial(steps, reads, outside)?;
            let retry = trial.steps.iter().chain(&trial.inside).any(|outcome| matches!(outcome, Outcome::Error(message) if transient(message)));
            if !retry || attempt >= 5 {
                return Ok(trial);
            }
            std::thread::sleep(Duration::from_millis(50 << attempt));
        }
        unreachable!()
    }

    fn sandboxed(&mut self, statement: &str) -> Result<Outcome> {
        Ok(self.rolled_back(&[statement.to_string()], &[], &[])?.steps.into_iter().next().unwrap_or(Outcome::Done))
    }

    fn execute(&mut self, statement: &str) -> Result<Outcome> {
        self.run(0, statement, false)
    }

    fn plan(&mut self, query: &str) -> Result<Option<Plan>> {
        let memgraph = self.memgraph()?;
        match self.session(0)?.run(&format!("EXPLAIN {query}"), false) {
            Ok((_, rows, _)) if memgraph => Ok(memgraph_plan(&rows)),
            Ok((_, _, summary)) => Ok(summary.get("plan").and_then(neo4j_plan)),
            Err(broken) => {
                self.broken(0, broken);
                Ok(None)
            }
        }
    }

    fn indexes(&self, schema: &Schema) -> (Vec<String>, Vec<String>) {
        let memgraph = self.sessions[0].as_ref().is_some_and(|session| session.server.contains("Memgraph"));
        if memgraph { memgraph_indexes(schema) } else { neo4j_indexes(schema) }
    }

    fn restarts(&self) -> usize {
        self.restarts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packstream_reads_what_it_writes() {
        let values = vec![
            Pack::Null,
            Pack::Bool(true),
            Pack::Float(-0.0),
            Pack::Str("ü".repeat(200)),
            Pack::Bytes(vec![1, 2, 3]),
            Pack::Map(vec![("a".to_string(), Pack::List(vec![Pack::Int(1); 20]))]),
            Pack::Struct(b'D', vec![Pack::Int(19_000)]),
        ];
        let integers = [0, 127, 128, -16, -17, -128, -129, 32_767, 32_768, -2_147_483_649, i64::MIN, i64::MAX].map(Pack::Int);
        for value in values.into_iter().chain(integers) {
            let mut bytes = Vec::new();
            value.write(&mut bytes);
            let mut rest = bytes.as_slice();
            assert_eq!(Pack::read(&mut rest).unwrap(), value);
            assert!(rest.is_empty(), "{value:?} left {rest:?}");
        }
    }

    #[test]
    fn bolt_values_match_the_shared_form() {
        assert_eq!(Pack::Struct(b'D', vec![Pack::Int(18_262)]).value(), Val::Str("2020-01-01".to_string()));
        assert_eq!(Pack::Struct(b'I', vec![Pack::Int(0), Pack::Int(0), Pack::Int(3600)]).value(), Val::Str("1970-01-01T00:00:00".to_string()));
        let relationship = |name: &str| Pack::Struct(b'r', vec![Pack::Int(1), Pack::text(name), Pack::Map(vec![])]);
        let path = Pack::Struct(
            b'P',
            vec![Pack::List(vec![]), Pack::List(vec![relationship("A"), relationship("B")]), Pack::List([2, 1, -1, 0].map(Pack::Int).to_vec())],
        );
        assert_eq!(path.value(), Val::path(vec![Val::relationship("B", vec![]), Val::relationship("A", vec![])]));
    }
}
