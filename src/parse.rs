//! Reads GQL text, and the Cypher that means the same, into the AST, so a query a person or a model wrote goes
//! through the same oracles, dialects and reduction as a generated one. It knows what the AST can say; for
//! anything else it says where it stopped, and the query is checked as text.

use anyhow::{Result, bail};

use crate::ast::*;

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Word(String),
    /// A name in backquotes, which is never a keyword.
    Quoted(String),
    Text(String),
    Number(String),
    Symbol(&'static str),
    End,
}

/// Longest first, so `<=` is not `<` and `=`.
const SYMBOLS: &[&str] = &[
    "<=", ">=", "<>", "!=", "||", "..", "(", ")", "[", "]", "{", "}", ",", ":", ";", ".", "+", "-", "*", "/", "%", "=", "<", ">", "|", "&", "!", "~", "$", "^",
    "?",
];

fn tokens(text: &str) -> Result<Vec<Token>> {
    let chars: Vec<char> = text.chars().collect();
    let mut result = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        if c.is_whitespace() {
            at += 1;
        } else if chars[at..].starts_with(&['/', '/']) {
            while at < chars.len() && chars[at] != '\n' {
                at += 1;
            }
        } else if c == '\'' || c == '"' || c == '`' {
            let mut value = String::new();
            at += 1;
            loop {
                match chars.get(at) {
                    None => bail!("a quote is not closed"),
                    Some(next) if *next == c && chars.get(at + 1) == Some(&c) => {
                        value.push(c);
                        at += 2;
                    }
                    Some(next) if *next == c => break,
                    Some('\\') if chars.get(at + 1).is_some_and(|next| ['\'', '"', '\\'].contains(next)) => {
                        value.push(chars[at + 1]);
                        at += 2;
                    }
                    Some(next) => {
                        value.push(*next);
                        at += 1;
                    }
                }
            }
            at += 1;
            result.push(if c == '`' { Token::Quoted(value) } else { Token::Text(value) });
        } else if c.is_ascii_digit() || (c == '.' && chars.get(at + 1).is_some_and(char::is_ascii_digit)) {
            let start = at;
            while at < chars.len() {
                let exponent = matches!(chars[at], '+' | '-') && matches!(chars[at - 1], 'e' | 'E');
                // `1..3` is a range, not a number with two points.
                let point = chars[at] == '.' && chars.get(at + 1) != Some(&'.') && !chars[start..at].contains(&'.');
                if !(chars[at].is_ascii_digit() || matches!(chars[at], 'e' | 'E') || exponent && at > start || point) {
                    break;
                }
                at += 1;
            }
            result.push(Token::Number(chars[start..at].iter().collect()));
        } else if c.is_alphabetic() || c == '_' {
            let start = at;
            while at < chars.len() && (chars[at].is_alphanumeric() || chars[at] == '_') {
                at += 1;
            }
            result.push(Token::Word(chars[start..at].iter().collect()));
        } else {
            let rest: String = chars[at..(at + 2).min(chars.len())].iter().collect();
            let Some(symbol) = SYMBOLS.iter().find(|symbol| rest.starts_with(**symbol)) else { bail!("unexpected '{c}'") };
            result.push(Token::Symbol(symbol));
            at += symbol.len();
        }
    }
    result.push(Token::End);
    Ok(result)
}

/// Words that start a clause or continue one, so they are not names where a name is optional.
const RESERVED: &[&str] = &[
    "MATCH",
    "OPTIONAL",
    "WHERE",
    "RETURN",
    "FILTER",
    "LET",
    "FOR",
    "ORDER",
    "OFFSET",
    "SKIP",
    "LIMIT",
    "CALL",
    "INSERT",
    "CREATE",
    "SET",
    "REMOVE",
    "DELETE",
    "DETACH",
    "NEXT",
    "FINISH",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "OTHERWISE",
    "GROUP",
    "AS",
    "AND",
    "OR",
    "XOR",
    "NOT",
    "IS",
    "IN",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "WITH",
    "UNWIND",
    "ASC",
    "DESC",
    "NULLS",
    "BY",
    "NODETACH",
];

pub fn parse(text: &str) -> Result<Query> {
    let mut tokens = tokens(text)?;
    // `CYPHER 25` picks a version, not a clause.
    if matches!(&tokens[0], Token::Word(word) if word.eq_ignore_ascii_case("CYPHER")) && matches!(tokens.get(1), Some(Token::Number(_))) {
        tokens.drain(..2);
    }
    let mut parser = Parser { tokens, at: 0 };
    let query = parser.query()?;
    parser.eat(";");
    if *parser.peek() != Token::End {
        return parser.stuck("the end of the query");
    }
    Ok(query)
}

struct Parser {
    tokens: Vec<Token>,
    at: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        self.ahead(0)
    }

    fn ahead(&self, count: usize) -> &Token {
        self.tokens.get(self.at + count).unwrap_or(&Token::End)
    }

    fn stuck<T>(&self, wanted: &str) -> Result<T> {
        bail!("expected {wanted} at token {}, not {:?}", self.at + 1, self.peek())
    }

    fn is(&self, symbol: &str) -> bool {
        self.symbol_ahead(0, symbol)
    }

    fn symbol_ahead(&self, count: usize, symbol: &str) -> bool {
        matches!(self.ahead(count), Token::Symbol(found) if *found == symbol)
    }

    fn eat(&mut self, symbol: &str) -> bool {
        let found = self.is(symbol);
        self.at += usize::from(found);
        found
    }

    fn need(&mut self, symbol: &str) -> Result<()> {
        if self.eat(symbol) { Ok(()) } else { self.stuck(&format!("'{symbol}'")) }
    }

    fn word_ahead(&self, count: usize, word: &str) -> bool {
        matches!(self.ahead(count), Token::Word(found) if found.eq_ignore_ascii_case(word))
    }

    /// Whether these words come next.
    fn at_words(&self, words: &str) -> bool {
        words.split(' ').enumerate().all(|(index, word)| self.word_ahead(index, word))
    }

    fn eat_words(&mut self, words: &str) -> bool {
        let found = self.at_words(words);
        if found {
            self.at += words.split(' ').count();
        }
        found
    }

    fn need_words(&mut self, words: &str) -> Result<()> {
        if self.eat_words(words) { Ok(()) } else { self.stuck(words) }
    }

    fn name(&mut self) -> Result<String> {
        match self.peek().clone() {
            Token::Word(name) | Token::Quoted(name) => {
                self.at += 1;
                Ok(name)
            }
            _ => self.stuck("a name"),
        }
    }

    fn optional_name(&mut self) -> Option<String> {
        match self.peek() {
            Token::Word(word) if RESERVED.iter().any(|reserved| word.eq_ignore_ascii_case(reserved)) => None,
            Token::Word(_) | Token::Quoted(_) => self.name().ok(),
            _ => None,
        }
    }

    fn count(&mut self) -> Result<u32> {
        match self.peek().clone() {
            Token::Number(text) => {
                self.at += 1;
                Ok(text.parse()?)
            }
            _ => self.stuck("a whole number"),
        }
    }

    fn list<T>(&mut self, mut item: impl FnMut(&mut Parser) -> Result<T>) -> Result<Vec<T>> {
        let mut items = vec![item(self)?];
        while self.eat(",") {
            items.push(item(self)?);
        }
        Ok(items)
    }

    // ---------------------------------------------------------------- statements

    fn query(&mut self) -> Result<Query> {
        let mut query = self.chained()?;
        loop {
            let op = if self.eat_words("UNION ALL") {
                SetOp::UnionAll
            } else if self.eat_words("UNION DISTINCT") || self.eat_words("UNION") {
                SetOp::Union
            } else if self.eat_words("EXCEPT ALL") {
                SetOp::ExceptAll
            } else if self.eat_words("EXCEPT") {
                SetOp::Except
            } else if self.eat_words("INTERSECT") {
                SetOp::Intersect
            } else if self.eat_words("OTHERWISE") {
                SetOp::Otherwise
            } else {
                return Ok(query);
            };
            let right = self.chained()?;
            query = Query::Composite(Box::new(query), op, Box::new(right));
        }
    }

    fn chained(&mut self) -> Result<Query> {
        let mut parts = vec![self.linear()?];
        while self.eat_words("NEXT") {
            parts.push(self.linear()?);
        }
        Ok(if parts.len() == 1 { Query::Linear(parts.remove(0)) } else { Query::Next(parts) })
    }

    fn linear(&mut self) -> Result<Linear> {
        let mut clauses = Vec::new();
        loop {
            if self.eat_words("RETURN") {
                return Ok(Linear { clauses, tail: Tail::Return(self.returned()?) });
            }
            if self.eat_words("FINISH") {
                return Ok(Linear { clauses, tail: Tail::Finish });
            }
            match self.clause()? {
                Some(clause) => clauses.push(clause),
                None if clauses.is_empty() => return self.stuck("a clause"),
                None => return Ok(Linear { clauses, tail: Tail::None }),
            }
        }
    }

    fn clause(&mut self) -> Result<Option<Clause>> {
        let optional = (self.word_ahead(0, "OPTIONAL") && (self.word_ahead(1, "MATCH") || self.word_ahead(1, "CALL"))).then(|| self.at += 1).is_some();
        if self.eat_words("MATCH") {
            let mode = if self.eat_words("REPEATABLE ELEMENTS") || self.eat_words("REPEATABLE ELEMENT") {
                Some(MatchMode::RepeatableElements)
            } else if self.eat_words("DIFFERENT EDGES") || self.eat_words("DIFFERENT RELATIONSHIPS") {
                Some(MatchMode::DifferentEdges)
            } else {
                None
            };
            let paths = self.list(Parser::path)?;
            let filter = if self.eat_words("WHERE") { Some(self.expr()?) } else { None };
            return Ok(Some(Clause::Match { optional, mode, paths, filter }));
        }
        if self.eat_words("CALL") {
            let scope = if self.eat("(") {
                if self.eat("*") {
                    self.need(")")?;
                    None
                } else {
                    let names = if self.is(")") { vec![] } else { self.list(Parser::name)? };
                    self.need(")")?;
                    Some(names)
                }
            } else {
                None
            };
            self.need("{")?;
            let body = Box::new(self.query()?);
            self.need("}")?;
            return Ok(Some(Clause::Call { optional, scope, body }));
        }
        Ok(Some(if self.eat_words("LET") {
            Clause::Let(self.list(|parser| {
                let name = parser.name()?;
                parser.need("=")?;
                Ok((name, parser.expr()?))
            })?)
        } else if self.eat_words("UNWIND") {
            let list = self.expr()?;
            self.need_words("AS")?;
            Clause::For { var: self.name()?, list, position: None }
        } else if self.eat_words("FOR") {
            let var = self.name()?;
            self.need_words("IN")?;
            let list = self.expr()?;
            let position = if self.eat_words("WITH ORDINALITY") {
                Some((false, self.name()?))
            } else if self.eat_words("WITH OFFSET") {
                Some((true, self.name()?))
            } else {
                None
            };
            Clause::For { var, list, position }
        } else if self.eat_words("FILTER WHERE") || self.eat_words("FILTER") || self.eat_words("WITH * WHERE") || self.with_filter() {
            Clause::Filter(self.expr()?)
        } else if ["ORDER", "OFFSET", "SKIP", "LIMIT"].iter().any(|word| self.word_ahead(0, word)) {
            let (order, offset, limit) = self.paging()?;
            Clause::OrderPage { order, offset, limit }
        } else if self.eat_words("INSERT") || self.eat_words("CREATE") {
            Clause::Insert(self.list(Parser::path)?)
        } else if self.eat_words("SET") {
            Clause::Set(self.list(|parser| {
                let var = parser.name()?;
                if parser.eat(":") || parser.eat_words("IS") {
                    return Ok(SetItem::Label(var, parser.name()?));
                }
                if parser.eat("=") {
                    return Ok(SetItem::AllProps(var, parser.map()?));
                }
                parser.need(".")?;
                let prop = parser.name()?;
                parser.need("=")?;
                Ok(SetItem::Prop(var, prop, parser.expr()?))
            })?)
        } else if self.eat_words("REMOVE") {
            Clause::Remove(self.list(|parser| {
                let var = parser.name()?;
                if parser.eat(":") || parser.eat_words("IS") {
                    return Ok(RemoveItem::Label(var, parser.name()?));
                }
                parser.need(".")?;
                Ok(RemoveItem::Prop(var, parser.name()?))
            })?)
        } else if self.eat_words("DETACH DELETE") {
            Clause::Delete { detach: true, vars: self.list(Parser::name)? }
        } else if self.eat_words("NODETACH DELETE") || self.eat_words("DELETE") {
            Clause::Delete { detach: false, vars: self.list(Parser::name)? }
        } else {
            return Ok(None);
        }))
    }

    /// `WITH * WHERE`, whose star is a symbol.
    fn with_filter(&mut self) -> bool {
        let found = self.word_ahead(0, "WITH") && self.symbol_ahead(1, "*") && self.word_ahead(2, "WHERE");
        self.at += if found { 3 } else { 0 };
        found
    }

    fn paging(&mut self) -> Result<(Vec<OrderItem>, Option<u32>, Option<u32>)> {
        let mut order = Vec::new();
        if self.eat_words("ORDER BY") {
            order = self.list(|parser| {
                let expr = parser.expr()?;
                let desc = parser.eat_words("DESC") || parser.eat_words("DESCENDING");
                if !desc {
                    let _ = parser.eat_words("ASC") || parser.eat_words("ASCENDING");
                }
                let nulls = if parser.eat_words("NULLS FIRST") {
                    Some(true)
                } else if parser.eat_words("NULLS LAST") {
                    Some(false)
                } else {
                    None
                };
                // Every printer writes NULLs last going up and first going down.
                if nulls.is_some_and(|first| first != desc) {
                    bail!("NULLS {} is not modelled {}", if desc { "LAST" } else { "FIRST" }, if desc { "with DESC" } else { "without DESC" });
                }
                Ok(OrderItem { expr, desc, nulls: None })
            })?;
        }
        let offset = if self.eat_words("OFFSET") || self.eat_words("SKIP") { Some(self.count()?) } else { None };
        let limit = if self.eat_words("LIMIT") { Some(self.count()?) } else { None };
        Ok((order, offset, limit))
    }

    fn returned(&mut self) -> Result<Return> {
        let distinct = self.eat_words("DISTINCT");
        if !distinct {
            self.eat_words("ALL");
        }
        let items = if self.eat("*") {
            ReturnItems::Star
        } else {
            let mut index = 0;
            ReturnItems::Items(self.list(|parser| {
                let expr = parser.expr()?;
                // Every column gets a name, so ORDER BY and set operations can refer to it in any dialect.
                let alias = if parser.eat_words("AS") {
                    parser.name()?
                } else {
                    match &expr {
                        Expr::Var(name) => name.clone(),
                        _ => format!("c{index}"),
                    }
                };
                index += 1;
                Ok((expr, Some(alias)))
            })?)
        };
        let group_by = if self.eat_words("GROUP BY") { self.list(Parser::name)? } else { vec![] };
        let (order, offset, limit) = self.paging()?;
        Ok(Return { distinct, items, group_by, order, offset, limit })
    }

    // ---------------------------------------------------------------- patterns

    fn path(&mut self) -> Result<PathPat> {
        let var = if matches!(self.peek(), Token::Word(_) | Token::Quoted(_)) && self.symbol_ahead(1, "=") {
            let name = self.name()?;
            self.need("=")?;
            Some(name)
        } else {
            None
        };
        let search = if self.eat_words("ANY SHORTEST") {
            Some(PathSearch::AnyShortest)
        } else if self.eat_words("ALL SHORTEST") {
            Some(PathSearch::AllShortest)
        } else if self.eat_words("SHORTEST") {
            let count = self.count()?;
            if self.eat_words("GROUPS") || self.eat_words("GROUP") { Some(PathSearch::ShortestKGroups(count)) } else { Some(PathSearch::ShortestK(count)) }
        } else if self.eat_words("ANY") {
            Some(PathSearch::Any(if matches!(self.peek(), Token::Number(_)) { self.count()? } else { 1 }))
        } else if self.eat_words("ALL") {
            Some(PathSearch::All)
        } else {
            None
        };
        let mode = [("WALK", PathMode::Walk), ("TRAIL", PathMode::Trail), ("SIMPLE", PathMode::Simple), ("ACYCLIC", PathMode::Acyclic)]
            .into_iter()
            .find(|(word, _)| self.eat_words(word))
            .map(|(_, mode)| mode);
        if mode.is_some() || search.is_some() {
            let _ = self.eat_words("PATHS") || self.eat_words("PATH");
        }
        let start = self.node()?;
        let mut hops = Vec::new();
        while self.is("-") || self.is("<") || self.is("~") {
            let edge = self.edge()?;
            hops.push((edge, self.node()?));
        }
        Ok(PathPat { var, search, mode, start, hops })
    }

    fn filler(&mut self) -> Result<(Option<String>, Option<LabelExpr>)> {
        let var = self.optional_name();
        let label = if self.eat(":") || self.eat_words("IS") { Some(self.label()?) } else { None };
        Ok((var, label))
    }

    fn node(&mut self) -> Result<NodePat> {
        self.need("(")?;
        let (var, label) = self.filler()?;
        let props = if self.is("{") { self.map()? } else { vec![] };
        let filter = if self.eat_words("WHERE") { Some(self.expr()?) } else { None };
        self.need(")")?;
        Ok(NodePat { var, label, props, filter })
    }

    fn edge(&mut self) -> Result<EdgePat> {
        let left = self.eat("<");
        let undirected = if self.eat("~") {
            true
        } else {
            self.need("-")?;
            false
        };
        let mut edge = EdgePat { var: None, label: None, dir: Dir::Any, quant: None, props: vec![], filter: None };
        if self.eat("[") {
            (edge.var, edge.label) = self.filler()?;
            // Cypher's quantifier is inside the brackets.
            if self.eat("*") {
                let low = if matches!(self.peek(), Token::Number(_)) { Some(self.count()?) } else { None };
                edge.quant = Some(if self.eat("..") {
                    let high = if matches!(self.peek(), Token::Number(_)) { Some(self.count()?) } else { None };
                    match (low.unwrap_or(1), high) {
                        (low, Some(high)) => Quant::Range(low, high),
                        (0, None) => Quant::Star,
                        (1, None) => Quant::Plus,
                        _ => bail!("a quantifier with only a lower bound above 1"),
                    }
                } else {
                    low.map(Quant::Fixed).unwrap_or(Quant::Plus)
                });
            }
            edge.props = if self.is("{") { self.map()? } else { vec![] };
            edge.filter = if self.eat_words("WHERE") { Some(self.expr()?) } else { None };
            self.need("]")?;
            self.need(if undirected { "~" } else { "-" })?;
        } else if !undirected && !left && self.is("-") {
            // Cypher's `--` and `-->`.
            self.at += 1;
        } else if left && self.is("-") {
            self.at += 1;
        }
        let right = self.eat(">");
        edge.dir = match (left, undirected, right) {
            (true, false, false) => Dir::Left,
            (false, false, true) => Dir::Right,
            (false, false, false) => Dir::Any,
            (true, false, true) => Dir::LeftOrRight,
            (false, true, false) => Dir::Undirected,
            (true, true, false) => Dir::LeftOrUndirected,
            (false, true, true) => Dir::UndirectedOrRight,
            (true, true, true) => bail!("no edge pattern is written <~ ~>"),
        };
        if self.eat("+") {
            edge.quant = Some(Quant::Plus);
        } else if self.eat("*") {
            edge.quant = Some(Quant::Star);
        } else if self.eat("{") {
            let low = if self.is(",") { 0 } else { self.count()? };
            edge.quant = Some(if self.eat(",") {
                if self.is("}") {
                    match low {
                        0 => Quant::Star,
                        1 => Quant::Plus,
                        _ => bail!("a quantifier with only a lower bound above 1"),
                    }
                } else {
                    Quant::Range(low, self.count()?)
                }
            } else {
                Quant::Fixed(low)
            });
            self.need("}")?;
        }
        Ok(edge)
    }

    fn map(&mut self) -> Result<Vec<(String, Expr)>> {
        self.need("{")?;
        let pairs = if self.is("}") {
            vec![]
        } else {
            self.list(|parser| {
                let name = parser.name()?;
                parser.need(":")?;
                Ok((name, parser.expr()?))
            })?
        };
        self.need("}")?;
        Ok(pairs)
    }

    /// `|` binds loosest, then `&` (or Cypher's `:`), then `!`.
    fn label(&mut self) -> Result<LabelExpr> {
        let mut label = self.label_term()?;
        while self.eat("|") {
            self.eat(":");
            label = LabelExpr::Or(Box::new(label), Box::new(self.label_term()?));
        }
        Ok(label)
    }

    fn label_term(&mut self) -> Result<LabelExpr> {
        let mut label = self.label_factor()?;
        while self.eat("&") || self.eat(":") {
            label = LabelExpr::And(Box::new(label), Box::new(self.label_factor()?));
        }
        Ok(label)
    }

    fn label_factor(&mut self) -> Result<LabelExpr> {
        if self.eat("!") {
            return Ok(LabelExpr::Not(Box::new(self.label_factor()?)));
        }
        if self.eat("%") {
            return Ok(LabelExpr::Wildcard);
        }
        if self.eat("(") {
            let label = self.label()?;
            self.need(")")?;
            return Ok(label);
        }
        Ok(LabelExpr::Name(self.name()?))
    }

    // ---------------------------------------------------------------- expressions, loosest first

    fn expr(&mut self) -> Result<Expr> {
        let mut left = self.exclusive()?;
        while self.eat_words("OR") {
            left = Expr::bin(BinOp::Or, left, self.exclusive()?);
        }
        Ok(left)
    }

    fn exclusive(&mut self) -> Result<Expr> {
        let mut left = self.conjunction()?;
        while self.eat_words("XOR") {
            left = Expr::bin(BinOp::Xor, left, self.conjunction()?);
        }
        Ok(left)
    }

    fn conjunction(&mut self) -> Result<Expr> {
        let mut left = self.negation()?;
        while self.eat_words("AND") {
            left = Expr::bin(BinOp::And, left, self.negation()?);
        }
        Ok(left)
    }

    fn negation(&mut self) -> Result<Expr> {
        if self.eat_words("NOT") { Ok(self.negation()?.negate()) } else { self.comparison() }
    }

    fn comparison(&mut self) -> Result<Expr> {
        let left = self.predicate()?;
        for (symbol, op) in [("=", BinOp::Eq), ("<>", BinOp::Ne), ("!=", BinOp::Ne), ("<=", BinOp::Le), (">=", BinOp::Ge), ("<", BinOp::Lt), (">", BinOp::Gt)] {
            if self.eat(symbol) {
                let right = self.predicate()?;
                if ["=", "<>", "<=", ">=", "<", ">"].iter().any(|symbol| self.is(symbol)) {
                    bail!("a chain of comparisons");
                }
                return Ok(Expr::bin(op, left, right));
            }
        }
        if self.eat_words("IN") {
            // x IN [a, b] is x = a OR x = b.
            let Expr::List(items) = self.additive()? else { bail!("IN over anything but a list literal") };
            return match items.into_iter().map(|item| Expr::bin(BinOp::Eq, left.clone(), item)).reduce(|a, b| Expr::bin(BinOp::Or, a, b)) {
                Some(any) => Ok(any),
                None => bail!("IN over an empty list"),
            };
        }
        Ok(left)
    }

    /// An operand and the IS tests after it.
    fn predicate(&mut self) -> Result<Expr> {
        let mut value = self.additive()?;
        while self.eat_words("IS") {
            let negated = self.eat_words("NOT");
            let var = |value: &Expr| match value {
                Expr::Var(name) => Ok(name.clone()),
                _ => bail!("a test of an element that is not a variable"),
            };
            value = if self.eat_words("NULL") {
                Expr::IsNull(Box::new(value), negated)
            } else if self.eat_words("LABELED") || self.eat(":") {
                Expr::Labeled(var(&value)?, self.label()?, negated)
            } else if self.eat_words("TYPED") || self.is("::") {
                Expr::Typed(Box::new(value), self.name()?.to_uppercase(), negated)
            } else if self.eat_words("NORMALIZED") {
                Expr::Normalized(Box::new(value), negated)
            } else if self.eat_words("DIRECTED") {
                Expr::Directed(var(&value)?, negated)
            } else if self.eat_words("SOURCE OF") {
                Expr::SourceOf(var(&value)?, self.name()?, negated)
            } else if self.eat_words("DESTINATION OF") {
                Expr::DestinationOf(var(&value)?, self.name()?, negated)
            } else if self.eat_words("TRUE") || self.eat_words("FALSE") {
                // p IS TRUE is never unknown.
                let wanted = self.tokens[self.at - 1] == Token::Word("TRUE".to_string())
                    || matches!(&self.tokens[self.at - 1], Token::Word(word) if word.eq_ignore_ascii_case("TRUE"));
                let (yes, no) = (Expr::Lit(Lit::Bool(!negated)), Expr::Lit(Lit::Bool(negated)));
                let when = if wanted { value } else { value.negate() };
                Expr::Case(vec![(when, yes)], Some(Box::new(no)))
            } else {
                return self.stuck("a test after IS");
            };
        }
        // Cypher's n:Label as a predicate.
        if let Expr::Var(name) = &value
            && self.eat(":")
        {
            value = Expr::Labeled(name.clone(), self.label()?, false);
        }
        Ok(value)
    }

    fn additive(&mut self) -> Result<Expr> {
        let mut left = self.multiplicative()?;
        loop {
            let op = if self.eat("+") {
                BinOp::Add
            } else if self.eat("-") {
                BinOp::Sub
            } else if self.eat("||") {
                BinOp::Concat
            } else {
                return Ok(left);
            };
            left = Expr::bin(op, left, self.multiplicative()?);
        }
    }

    fn multiplicative(&mut self) -> Result<Expr> {
        let mut left = self.unary()?;
        loop {
            left = if self.eat("*") {
                Expr::bin(BinOp::Mul, left, self.unary()?)
            } else if self.eat("/") {
                Expr::bin(BinOp::Div, left, self.unary()?)
            } else if self.eat("%") {
                Expr::Func("mod".to_string(), vec![left, self.unary()?])
            } else if self.eat("^") {
                Expr::Func("power".to_string(), vec![left, self.unary()?])
            } else {
                return Ok(left);
            };
        }
    }

    fn unary(&mut self) -> Result<Expr> {
        if self.eat("-") {
            // The smallest integer has no positive counterpart.
            if let Token::Number(text) = self.peek().clone() {
                self.at += 1;
                return Ok(Expr::Lit(number(&format!("-{text}"))?));
            }
            return Ok(Expr::Neg(Box::new(self.unary()?)));
        }
        self.eat("+");
        let mut value = self.primary()?;
        while self.eat("[") {
            let index = self.expr()?;
            self.need("]")?;
            value = Expr::Index(Box::new(value), Box::new(index));
        }
        Ok(value)
    }

    fn primary(&mut self) -> Result<Expr> {
        match self.peek().clone() {
            Token::Number(text) => {
                self.at += 1;
                Ok(Expr::Lit(number(&text)?))
            }
            Token::Text(text) => {
                self.at += 1;
                Ok(Expr::Lit(Lit::Str(text)))
            }
            Token::Symbol("$") => {
                self.at += 1;
                Ok(Expr::Param(self.name()?))
            }
            Token::Symbol("(") => {
                self.at += 1;
                let inner = self.expr()?;
                self.need(")")?;
                Ok(inner)
            }
            Token::Symbol("[") => {
                self.at += 1;
                let items = if self.is("]") { vec![] } else { self.list(Parser::expr)? };
                self.need("]")?;
                Ok(Expr::List(items))
            }
            Token::Symbol("{") => Ok(Expr::Record(self.map()?)),
            Token::Quoted(_) => self.reference(),
            Token::Word(word) => self.word(&word.to_uppercase()),
            _ => self.stuck("a value"),
        }
    }

    /// A variable or a property of one.
    fn reference(&mut self) -> Result<Expr> {
        let name = self.name()?;
        if self.eat(".") {
            let prop = self.name()?;
            if self.is(".") {
                bail!("a property of a property");
            }
            return Ok(Expr::Prop(name, prop));
        }
        Ok(Expr::Var(name))
    }

    fn word(&mut self, word: &str) -> Result<Expr> {
        let call = self.symbol_ahead(1, "(");
        let typed = matches!(self.ahead(1), Token::Text(_));
        match word {
            "TRUE" | "FALSE" => {
                self.at += 1;
                Ok(Expr::Lit(Lit::Bool(word == "TRUE")))
            }
            "NULL" => {
                self.at += 1;
                Ok(Expr::Lit(Lit::Null))
            }
            "NAN" | "INFINITY" if !call => {
                self.at += 1;
                Ok(Expr::Lit(Lit::Float(if word == "NAN" { f64::NAN } else { f64::INFINITY })))
            }
            "DATE" | "TIMESTAMP" | "DATETIME" | "DURATION" if typed => {
                self.at += 1;
                self.temporal(word)
            }
            "DATE" | "DATETIME" | "LOCALDATETIME" | "DURATION" if call && matches!(self.ahead(2), Token::Text(_)) => {
                self.at += 2;
                let value = self.temporal(word)?;
                self.need(")")?;
                Ok(value)
            }
            "CASE" => self.case(),
            "EXISTS" if self.symbol_ahead(1, "{") => {
                self.at += 2;
                let written = self.eat_words("MATCH");
                let paths = self.list(Parser::path)?;
                let filter = if self.eat_words("WHERE") { Some(self.expr()?) } else { None };
                self.need("}")?;
                let body = if written || filter.is_some() { ExistsBody::Match(paths, filter) } else { ExistsBody::Pattern(paths, None) };
                Ok(Expr::Exists(Box::new(body)))
            }
            "CAST" if call => {
                self.at += 2;
                let value = self.expr()?;
                self.need_words("AS")?;
                let ty = self.name()?.to_uppercase();
                self.need(")")?;
                // How GQL writes a value that has no literal.
                if let (Expr::Lit(Lit::Str(text)), "FLOAT64") = (&value, ty.as_str())
                    && let "NaN" | "Infinity" | "-Infinity" = text.as_str()
                {
                    return Ok(Expr::Lit(Lit::Float(text.parse()?)));
                }
                Ok(Expr::Cast(Box::new(value), ty))
            }
            "ALL_DIFFERENT" | "SAME" if call => {
                self.at += 2;
                let names = self.list(Parser::name)?;
                self.need(")")?;
                Ok(if word == "SAME" { Expr::Same(names) } else { Expr::AllDifferent(names) })
            }
            "PROPERTY_EXISTS" if call => {
                self.at += 2;
                let var = self.name()?;
                self.need(",")?;
                let prop = self.name()?;
                self.need(")")?;
                Ok(Expr::PropertyExists(var, prop))
            }
            "COUNT" | "SUM" | "AVG" | "MIN" | "MAX" | "COLLECT" | "COLLECT_LIST" if call => {
                self.at += 2;
                let name = if word == "COLLECT" { "collect_list".to_string() } else { word.to_lowercase() };
                if self.eat("*") {
                    self.need(")")?;
                    return Ok(Expr::Agg { name, distinct: false, arg: None });
                }
                let distinct = self.eat_words("DISTINCT");
                let arg = Some(Box::new(self.expr()?));
                self.need(")")?;
                Ok(Expr::Agg { name, distinct, arg })
            }
            _ if call => {
                let name = match word {
                    "ABS" | "CEIL" | "FLOOR" | "SQRT" | "SIN" | "COS" | "EXP" | "LN" | "LOG10" | "POWER" | "MOD" | "UPPER" | "LOWER" | "TRIM" | "LEFT"
                    | "RIGHT" | "CHAR_LENGTH" | "SIZE" | "PATH_LENGTH" | "ELEMENT_ID" | "COALESCE" | "NULLIF" => word.to_lowercase(),
                    "CEILING" => "ceil".to_string(),
                    "TOUPPER" => "upper".to_string(),
                    "TOLOWER" => "lower".to_string(),
                    "CHARACTER_LENGTH" => "char_length".to_string(),
                    "CARDINALITY" => "size".to_string(),
                    "ELEMENTID" => "element_id".to_string(),
                    "LENGTH" => "path_length".to_string(),
                    _ => return self.stuck("a function graphfuzz knows"),
                };
                self.at += 2;
                let args = if self.is(")") { vec![] } else { self.list(Parser::expr)? };
                self.need(")")?;
                Ok(Expr::Func(name, args))
            }
            word if RESERVED.contains(&word) => self.stuck("a value"),
            _ => self.reference(),
        }
    }

    /// The text of a temporal value, whose type the word before it names.
    fn temporal(&mut self, word: &str) -> Result<Expr> {
        let Token::Text(text) = self.peek().clone() else { return self.stuck("a string") };
        self.at += 1;
        let zoned = text.ends_with('Z') || text.get(10..).is_some_and(|clock| clock.contains(['+', '-']));
        Ok(Expr::Lit(match word {
            "DATE" => Lit::Date(text),
            "DURATION" => Lit::Duration(text),
            "LOCALDATETIME" => Lit::LocalDateTime(text),
            _ if zoned => Lit::ZonedDateTime(text),
            _ => Lit::LocalDateTime(text),
        }))
    }

    fn case(&mut self) -> Result<Expr> {
        self.need_words("CASE")?;
        let operand = if self.word_ahead(0, "WHEN") { None } else { Some(Box::new(self.expr()?)) };
        let mut arms = Vec::new();
        while self.eat_words("WHEN") {
            let when = self.expr()?;
            self.need_words("THEN")?;
            arms.push((when, self.expr()?));
        }
        let otherwise = if self.eat_words("ELSE") { Some(Box::new(self.expr()?)) } else { None };
        self.need_words("END")?;
        Ok(match operand {
            Some(operand) => Expr::SimpleCase(operand, arms, otherwise),
            None => Expr::Case(arms, otherwise),
        })
    }
}

/// `1` is an integer, `1.5E0` a double, and `1.5` exact.
fn number(text: &str) -> Result<Lit> {
    if text.contains(['e', 'E']) {
        return Ok(Lit::Float(text.parse()?));
    }
    if text.contains('.') { Ok(Lit::Decimal(text.to_string())) } else { Ok(Lit::Int(text.parse()?)) }
}
