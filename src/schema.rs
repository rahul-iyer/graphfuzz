//! The graph the generator writes queries for, from the `schema:` section of config.yml, and the fixture
//! data every engine loads. Fixture statements are ASTs, so each engine's dialect profile spells them.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::ast::*;
use crate::rng::Rng;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ty {
    Int,
    Float,
    Str,
    Bool,
    Date,
    LocalDateTime,
    ZonedDateTime,
    Decimal,
}

impl Ty {
    pub fn parse(text: &str) -> Result<Ty> {
        Ok(match text.trim().to_uppercase().as_str() {
            "INT64" | "INT" | "INTEGER" => Ty::Int,
            "FLOAT64" | "FLOAT" | "DOUBLE" => Ty::Float,
            "STRING" => Ty::Str,
            "BOOL" | "BOOLEAN" => Ty::Bool,
            "DATE" => Ty::Date,
            "LOCAL DATETIME" | "TIMESTAMP" => Ty::LocalDateTime,
            "ZONED DATETIME" => Ty::ZonedDateTime,
            "DECIMAL" => Ty::Decimal,
            other => bail!("unknown property type '{other}' (INT64, FLOAT64, STRING, BOOL, DATE, LOCAL DATETIME, ZONED DATETIME, DECIMAL)"),
        })
    }

    /// The type in a GQL graph type.
    pub fn gql_name(self) -> &'static str {
        match self {
            Ty::Int => "INT64",
            Ty::Float => "FLOAT64",
            Ty::Str => "STRING",
            Ty::Bool => "BOOL",
            Ty::Date => "DATE",
            Ty::LocalDateTime => "LOCAL DATETIME",
            Ty::ZonedDateTime => "ZONED DATETIME",
            Ty::Decimal => "DECIMAL(18,3)",
        }
    }

    pub fn temporal(self) -> bool {
        matches!(self, Ty::Date | Ty::LocalDateTime | Ty::ZonedDateTime)
    }

    /// A value at the edge of the type, where engines' arithmetic, encodings and calendars break. `extreme`
    /// adds those whose sums overflow, and NaN and the infinities.
    pub fn boundary(self, rng: &mut Rng, extreme: bool) -> Lit {
        let text = |rng: &mut Rng, values: &[&str]| rng.pick(values).to_string();
        match self {
            Ty::Int => {
                let mut values = vec![0, -1, 1, 255, 2_147_483_647, -2_147_483_648, 4_294_967_296];
                if extreme {
                    values.extend([i64::MAX, i64::MIN, i64::MAX - 1, 9_007_199_254_740_993]);
                }
                Lit::Int(*rng.pick(&values))
            }
            Ty::Float => {
                let mut values = vec![0.0, -0.0, 0.1, -1.5, 1e-7, 123456789.125];
                if extreme {
                    values.extend([f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1.7e308, 5e-324]);
                }
                Lit::Float(*rng.pick(&values))
            }
            // Quotes and backslashes for escaping; one word composed and decomposed; two UTF-16 units; a case
            // pair; text that looks like NULL, a number, or a wildcard.
            Ty::Str => Lit::Str(text(
                rng,
                &["", " ", "it's", "a\\b", "\"", "caf\u{e9}", "cafe\u{301}", "\u{1F600}", "ada", "ADA", "NULL", "42", "%_", "a;b--c", "\u{65E5}\u{672C}"],
            )),
            Ty::Bool => Lit::Bool(rng.chance(0.5)),
            Ty::Date => Lit::Date(text(rng, &["2020-02-29", "1970-01-01", "1969-12-31", "0001-01-01", "9999-12-31", "2000-02-29", "1900-02-28"])),
            // 02:30 does not exist on 2021-03-28 in Europe, nor on 2021-03-14 in the United States.
            Ty::LocalDateTime => Lit::LocalDateTime(text(
                rng,
                &["2021-03-28T02:30:00", "2021-03-14T02:30:00", "1970-01-01T00:00:00", "1969-12-31T23:59:59", "2020-02-29T23:59:59", "2016-12-31T23:59:59"],
            )),
            Ty::ZonedDateTime => Lit::ZonedDateTime(text(
                rng,
                &["2021-03-28T01:30:00Z", "1970-01-01T00:00:00Z", "1969-12-31T23:59:59Z", "2020-02-29T23:59:59Z", "2021-10-31T01:30:00Z"],
            )),
            Ty::Decimal => Lit::Decimal(text(rng, &["0.000", "0.001", "-0.001", "-999.999", "123456789.125", "1.100"])),
        }
    }

    /// A random value of the type, as a literal.
    pub fn random(self, rng: &mut Rng) -> Lit {
        let date = |rng: &mut Rng| {
            let day = time::Date::from_calendar_date(2020, time::Month::January, 1).unwrap() + time::Duration::days(rng.range(0, 1500));
            format!("{:04}-{:02}-{:02}", day.year(), day.month() as u8, day.day())
        };
        let clock = |rng: &mut Rng| format!("{:02}:{:02}:{:02}", rng.range(0, 23), rng.range(0, 59), rng.range(0, 59));
        match self {
            Ty::Int => Lit::Int(rng.range(1, 60)),
            Ty::Float => Lit::Float(rng.range(0, 400) as f64 / 8.0),
            Ty::Str => Lit::Str(format!("v{}", rng.range(0, 5))),
            Ty::Bool => Lit::Bool(rng.chance(0.5)),
            Ty::Date => Lit::Date(date(rng)),
            Ty::LocalDateTime => Lit::LocalDateTime(format!("{}T{}", date(rng), clock(rng))),
            // Neo4j compares zoned datetimes by offset as well as instant, so every value is in UTC.
            Ty::ZonedDateTime => Lit::ZonedDateTime(format!("{}T{}Z", date(rng), clock(rng))),
            Ty::Decimal => Lit::Decimal(format!("{}.{:03}", rng.range(0, 999), rng.range(0, 999))),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Prop {
    pub name: &'static str,
    pub ty: Ty,
    pub required: bool,
}

#[derive(Clone, Debug)]
pub struct NodeType {
    /// The label only nodes of this type have, which also names the type.
    pub label: &'static str,
    /// Further labels its nodes have, which other types may share.
    pub extra: Vec<&'static str>,
    pub props: Vec<Prop>,
    pub count: i64,
}

#[derive(Clone, Debug)]
pub struct EdgeType {
    pub label: &'static str,
    pub source: &'static str,
    pub target: &'static str,
    pub undirected: bool,
    pub props: Vec<Prop>,
    /// How many edges of this type the fixture has.
    pub count: i64,
}

#[derive(Clone, Debug)]
pub struct Schema {
    pub nodes: Vec<NodeType>,
    pub edges: Vec<EdgeType>,
    /// The values the fixture holds, by element label and property, so generated filters compare with data
    /// that exists; empty until `with_values`.
    pub values: BTreeMap<(&'static str, &'static str), Vec<Lit>>,
    /// The data every engine loads; empty until `with_values`.
    pub data: Fixture,
    /// The fixture as a graph, for the ground-truth oracle; None until `with_values`.
    pub graph: Option<crate::truth::Graph>,
    /// Topologies and values chosen to break planners, for this seed.
    pub traits: Traits,
}

/// The `schema:` section of config.yml. A property type is written as `INT64` or `INT64 NOT NULL`.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct SchemaConfig {
    #[serde(default)]
    pub nodes: BTreeMap<String, NodeConfig>,
    #[serde(default)]
    pub edges: BTreeMap<String, EdgeConfig>,
    /// Adds random node types, edge types, and properties to the declared ones, and draws every type's count
    /// and density, all from the seed; see `randomized`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub random: Option<RandomSchema>,
    /// Gives each seed some shapes and values that break planners; see `Adversarial`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adversarial: Option<Adversarial>,
    /// What the seed drew from `adversarial`.
    #[serde(skip)]
    pub traits: Traits,
}

/// The shapes a seed's graph can be given. Each edge type of a seed that has some takes one of them.
pub const MOTIFS: &[&str] = &["cycle", "clique", "self_loop", "parallel", "hub", "isolated", "empty_type", "multi_label", "all_null"];

/// How often a seed's graph gets shapes and values that break planners and executors. Each seed draws its own
/// few, so one noisy value (NaN, say) does not colour every run.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct Adversarial {
    /// The shapes to draw from: cycles, cliques, self-loops, parallel edges, hubs, isolated nodes, node types
    /// with no nodes, nodes with several labels, and properties that are always NULL.
    pub motifs: Vec<String>,
    /// The chance that a seed has each shape.
    pub share: f64,
    /// The chance that a property holds boundary values: the extremes of its type, zeros of both signs, empty,
    /// quoted and non-ASCII strings, leap days and hours that daylight saving skips.
    pub boundary: f64,
    /// The chance that a seed's FLOAT64 boundary values include NaN and the infinities, and its INT64 ones the
    /// largest and smallest integers, whose sums overflow.
    pub extreme: f64,
}

impl Default for Adversarial {
    fn default() -> Self {
        Adversarial { motifs: MOTIFS.iter().map(|name| name.to_string()).collect(), share: 0.35, boundary: 0.15, extreme: 0.25 }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Traits {
    pub motifs: Vec<String>,
    /// The properties that hold boundary values.
    pub boundary: Vec<String>,
    /// The properties no element has.
    pub all_null: Vec<String>,
    pub extreme: bool,
}

impl Traits {
    fn has(&self, motif: &str) -> bool {
        self.motifs.iter().any(|name| name == motif)
    }

    /// For the report and the log.
    pub fn describe(&self) -> String {
        let list = |names: &[String]| if names.is_empty() { "none".to_string() } else { names.join(", ") };
        format!(
            "shapes {}; boundary values in {}{}; always NULL {}",
            list(&self.motifs),
            list(&self.boundary),
            if self.extreme { " (with NaN, infinities and 64-bit extremes)" } else { "" },
            list(&self.all_null)
        )
    }
}

/// Ranges, inclusive, that a random schema is drawn from.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct RandomSchema {
    /// Node types added to the declared ones.
    pub node_types: [usize; 2],
    /// Edge types added to the declared ones; at least one goes from a node type to itself.
    pub edge_types: [usize; 2],
    /// Properties added to each node and edge type.
    pub properties: [usize; 2],
    /// Nodes of each type.
    pub nodes: [i64; 2],
    /// Edges of each type per node of its source type.
    pub degree: [i64; 2],
}

impl Default for RandomSchema {
    fn default() -> Self {
        RandomSchema { node_types: [1, 3], edge_types: [2, 5], properties: [0, 3], nodes: [3, 15], degree: [1, 3] }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// How many nodes of this type the fixture has; their ids are 1 to count.
    #[serde(default = "node_count")]
    pub count: i64,
    /// Labels its nodes have besides the type's name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    pub properties: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct EdgeConfig {
    pub from: String,
    pub to: String,
    /// An undirected edge type; only DuckGQL's GQL-only exploration uses it, as Cypher has none.
    #[serde(default)]
    pub undirected: bool,
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
    /// How many edges of this type the fixture has; by default twice its source type's count, at most 20.
    #[serde(default)]
    pub count: Option<i64>,
}

fn node_count() -> i64 {
    6
}

pub fn leak(text: &str) -> &'static str {
    // The schema lives for the whole run, and the generator keeps its names as &'static str.
    Box::leak(text.to_string().into_boxed_str())
}

fn properties(properties: &BTreeMap<String, String>, node: bool) -> Result<Vec<Prop>> {
    let mut result = Vec::new();
    // `id` first, so digests list it first.
    let mut names: Vec<&String> = properties.keys().collect();
    names.sort_by_key(|name| (name.as_str() != "id", name.to_string()));
    for name in names {
        let text = &properties[name];
        let upper = text.to_uppercase();
        let required = upper.trim_end().ends_with("NOT NULL");
        let ty = Ty::parse(upper.trim_end().trim_end_matches("NOT NULL"))?;
        if node && name == "id" && (ty != Ty::Int || !required) {
            bail!("node property id must be INT64 NOT NULL: fixture nodes are found by it");
        }
        result.push(Prop { name: leak(name), ty, required });
    }
    if node && !properties.contains_key("id") {
        bail!("every node type needs an id INT64 NOT NULL property");
    }
    Ok(result)
}

impl SchemaConfig {
    /// A social graph with every property type.
    pub fn social() -> SchemaConfig {
        serde_yaml::from_str(
            "
nodes:
  Person:
    count: 12
    properties: {id: INT64 NOT NULL, name: STRING, age: INT64, score: FLOAT64, active: BOOL, born: DATE, joined: LOCAL DATETIME, seen: ZONED DATETIME, balance: DECIMAL}
  City:
    count: 5
    properties: {id: INT64 NOT NULL, name: STRING, population: INT64, established: DATE}
  Company:
    count: 4
    properties: {id: INT64 NOT NULL, name: STRING, founded: INT64, revenue: DECIMAL}
edges:
  KNOWS: {from: Person, to: Person, properties: {since: INT64, weight: FLOAT64, met: DATE}}
  LIVES_IN: {from: Person, to: City, properties: {since: INT64}}
  WORKS_AT: {from: Person, to: Company, properties: {since: INT64, role: STRING, started: LOCAL DATETIME}}
  LOCATED_IN: {from: Company, to: City}
  NEAR: {from: City, to: City, undirected: true, properties: {km: INT64}}
",
        )
        .expect("the default schema")
    }

    /// The schema; `undirected` keeps undirected edge types, which only DuckGQL's exploration graph holds.
    pub fn build(&self, undirected: bool) -> Result<Schema> {
        let mut nodes = Vec::new();
        for (label, node) in &self.nodes {
            nodes.push(NodeType {
                label: leak(label),
                extra: node.labels.iter().map(|label| leak(label)).collect(),
                props: properties(&node.properties, true)?,
                count: node.count.max(0),
            });
        }
        let mut edges = Vec::new();
        for (label, edge) in &self.edges {
            if edge.undirected && !undirected {
                continue;
            }
            for endpoint in [&edge.from, &edge.to] {
                if !self.nodes.contains_key(endpoint) {
                    bail!("edge type {label} names node type {endpoint}, which the schema does not declare");
                }
            }
            let source_count = self.nodes[&edge.from].count.max(0);
            edges.push(EdgeType {
                label: leak(label),
                source: leak(&edge.from),
                target: leak(&edge.to),
                undirected: edge.undirected,
                props: properties(&edge.properties, false)?,
                count: if source_count == 0 || self.nodes[&edge.to].count <= 0 { 0 } else { edge.count.unwrap_or((source_count * 2).min(20)).max(0) },
            });
        }
        // One name, one type: DuckGQL keeps a property name to one type across the graph, and a query reading a
        // property of an unlabeled element must mean one type.
        let mut types: BTreeMap<&str, Ty> = BTreeMap::new();
        for prop in nodes.iter().flat_map(|node| node.props.iter()).chain(edges.iter().flat_map(|edge| edge.props.iter())) {
            if let Some(ty) = types.insert(prop.name, prop.ty)
                && ty != prop.ty
            {
                bail!("property {} has two types, {} and {}; give each name one type", prop.name, ty.gql_name(), prop.ty.gql_name());
            }
        }
        Ok(Schema { nodes, edges, values: BTreeMap::new(), data: Fixture::default(), graph: None, traits: self.traits.clone() })
    }

    /// The declared schema with random node types, edge types, and properties added, and every type's count and
    /// density drawn, all from the seed; the same seed gives the same schema. Without `random`, the schema itself.
    pub fn randomized(&self, seed: u64) -> SchemaConfig {
        let mut result = self.with_random_types(seed);
        result.draw_traits(seed);
        result
    }

    /// Draws what this seed's graph gets from `adversarial`: which shapes, and which properties are ugly.
    fn draw_traits(&mut self, seed: u64) {
        let Some(adversarial) = self.adversarial.take() else { return };
        let mut rng = Rng::new(seed ^ 0xadde_2a51_0000_0003);
        let mut traits = Traits { extreme: rng.chance(adversarial.extreme), ..Traits::default() };
        // Every motif is drawn whether or not it is configured, so removing one does not change the others.
        for motif in MOTIFS {
            if rng.chance(adversarial.share) && adversarial.motifs.iter().any(|name| name == motif) {
                traits.motifs.push(motif.to_string());
            }
        }
        let names: std::collections::BTreeSet<String> = (self.nodes.values().flat_map(|node| node.properties.keys()))
            .chain(self.edges.values().flat_map(|edge| edge.properties.keys()))
            .filter(|name| name.as_str() != "id")
            .cloned()
            .collect();
        let names: Vec<String> = names.into_iter().collect();
        traits.boundary = names.iter().filter(|_| rng.chance(adversarial.boundary)).cloned().collect();
        if traits.has("all_null") && !names.is_empty() {
            let name = rng.pick(&names).clone();
            let required = self
                .nodes
                .values()
                .map(|node| &node.properties)
                .any(|properties| properties.get(&name).is_some_and(|ty| ty.to_uppercase().trim_end().ends_with("NOT NULL")));
            if !required {
                traits.all_null.push(name);
            }
        }
        if traits.has("multi_label") {
            // Shared by some types, so a label matches nodes of several types and a node several labels.
            for node in self.nodes.values_mut() {
                for label in ["Tagged", "Verified"] {
                    if rng.chance(0.4) && !node.labels.iter().any(|own| own == label) {
                        node.labels.push(label.to_string());
                    }
                }
            }
        }
        if traits.has("empty_type") {
            // A type of its own, so no other shape loses its nodes.
            let mut node = NodeConfig { count: 0, labels: vec![], properties: BTreeMap::from([("id".to_string(), "INT64 NOT NULL".to_string())]) };
            if let Some(name) = names.first() {
                let ty =
                    self.nodes.values().map(|node| &node.properties).chain(self.edges.values().map(|edge| &edge.properties)).find_map(|props| props.get(name));
                node.properties.insert(name.clone(), ty.unwrap().to_uppercase().replace("NOT NULL", "").trim().to_string());
            }
            let labels: Vec<String> = self.nodes.keys().cloned().collect();
            let from = rng.pick(&labels).clone();
            self.nodes.insert("Ghost".to_string(), node);
            self.edges
                .insert("HAUNTS".to_string(), EdgeConfig { from, to: "Ghost".to_string(), undirected: false, properties: BTreeMap::new(), count: Some(0) });
        }
        self.traits = traits;
    }

    fn with_random_types(&self, seed: u64) -> SchemaConfig {
        let Some(random) = &self.random else { return self.clone() };
        let mut rng = Rng::new(seed ^ 0x5c4e_3a00_0000_0002);
        let draw = |range: [i64; 2], rng: &mut Rng| rng.range(range[0].min(range[1]), range[0].max(range[1]));
        let mut result = SchemaConfig { random: None, ..self.clone() };
        // Every property name keeps one type: the declared ones as declared, new ones drawn once.
        let mut types: BTreeMap<String, String> = BTreeMap::new();
        for properties in result.nodes.values().map(|node| &node.properties).chain(result.edges.values().map(|edge| &edge.properties)) {
            for (name, ty) in properties {
                types.entry(name.clone()).or_insert_with(|| ty.to_uppercase().trim_end_matches("NOT NULL").trim().to_string());
            }
        }
        const TYPES: [&str; 8] = ["INT64", "FLOAT64", "STRING", "BOOL", "DATE", "LOCAL DATETIME", "ZONED DATETIME", "DECIMAL"];
        for name in ["rank", "level", "rating", "price", "amount", "title", "code", "flag", "created", "updated", "tier", "region"] {
            types.entry(name.to_string()).or_insert_with(|| rng.pick(&TYPES).to_string());
        }
        let names: Vec<String> = types.keys().filter(|name| name.as_str() != "id").cloned().collect();
        let add_properties = |properties: &mut BTreeMap<String, String>, rng: &mut Rng| {
            let extra = draw([random.properties[0] as i64, random.properties[1] as i64], rng);
            for _ in 0..extra {
                let name = rng.pick(&names).clone();
                let ty = types[&name].clone();
                properties.entry(name).or_insert(ty);
            }
        };
        let node_names = ["Account", "Item", "Device", "Post", "Forum", "Movie", "Topic", "Team", "Venue", "Region"];
        let added = draw([random.node_types[0] as i64, random.node_types[1] as i64], &mut rng);
        let fresh: Vec<&str> = node_names.iter().copied().filter(|name| !result.nodes.contains_key(*name)).take(added as usize).collect();
        for name in fresh {
            let mut properties = BTreeMap::from([("id".to_string(), "INT64 NOT NULL".to_string())]);
            add_properties(&mut properties, &mut rng);
            result.nodes.insert(name.to_string(), NodeConfig { count: 1, labels: vec![], properties });
        }
        for node in result.nodes.values_mut() {
            node.count = draw(random.nodes, &mut rng).max(1);
            add_properties(&mut node.properties, &mut rng);
        }
        let labels: Vec<String> = result.nodes.keys().cloned().collect();
        let edge_names = ["OWNS", "LIKES", "FOLLOWS", "BOUGHT", "TAGGED", "MEMBER_OF", "LINKS", "REPLIES_TO", "USES", "HOSTS"];
        let added = draw([random.edge_types[0] as i64, random.edge_types[1] as i64], &mut rng);
        let fresh: Vec<&str> = edge_names.iter().copied().filter(|name| !result.edges.contains_key(*name)).take(added as usize).collect();
        for (index, name) in fresh.into_iter().enumerate() {
            let from = rng.pick(&labels).clone();
            // The first is a self-loop type, so quantified paths always have one to repeat over.
            let to = if index == 0 { from.clone() } else { rng.pick(&labels).clone() };
            let mut properties = BTreeMap::new();
            add_properties(&mut properties, &mut rng);
            result.edges.insert(name.to_string(), EdgeConfig { from, to, undirected: false, properties, count: None });
        }
        for edge in result.edges.values_mut() {
            let sources = result.nodes[&edge.from].count;
            edge.count = Some((sources * draw(random.degree, &mut rng)).clamp(1, 60));
            if edge.properties.len() < 3 {
                add_properties(&mut edge.properties, &mut rng);
            }
        }
        result
    }
}

#[derive(Clone, Debug)]
pub struct FixtureNode {
    /// Its type's label; the type may give it more.
    pub label: &'static str,
    pub props: Vec<(&'static str, Lit)>,
}

#[derive(Clone, Debug)]
pub struct FixtureEdge {
    pub label: &'static str,
    pub source: (&'static str, i64),
    pub target: (&'static str, i64),
    pub undirected: bool,
    pub props: Vec<(&'static str, Lit)>,
}

#[derive(Clone, Debug, Default)]
pub struct Fixture {
    pub nodes: Vec<FixtureNode>,
    pub edges: Vec<FixtureEdge>,
}

impl Schema {
    pub fn node(&self, label: &str) -> &NodeType {
        self.nodes.iter().find(|node| node.label == label).expect("unknown node label")
    }

    pub fn edge(&self, label: &str) -> &EdgeType {
        self.edges.iter().find(|edge| edge.label == label).expect("unknown edge label")
    }

    /// The schema with the seed's fixture, whose values generators compare with.
    pub fn with_values(self, seed: u64) -> Schema {
        let fixture = self.fixture(seed);
        self.with_fixture(fixture)
    }

    /// The schema holding this data.
    pub fn with_fixture(mut self, fixture: Fixture) -> Schema {
        let mut values: BTreeMap<(&'static str, &'static str), Vec<Lit>> = BTreeMap::new();
        for (label, props) in fixture.nodes.iter().map(|node| (node.label, &node.props)).chain(fixture.edges.iter().map(|edge| (edge.label, &edge.props))) {
            for (name, value) in props {
                // Always there but not always a value: a filter comparing with NULL keeps nothing.
                values.entry((label, *name)).or_default().push(value.clone());
            }
        }
        self.values = values;
        self.graph = crate::truth::Graph::new(&fixture, &self);
        self.data = fixture;
        self
    }

    /// The type a property name has, which is one type across the schema.
    pub fn property_type(&self, name: &str) -> Option<Ty> {
        (self.nodes.iter().flat_map(|node| node.props.iter()))
            .chain(self.edges.iter().flat_map(|edge| edge.props.iter()))
            .find(|prop| prop.name == name)
            .map(|prop| prop.ty)
    }

    /// Whether the data holds NaN, which engines compare differently.
    pub fn has_nan(&self) -> bool {
        self.values.values().flatten().any(|value| matches!(value, Lit::Float(value) if value.is_nan()))
    }

    /// The configuration that declares this schema, with its counts: what a corpus file keeps.
    pub fn to_config(&self) -> SchemaConfig {
        let properties = |props: &[Prop]| -> BTreeMap<String, String> {
            props
                .iter()
                .map(|prop| {
                    let ty = if prop.ty == Ty::Decimal { "DECIMAL" } else { prop.ty.gql_name() };
                    (prop.name.to_string(), format!("{ty}{}", if prop.required { " NOT NULL" } else { "" }))
                })
                .collect()
        };
        let count = |label: &str| self.data.nodes.iter().filter(|node| node.label == label).count() as i64;
        SchemaConfig {
            nodes: self
                .nodes
                .iter()
                .map(|node| {
                    let labels = node.extra.iter().map(|label| label.to_string()).collect();
                    (node.label.to_string(), NodeConfig { count: count(node.label), labels, properties: properties(&node.props) })
                })
                .collect(),
            edges: self
                .edges
                .iter()
                .map(|edge| {
                    let count = self.data.edges.iter().filter(|other| other.label == edge.label).count() as i64;
                    let config = EdgeConfig {
                        from: edge.source.to_string(),
                        to: edge.target.to_string(),
                        undirected: edge.undirected,
                        properties: properties(&edge.props),
                        count: Some(count),
                    };
                    (edge.label.to_string(), config)
                })
                .collect(),
            random: None,
            adversarial: None,
            traits: Traits::default(),
        }
    }

    /// A short description, one line per type, for the report.
    pub fn describe(&self) -> String {
        let props = |props: &[Prop]| props.iter().map(|prop| format!("{} {}", prop.name, prop.ty.gql_name())).collect::<Vec<_>>().join(", ");
        let labels = |node: &NodeType| std::iter::once(node.label).chain(node.extra.iter().copied()).collect::<Vec<_>>().join("&");
        let mut lines: Vec<String> = self.nodes.iter().map(|node| format!("- ({}) x{}: {}", labels(node), node.count, props(&node.props))).collect();
        lines.extend(self.edges.iter().map(|edge| {
            let arrow = if edge.undirected { "~" } else { "->" };
            format!("- ({})-[{}]{}({}) x{}: {}", edge.source, edge.label, arrow, edge.target, edge.count, props(&edge.props))
        }));
        lines.join("\n")
    }

    /// The property types any node or edge has, so the generator writes values of those types.
    pub fn types(&self) -> Vec<Ty> {
        let mut types: Vec<Ty> = Vec::new();
        for prop in self.nodes.iter().flat_map(|node| node.props.iter()).chain(self.edges.iter().flat_map(|edge| edge.props.iter())) {
            if !types.contains(&prop.ty) {
                types.push(prop.ty);
            }
        }
        types
    }

    /// The GQL statement that declares the graph type.
    pub fn gql_create_graph(&self, name: &str, type_name: impl Fn(Ty) -> &'static str) -> String {
        let mut elements = Vec::new();
        for node in &self.nodes {
            let props: Vec<String> =
                node.props.iter().map(|prop| format!("{} {}{}", prop.name, type_name(prop.ty), if prop.required { " NOT NULL" } else { "" })).collect();
            let labels: Vec<&str> = std::iter::once(node.label).chain(node.extra.iter().copied()).collect();
            elements.push(format!("({} :{} {{{}}})", node.label, labels.join("&"), props.join(", ")));
        }
        for edge in &self.edges {
            let props: Vec<String> = edge.props.iter().map(|prop| format!("{} {}", prop.name, type_name(prop.ty))).collect();
            let filler = if props.is_empty() { format!(":{}", edge.label) } else { format!(":{} {{{}}}", edge.label, props.join(", ")) };
            if edge.undirected {
                elements.push(format!("({})~[{}]~({})", edge.source, filler, edge.target));
            } else {
                elements.push(format!("({})-[{}]->({})", edge.source, filler, edge.target));
            }
        }
        format!("CREATE GRAPH {} {{ {} }}", name, elements.join(", "))
    }

    /// Fixture data, the same for a seed: optional properties are sometimes absent, so queries meet NULLs.
    pub fn fixture(&self, seed: u64) -> Fixture {
        let mut rng = Rng::new(seed ^ 0x5eed_f1c7_0000_0001);
        // Boundary values and shapes draw from their own stream, so a schema without them keeps its data.
        let mut ugly = Rng::new(seed ^ 0xbad_da7a_0000_0004);
        let traits = &self.traits;
        let boundary = |name: &str, ty: Ty, rng: &mut Rng| {
            let chosen = traits.boundary.iter().any(|property| property == name) && rng.chance(0.4);
            chosen.then(|| ty.boundary(rng, traits.extreme))
        };
        let names = ["Ada", "Bob", "Cy", "Dee", "Eve", "Fay", "Gus", "Hal", "Ivy", "Jo", "Kim", "Lu"];
        let mut fixture = Fixture { nodes: Vec::new(), edges: Vec::new() };
        for node in &self.nodes {
            for id in 1..=node.count {
                let mut props = Vec::new();
                for prop in &node.props {
                    if prop.name == "id" {
                        props.push((prop.name, Lit::Int(id)));
                        continue;
                    }
                    if !prop.required && (rng.chance(0.2) || traits.all_null.iter().any(|name| name == prop.name)) {
                        continue;
                    }
                    if let Some(value) = boundary(prop.name, prop.ty, &mut ugly) {
                        props.push((prop.name, value));
                        continue;
                    }
                    let value = match (prop.name, prop.ty) {
                        ("name", Ty::Str) if node.label == "Person" => Lit::Str(names[(id as usize - 1) % names.len()].to_string()),
                        ("name", Ty::Str) => Lit::Str(format!("{}{id}", node.label)),
                        (_, ty) => ty.random(&mut rng),
                    };
                    props.push((prop.name, value));
                }
                fixture.nodes.push(FixtureNode { label: node.label, props });
            }
        }
        let count_of = |label: &str| self.node(label).count;
        for edge in &self.edges {
            let mut pairs = Vec::new();
            if count_of(edge.source) > 0 && count_of(edge.target) > 0 {
                for _ in 0..edge.count {
                    pairs.push((rng.range(1, count_of(edge.source)), rng.range(1, count_of(edge.target))));
                }
                shape(&mut pairs, traits, edge.source == edge.target, count_of(edge.source), count_of(edge.target), &mut ugly);
            }
            for (source, target) in pairs {
                let mut props = Vec::new();
                for prop in &edge.props {
                    if prop.required || !(rng.chance(0.25) || traits.all_null.iter().any(|name| name == prop.name)) {
                        if let Some(value) = boundary(prop.name, prop.ty, &mut ugly) {
                            props.push((prop.name, value));
                            continue;
                        }
                        let value = match prop.ty {
                            Ty::Int => Lit::Int(rng.range(1, 30)),
                            Ty::Float => Lit::Float(rng.range(0, 80) as f64 / 8.0),
                            Ty::Str => Lit::Str(format!("r{}", rng.range(0, 3))),
                            ty => ty.random(&mut rng),
                        };
                        props.push((prop.name, value));
                    }
                }
                fixture.edges.push(FixtureEdge {
                    label: edge.label,
                    source: (edge.source, source),
                    target: (edge.target, target),
                    undirected: edge.undirected,
                    props,
                });
            }
        }
        fixture
    }
}

/// Gives an edge type's endpoints one of the seed's shapes, keeping the rest random.
fn shape(pairs: &mut Vec<(i64, i64)>, traits: &Traits, loops: bool, sources: i64, targets: i64, rng: &mut Rng) {
    let shapes: Vec<&str> = ["cycle", "clique", "self_loop", "parallel", "hub", "isolated"]
        .into_iter()
        .filter(|motif| traits.has(motif) && (loops || !matches!(*motif, "cycle" | "clique" | "self_loop")))
        .collect();
    if shapes.is_empty() || pairs.is_empty() {
        return;
    }
    let mut formed = Vec::new();
    match *rng.pick(&shapes) {
        "cycle" => {
            let length = rng.range(2, 5).min(sources);
            formed.extend((1..=length).map(|node| (node, node % length + 1)));
        }
        "clique" => {
            let size = rng.range(3, 4).min(sources);
            formed.extend((1..=size).flat_map(|from| (1..=size).filter(move |to| *to != from).map(move |to| (from, to))));
        }
        "self_loop" => {
            let node = rng.range(1, sources);
            formed.extend([(node, node); 2].into_iter().take(rng.range(1, 2) as usize));
        }
        "parallel" => {
            let pair = pairs[0];
            formed.extend(vec![pair; rng.range(2, 4) as usize]);
        }
        "hub" => {
            let out = rng.chance(0.5);
            let center = rng.range(1, if out { sources } else { targets });
            for pair in pairs.iter_mut() {
                *(if out { &mut pair.0 } else { &mut pair.1 }) = center;
            }
        }
        _ => {
            // Only the first half of the nodes keep edges, so the rest form components of their own.
            for (source, target) in pairs.iter_mut() {
                *source = (*source + 1) / 2;
                *target = (*target + 1) / 2;
            }
        }
    }
    let kept = pairs.len().saturating_sub(formed.len());
    pairs.truncate(kept);
    pairs.extend(formed);
}

impl Schema {
    fn insert_node(&self, node: &FixtureNode, var: Option<String>, keep: &impl Fn(&Lit) -> bool) -> NodePat {
        let name = |label: &str| LabelExpr::Name(label.to_string());
        let extra = self.nodes.iter().find(|ty| ty.label == node.label).map(|ty| ty.extra.as_slice()).unwrap_or(&[]);
        let label = extra.iter().fold(name(node.label), |label, extra| LabelExpr::And(Box::new(label), Box::new(name(extra))));
        NodePat { var, label: Some(label), props: property_map(&node.props, keep), filter: None }
    }

    /// The statements that load the data, as ASTs; `keep` decides which property values they write.
    pub fn statements(&self, keep: impl Fn(&Lit) -> bool) -> Vec<Query> {
        let insert = |paths: Vec<PathPat>| Query::Linear(Linear { clauses: vec![Clause::Insert(paths)], tail: Tail::None });
        let mut statements: Vec<Query> =
            self.data.nodes.chunks(10).map(|nodes| insert(nodes.iter().map(|node| PathPat::node(self.insert_node(node, None, &keep))).collect())).collect();
        let id = |var: &str, value: i64| Expr::Bin(BinOp::Eq, Box::new(Expr::Prop(var.to_string(), "id".to_string())), Box::new(Expr::Lit(Lit::Int(value))));
        for edge in &self.data.edges {
            let endpoint =
                |var: &str, label: &str| NodePat { var: Some(var.to_string()), label: Some(LabelExpr::Name(label.to_string())), props: vec![], filter: None };
            let bound = |var: &str| NodePat { var: Some(var.to_string()), ..Default::default() };
            statements.push(Query::Linear(Linear {
                clauses: vec![
                    Clause::Match {
                        optional: false,
                        mode: None,
                        paths: vec![PathPat::node(endpoint("a", edge.source.0)), PathPat::node(endpoint("b", edge.target.0))],
                        filter: Some(Expr::Bin(BinOp::And, Box::new(id("a", edge.source.1)), Box::new(id("b", edge.target.1)))),
                    },
                    Clause::Insert(vec![PathPat { var: None, search: None, mode: None, start: bound("a"), hops: vec![(edge.pattern(&keep), bound("b"))] }]),
                ],
                tail: Tail::None,
            }));
        }
        statements
    }

    /// The data as one INSERT, `INSERT (n1:A {id: 1}), (n1)-[:R]->(n1)`, which is quick to run and easy to paste;
    /// without the properties whose value `keep` turns down.
    pub fn one_insert(&self, keep: impl Fn(&Lit) -> bool) -> Option<Query> {
        let var = |key: &(&'static str, i64)| self.data.nodes.iter().position(|node| (node.label, node.id()) == *key).map(|index| format!("n{}", index + 1));
        let mut paths: Vec<PathPat> =
            self.data.nodes.iter().enumerate().map(|(index, node)| PathPat::node(self.insert_node(node, Some(format!("n{}", index + 1)), &keep))).collect();
        for edge in &self.data.edges {
            let bound = |key| var(key).map(|var| NodePat { var: Some(var), ..Default::default() });
            paths.push(PathPat { var: None, search: None, mode: None, start: bound(&edge.source)?, hops: vec![(edge.pattern(&keep), bound(&edge.target)?)] });
        }
        if paths.is_empty() { None } else { Some(Query::Linear(Linear { clauses: vec![Clause::Insert(paths)], tail: Tail::None })) }
    }
}

fn property_map(props: &[(&'static str, Lit)], keep: &impl Fn(&Lit) -> bool) -> Vec<(String, Expr)> {
    props.iter().filter(|(_, value)| keep(value)).map(|(name, value)| (name.to_string(), Expr::Lit(value.clone()))).collect()
}

impl FixtureNode {
    pub fn id(&self) -> i64 {
        self.props
            .iter()
            .find_map(|(name, value)| match (name, value) {
                (&"id", Lit::Int(id)) => Some(*id),
                _ => None,
            })
            .unwrap_or(0)
    }
}

impl FixtureEdge {
    fn pattern(&self, keep: &impl Fn(&Lit) -> bool) -> EdgePat {
        EdgePat {
            var: None,
            label: Some(LabelExpr::Name(self.label.to_string())),
            dir: if self.undirected { Dir::Undirected } else { Dir::Right },
            quant: None,
            props: property_map(&self.props, keep),
            filter: None,
        }
    }
}

/// A fixture as a file keeps it.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct FixtureFile {
    pub nodes: Vec<(String, Vec<(String, Lit)>)>,
    pub edges: Vec<FixtureEdgeFile>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FixtureEdgeFile {
    pub label: String,
    pub from: (String, i64),
    pub to: (String, i64),
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undirected: bool,
    pub props: Vec<(String, Lit)>,
}

impl From<&Fixture> for FixtureFile {
    fn from(fixture: &Fixture) -> FixtureFile {
        let props = |props: &[(&'static str, Lit)]| props.iter().map(|(name, value)| (name.to_string(), value.clone())).collect();
        FixtureFile {
            nodes: fixture.nodes.iter().map(|node| (node.label.to_string(), props(&node.props))).collect(),
            edges: fixture
                .edges
                .iter()
                .map(|edge| FixtureEdgeFile {
                    label: edge.label.to_string(),
                    from: (edge.source.0.to_string(), edge.source.1),
                    to: (edge.target.0.to_string(), edge.target.1),
                    undirected: edge.undirected,
                    props: props(&edge.props),
                })
                .collect(),
        }
    }
}

impl From<&FixtureFile> for Fixture {
    fn from(file: &FixtureFile) -> Fixture {
        let props = |props: &[(String, Lit)]| props.iter().map(|(name, value)| (leak(name), value.clone())).collect();
        Fixture {
            nodes: file.nodes.iter().map(|(label, own)| FixtureNode { label: leak(label), props: props(own) }).collect(),
            edges: file
                .edges
                .iter()
                .map(|edge| FixtureEdge {
                    label: leak(&edge.label),
                    source: (leak(&edge.from.0), edge.from.1),
                    target: (leak(&edge.to.0), edge.to.1),
                    undirected: edge.undirected,
                    props: props(&edge.props),
                })
                .collect(),
        }
    }
}
