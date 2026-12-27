//! A query AST covering the shared core of ISO GQL and Cypher. Printers in `render` turn it into
//! either dialect; constructs one dialect lacks are never generated for it.
//!
//! The AST and its printers cover more of both languages than the generator produces yet (parameters,
//! EXCEPT ALL, explicit NULLS ordering, ...), so some variants are only ever matched on.
#![allow(dead_code)]

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Dir {
    Right,
    Left,
    Any,
    Undirected,
    LeftOrUndirected,
    UndirectedOrRight,
    LeftOrRight,
}

impl Dir {
    pub fn reversed(self) -> Dir {
        match self {
            Dir::Right => Dir::Left,
            Dir::Left => Dir::Right,
            Dir::LeftOrUndirected => Dir::UndirectedOrRight,
            Dir::UndirectedOrRight => Dir::LeftOrUndirected,
            other => other,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum LabelExpr {
    Name(String),
    And(Box<LabelExpr>, Box<LabelExpr>),
    Or(Box<LabelExpr>, Box<LabelExpr>),
    Not(Box<LabelExpr>),
    Wildcard,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum Quant {
    Fixed(u32),
    Range(u32, u32),
    Plus,
    Star,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NodePat {
    pub var: Option<String>,
    pub label: Option<LabelExpr>,
    pub props: Vec<(String, Expr)>,
    pub filter: Option<Expr>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EdgePat {
    pub var: Option<String>,
    pub label: Option<LabelExpr>,
    pub dir: Dir,
    pub quant: Option<Quant>,
    pub props: Vec<(String, Expr)>,
    pub filter: Option<Expr>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum PathSearch {
    AnyShortest,
    AllShortest,
    Any(u32),
    ShortestK(u32),
    ShortestKGroups(u32),
    All,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum PathMode {
    Walk,
    Trail,
    Simple,
    Acyclic,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PathPat {
    pub var: Option<String>,
    pub search: Option<PathSearch>,
    pub mode: Option<PathMode>,
    pub start: NodePat,
    pub hops: Vec<(EdgePat, NodePat)>,
}

impl PathPat {
    /// A path of one node.
    pub fn node(start: NodePat) -> PathPat {
        PathPat { var: None, search: None, mode: None, start, hops: vec![] }
    }

    /// The same path walked from its last node to its first.
    pub fn reversed(&self) -> PathPat {
        let mut nodes = vec![self.start.clone()];
        nodes.extend(self.hops.iter().map(|(_, node)| node.clone()));
        nodes.reverse();
        let mut edges: Vec<EdgePat> = self.hops.iter().map(|(edge, _)| edge.clone()).collect();
        edges.reverse();
        for edge in &mut edges {
            edge.dir = edge.dir.reversed();
        }
        PathPat {
            var: self.var.clone(),
            search: self.search,
            mode: self.mode,
            start: nodes[0].clone(),
            hops: edges.into_iter().zip(nodes.into_iter().skip(1)).collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum MatchMode {
    RepeatableElements,
    DifferentEdges,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Lit {
    Int(i64),
    #[serde(with = "float_text")]
    Float(f64),
    Str(String),
    Bool(bool),
    Null,
    Date(String),
    LocalDateTime(String),
    /// In UTC, as `2021-03-04T05:06:07Z`.
    ZonedDateTime(String),
    /// An exact number, as `12.345`.
    Decimal(String),
    Duration(String),
}

impl Lit {
    pub fn temporal(&self) -> bool {
        matches!(self, Lit::Date(_) | Lit::LocalDateTime(_) | Lit::ZonedDateTime(_) | Lit::Duration(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Concat,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Xor,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Expr {
    Lit(Lit),
    Var(String),
    Prop(String, String),
    Param(String),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    IsNull(Box<Expr>, bool),
    /// A function written name(args): GQL and Cypher spell some names differently, see render.
    Func(String, Vec<Expr>),
    Agg {
        name: String,
        distinct: bool,
        arg: Option<Box<Expr>>,
    },
    /// CASE WHEN c THEN v ... ELSE e END
    Case(Vec<(Expr, Expr)>, Option<Box<Expr>>),
    /// CASE operand WHEN v THEN r ... END
    SimpleCase(Box<Expr>, Vec<(Expr, Expr)>, Option<Box<Expr>>),
    List(Vec<Expr>),
    Index(Box<Expr>, Box<Expr>),
    Record(Vec<(String, Expr)>),
    Cast(Box<Expr>, String),
    Labeled(String, LabelExpr, bool),
    Typed(Box<Expr>, String, bool),
    Normalized(Box<Expr>, bool),
    Directed(String, bool),
    SourceOf(String, String, bool),
    DestinationOf(String, String, bool),
    AllDifferent(Vec<String>),
    Same(Vec<String>),
    PropertyExists(String, String),
    Exists(Box<ExistsBody>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ExistsBody {
    Pattern(Vec<PathPat>, Option<Expr>),
    Match(Vec<PathPat>, Option<Expr>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SetItem {
    Prop(String, String, Expr),
    Label(String, String),
    AllProps(String, Vec<(String, Expr)>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum RemoveItem {
    Prop(String, String),
    Label(String, String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OrderItem {
    pub expr: Expr,
    pub desc: bool,
    pub nulls: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Clause {
    Match { optional: bool, mode: Option<MatchMode>, paths: Vec<PathPat>, filter: Option<Expr> },
    Let(Vec<(String, Expr)>),
    For { var: String, list: Expr, position: Option<(bool, String)> },
    Filter(Expr),
    OrderPage { order: Vec<OrderItem>, offset: Option<u32>, limit: Option<u32> },
    Call { optional: bool, scope: Option<Vec<String>>, body: Box<Query> },
    Insert(Vec<PathPat>),
    Set(Vec<SetItem>),
    Remove(Vec<RemoveItem>),
    Delete { detach: bool, vars: Vec<String> },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ReturnItems {
    Star,
    Items(Vec<(Expr, Option<String>)>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Return {
    pub distinct: bool,
    pub items: ReturnItems,
    pub group_by: Vec<String>,
    pub order: Vec<OrderItem>,
    pub offset: Option<u32>,
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Tail {
    Return(Return),
    Finish,
    None,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Linear {
    pub clauses: Vec<Clause>,
    pub tail: Tail,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum SetOp {
    Union,
    UnionAll,
    Except,
    ExceptAll,
    Intersect,
    Otherwise,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Query {
    Linear(Linear),
    Composite(Box<Query>, SetOp, Box<Query>),
    /// Statements chained with NEXT; each but the first reads the previous one's columns.
    Next(Vec<Linear>),
}

impl Return {
    /// RETURN of these items, named c0, c1, ..., with nothing else.
    pub fn of(items: Vec<Expr>) -> Return {
        let items = items.into_iter().enumerate().map(|(index, item)| (item, Some(format!("c{index}")))).collect();
        Return { distinct: false, items: ReturnItems::Items(items), group_by: vec![], order: vec![], offset: None, limit: None }
    }
}

impl Expr {
    pub fn agg(name: &str, arg: Option<Expr>) -> Expr {
        Expr::Agg { name: name.to_string(), distinct: false, arg: arg.map(Box::new) }
    }

    pub fn bin(op: BinOp, left: Expr, right: Expr) -> Expr {
        Expr::Bin(op, Box::new(left), Box::new(right))
    }

    pub fn negate(self) -> Expr {
        Expr::Not(Box::new(self))
    }

    pub fn null_test(self) -> Expr {
        Expr::IsNull(Box::new(self), false)
    }
}

/// A double as text, since JSON has no NaN or infinity and corpus files keep both.
pub mod float_text {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("{value:?}"))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
    }
}
