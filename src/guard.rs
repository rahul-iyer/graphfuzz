//! What stands between a run and a server that dies during it. A crash costs the query that caused it, not the run:
//! a server that comes back without its data is given it again, and one that stays away is skipped.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::check;
use crate::engine::{Engine, Outcome, Trial, Variant};
use crate::plan::Plan;
use crate::profile::Profile;
use crate::render;
use crate::schema::Schema;
use crate::value::same_rows;

/// Workers that see a server restart at once must not each load its data.
static LOADING: Mutex<()> = Mutex::new(());

/// How long a server that cannot be reached is left alone before it is tried again.
const REST: Duration = Duration::from_secs(20);

/// A remote engine, which other workers use as well.
pub struct Guard {
    engine: Box<dyn Engine>,
    /// What the server should hold, with the graphs `setup` was given.
    loaded: Option<(Schema, Schema, Profile)>,
    /// The server restarted, so it may have lost its data.
    suspect: bool,
    /// When the server could last not be reached, and why.
    away: Option<(Instant, String)>,
}

/// Whether the engine answers as if it holds the schema's data; None if it does not answer.
pub fn holds(engine: &mut dyn Engine, schema: &Schema, profile: &Profile) -> Result<Option<bool>> {
    let Some(expected) = schema.graph.as_ref().and_then(|graph| check::expected_digests(graph, schema)) else { return Ok(Some(true)) };
    for (query, expected) in check::digest_queries(schema).iter().zip(&expected) {
        match engine.read(&render::render(query, profile))? {
            Outcome::Rows { rows, .. } if same_rows(expected, &rows, false) => {}
            Outcome::Rows { .. } => return Ok(Some(false)),
            _ => return Ok(None),
        }
    }
    Ok(Some(true))
}

impl Guard {
    pub fn new(engine: Box<dyn Engine>) -> Guard {
        Guard { engine, loaded: None, suspect: false, away: None }
    }

    /// Checks the data after a restart, and loads it again if it is gone.
    fn recover(&mut self) -> Result<()> {
        let Some((schema, undirected, profile)) = &self.loaded else { return Ok(()) };
        let _turn = LOADING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if holds(self.engine.as_mut(), schema, profile)? != Some(true) {
            self.engine.setup(schema, undirected, profile, true)?;
        }
        Ok(())
    }

    /// Runs `ask` if the server is there; an error on the way to it becomes the answer.
    fn ask<T>(&mut self, ask: impl FnOnce(&mut dyn Engine) -> Result<T>, crashed: impl Fn(&T) -> bool, unreachable: impl Fn(String) -> T) -> Result<T> {
        if let Some((since, why)) = &self.away {
            if since.elapsed() < REST {
                return Ok(unreachable(why.clone()));
            }
            self.suspect = true;
        }
        let answer = if self.suspect { self.recover() } else { Ok(()) }.and_then(|()| {
            self.suspect = false;
            ask(self.engine.as_mut())
        });
        match answer {
            Ok(answer) => {
                self.away = None;
                self.suspect = crashed(&answer);
                Ok(answer)
            }
            Err(error) => {
                let why = format!("{error:#}");
                if self.away.is_none() {
                    eprintln!("a server does not answer, so its queries are skipped until it does: {why}");
                }
                self.away = Some((Instant::now(), why.clone()));
                Ok(unreachable(why))
            }
        }
    }

    fn outcome(&mut self, ask: impl FnOnce(&mut dyn Engine) -> Result<Outcome>) -> Result<Outcome> {
        self.ask(ask, |outcome| matches!(outcome, Outcome::Crash(_)), Outcome::Transport)
    }
}

impl Engine for Guard {
    fn setup(&mut self, schema: &Schema, undirected: &Schema, profile: &Profile, load: bool) -> Result<()> {
        self.engine.setup(schema, undirected, profile, load)?;
        self.loaded = Some((schema.clone(), undirected.clone(), profile.clone()));
        self.suspect = false;
        self.away = None;
        Ok(())
    }

    fn read(&mut self, query: &str) -> Result<Outcome> {
        self.outcome(|engine| engine.read(query))
    }

    fn supports_settings(&self) -> bool {
        self.engine.supports_settings()
    }

    fn read_with(&mut self, before: &[String], query: &str, after: &[String]) -> Result<Outcome> {
        if !before.is_empty() || !after.is_empty() {
            // A connector without settings says so as an error, which is about the configuration, not the server.
            if !self.engine.supports_settings() {
                return self.engine.read_with(before, query, after);
            }
            return self.outcome(|engine| engine.read_with(before, query, after));
        }
        self.read(query)
    }

    fn embedded(&self) -> bool {
        self.engine.embedded()
    }

    fn transactional(&self) -> bool {
        self.engine.transactional()
    }

    fn rolled_back(&mut self, steps: &[String], reads: &[String], outside: &[String]) -> Result<Trial> {
        self.ask(
            |engine| engine.rolled_back(steps, reads, outside),
            |trial| trial.steps.iter().chain(&trial.inside).chain(&trial.outside).any(|outcome| matches!(outcome, Outcome::Crash(_))),
            |why| Trial { steps: vec![Outcome::Transport(why)], ..Trial::default() },
        )
    }

    fn sandboxed(&mut self, statement: &str) -> Result<Outcome> {
        self.outcome(|engine| engine.sandboxed(statement))
    }

    fn execute(&mut self, statement: &str) -> Result<Outcome> {
        self.outcome(|engine| engine.execute(statement))
    }

    fn plan(&mut self, query: &str) -> Result<Option<Plan>> {
        self.ask(|engine| engine.plan(query), |_| false, |_| None)
    }

    fn indexes(&self, schema: &Schema) -> (Vec<String>, Vec<String>) {
        self.engine.indexes(schema)
    }

    fn variants(&self) -> Vec<(String, Variant)> {
        self.engine.variants()
    }

    fn findings(&self) -> Vec<String> {
        self.engine.findings()
    }

    fn load_only(&mut self, variants: Option<bool>) {
        self.engine.load_only(variants);
    }

    fn use_undirected(&mut self, undirected: bool) {
        self.engine.use_undirected(undirected);
    }

    fn restarts(&self) -> usize {
        self.engine.restarts()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;

    /// A server that forgets its data in a crash, and later goes away.
    struct Fragile {
        loads: std::sync::Arc<Mutex<usize>>,
        settings: bool,
    }

    impl Engine for Fragile {
        fn setup(&mut self, _: &Schema, _: &Schema, _: &Profile, _: bool) -> Result<()> {
            *self.loads.lock().unwrap() += 1;
            Ok(())
        }
        fn read(&mut self, query: &str) -> Result<Outcome> {
            match query {
                "crash" => Ok(Outcome::Crash("gone".to_string())),
                "leave" => bail!("connection refused"),
                _ => Ok(Outcome::Rows { columns: vec![], rows: vec![] }),
            }
        }
        fn supports_settings(&self) -> bool {
            self.settings
        }
        fn read_with(&mut self, before: &[String], query: &str, after: &[String]) -> Result<Outcome> {
            if !self.settings && (!before.is_empty() || !after.is_empty()) {
                bail!("this connector takes no setting statements");
            }
            self.read(query)
        }
        fn transactional(&self) -> bool {
            false
        }
        fn rolled_back(&mut self, _: &[String], _: &[String], _: &[String]) -> Result<Trial> {
            Ok(Trial::default())
        }
        fn sandboxed(&mut self, query: &str) -> Result<Outcome> {
            self.read(query)
        }
        fn execute(&mut self, query: &str) -> Result<Outcome> {
            self.read(query)
        }
    }

    #[test]
    fn a_crash_costs_one_query_and_the_data_is_loaded_again() {
        let loads = std::sync::Arc::new(Mutex::new(0));
        let mut guard = Guard::new(Box::new(Fragile { loads: loads.clone(), settings: false }));
        let schema = crate::schema::SchemaConfig::social().build(false).unwrap().with_values(1);
        let profile = Profile::load("opencypher", std::path::Path::new("."), &[], &[], None).unwrap();
        guard.setup(&schema, &schema, &profile, true).unwrap();
        assert!(guard.read_with(&["SET x = 1".to_string()], "fine", &[]).is_err());
        assert!(matches!(guard.read("crash").unwrap(), Outcome::Crash(_)));
        assert!(matches!(guard.read("fine").unwrap(), Outcome::Rows { .. }));
        assert_eq!(*loads.lock().unwrap(), 2);
        // Away: the answer says so, and the next question does not wait for the server.
        assert!(matches!(guard.read("leave").unwrap(), Outcome::Transport(_)));
        assert!(matches!(guard.read("fine").unwrap(), Outcome::Transport(_)));
        assert_eq!(*loads.lock().unwrap(), 2);

        // A connector with settings still recovers after a crash on `read_with`.
        let loads = std::sync::Arc::new(Mutex::new(0));
        let mut guard = Guard::new(Box::new(Fragile { loads: loads.clone(), settings: true }));
        guard.setup(&schema, &schema, &profile, true).unwrap();
        let before = ["SET x = 1".to_string()];
        assert!(matches!(guard.read_with(&before, "crash", &[]).unwrap(), Outcome::Crash(_)));
        assert!(matches!(guard.read_with(&before, "fine", &[]).unwrap(), Outcome::Rows { .. }));
        assert_eq!(*loads.lock().unwrap(), 2);
    }
}
