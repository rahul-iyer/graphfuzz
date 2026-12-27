//! Query plans, reduced to what plan-guided generation and deduplication need: the operator tree without names,
//! literals, estimates or costs, so two queries planned alike have the same shape.

use serde_json::Value;

/// An operator and the operators that feed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub operator: String,
    pub children: Vec<Plan>,
}

impl Plan {
    /// Reads a plan written as nested JSON objects with `children`, or PostgreSQL's `Plans`, whose operator is under `name`.
    pub fn from_json(value: &Value, name: &str) -> Option<Plan> {
        let operator = value.get(name)?.as_str()?;
        // Neo4j writes the database after the operator: `Expand(All)@neo4j`.
        let operator = operator.split('@').next().unwrap_or(operator).trim().to_string();
        let children = value
            .get("children")
            .or_else(|| value.get("Plans"))
            .and_then(Value::as_array)
            .map(|children| children.iter().filter_map(|child| Plan::from_json(child, name)).collect());
        Some(Plan { operator, children: children.unwrap_or_default() })
    }

    /// The tree on one line: `Aggregate(Join(Scan, Scan))`. A run of one operator over itself is written once, as
    /// longer queries repeat operators without planning anything new.
    pub fn shape(&self) -> String {
        if let [only] = self.children.as_slice()
            && only.operator == self.operator
        {
            return only.shape();
        }
        if self.children.is_empty() {
            return self.operator.clone();
        }
        format!("{}({})", self.operator, self.children.iter().map(Plan::shape).collect::<Vec<_>>().join(", "))
    }

    /// Every operator in the tree, sorted.
    pub fn operators(&self) -> Vec<String> {
        let mut found = vec![self.operator.clone()];
        for child in &self.children {
            found.extend(child.operators());
        }
        found.sort();
        found
    }
}

/// What two plans' operators differ in: `-IndexSeek +LabelScan`; empty for the same operators.
pub fn difference(left: &Plan, right: &Plan) -> String {
    let (mut gone, mut added) = (left.operators(), Vec::new());
    for operator in right.operators() {
        match gone.iter().position(|other| *other == operator) {
            Some(index) => {
                gone.remove(index);
            }
            None => added.push(operator),
        }
    }
    let list = |sign: &str, names: Vec<String>| names.into_iter().map(|name| format!("{sign}{name}")).collect::<Vec<_>>();
    [list("-", gone), list("+", added)].concat().join(" ")
}

/// Reads a plan printed one operator to a line, each `width` spaces deeper than the operator it feeds, with
/// details after a `|`.
pub fn from_indented(lines: &[String], width: usize) -> Option<Plan> {
    fn level(lines: &[(usize, String)], at: &mut usize, depth: usize) -> Vec<Plan> {
        let mut plans = Vec::new();
        while let Some((own, operator)) = lines.get(*at)
            && *own >= depth
        {
            *at += 1;
            let children = level(lines, at, own + 1);
            plans.push(Plan { operator: operator.clone(), children });
        }
        plans
    }
    let lines: Vec<(usize, String)> = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| ((line.len() - line.trim_start().len()) / width, line.split('|').next().unwrap_or("").trim().to_string()))
        .collect();
    level(&lines, &mut 0, 0).into_iter().next()
}
