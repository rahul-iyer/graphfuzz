# graphfuzz

**A differential and metamorphic fuzzer for graph query engines that speak ISO GQL (ISO/IEC 39075) or Cypher.**

graphfuzz builds random, well-typed graph queries from one AST. It prints each query in every engine's dialect
(GQL, Cypher 25 or openCypher) and runs it on every configured engine. It then reports where an engine
disagrees with the reference engine (Neo4j) or with itself. Each failing query is reduced to a minimal one
that still fails the same way.

It has already found wrong answers and crashes in Neo4j, [DuckGQL](https://github.com/rahul-iyer/duckdb-gql)
and [Ladybug](https://github.com/LadybugDB/ladybug). See [Bugs found](#bugs-found). It also has connectors for
Memgraph, FalkorDB, Apache AGE, Spanner Graph and Amazon Neptune.

It runs by hand, [in CI against a corpus of known bugs](#known-bugs-and-ci), [on a pull request](#fuzzing-a-change),
and [as tools for a coding agent](#for-coding-agents).

```
             ┌──────────── random schema + fixture (from the seed)
             ▼
  typed AST ──► render ──► GQL ─────────► DuckGQL ─┐
     │                 ├──► openCypher ──► Ladybug ─┼──► compare ──► reduce ──► report.md
     │                 └──► Cypher 25 ──► Neo4j ───┘   (reference)
     └──► self-checks on every engine: ground truth, planner variants, rewrites, TLP, indexes, writes
```

## Quickstart

By default, graphfuzz tests DuckGQL against Neo4j.

```sh
docker compose up -d                                 # Neo4j 2026.10 on localhost:7474
cp .cargo/config.toml.example .cargo/config.toml     # set DUCKDB_LIB_DIR and DUCKDB_INCLUDE_DIR to your DuckGQL build
cargo build --release
./target/release/graphfuzz run --config config.yml   # writes runs/latest/report.md
```

**Ladybug against Neo4j (optional).** This needs no DuckGQL build. First set `enabled: true` on the `ladybug`
engine in `config.yml`. Then run:

```sh
cargo build --release --no-default-features --features ladybug   # use --features ladybug to keep DuckGQL too
./target/release/graphfuzz run --config config.yml
```

**Without Docker Compose**, start Neo4j yourself:

```sh
docker run -d --name graphfuzz-neo4j -p 7474:7474 -p 7687:7687 \
  -e NEO4J_AUTH=neo4j/graphfuzz123 neo4j:2026.10-community
```

**Check a single query** on every engine:

```sh
./target/release/graphfuzz repro --config config.yml --gql "MATCH (a)-[:KNOWS]->(b) RETURN count(*) AS c0"
```

## Bugs found

To reproduce these counts, run `graphfuzz repro --seed 1` on the declared schema, after removing `random:` from
`schema` in `config.yml`, and `adversarial:` too. The same failures appear on any seed, though with different counts.

| engine | query | answer | expected |
|---|---|---|---|
| Neo4j 2026.10.2 | `MATCH (a)-[:LOCATED_IN\|LOCATED_IN]->(b) RETURN count(*)` | 16 | 8, as `-[:LOCATED_IN]->` (see [neo4j#14041](https://github.com/neo4j/neo4j/issues/14041)) |
| DuckGQL | `MATCH (a)-[:KNOWS\|KNOWS]->(b) RETURN count(*)` | 40 | 20, as `-[:KNOWS]->` |
| DuckGQL | `MATCH (a:Person)-[:KNOWS]->(a) RETURN count(*)` (`--seed 11`, random schema) | 30, every KNOWS edge | 2, the edges from a node to itself |
| DuckGQL | `MATCH (x)<-[]-(m)-[]->(y) RETURN count(*)` (`--seed 7`, random schema) | 540: no edge used twice | 661, as `(x)<-[]-(m), (m)-[]->(y)` returns: GQL's default REPEATABLE ELEMENTS lets one path use an edge twice |
| DuckGQL | `MATCH (n) ORDER BY n.id LIMIT 6 RETURN sum(n.id - n.population)` | 6 rows | 1 row (-74, as Neo4j) |
| DuckGQL | `OPTIONAL MATCH (n) FILTER FALSE RETURN 1` on an empty graph | 1 row | no rows: the FILTER after an OPTIONAL MATCH keeps what it should drop |
| DuckGQL | `MATCH (n) WHERE EXISTS { () } AND n IS LABELED Person RETURN TRUE` on one Person | no rows | 1 row |
| DuckGQL | `MATCH (n)~[]~(m) RETURN TRUE` on one node with an undirected self-loop | 2 rows | 1 row |
| DuckGQL | `MATCH (n) WHERE n.id > 5.0E-324 RETURN n.id` | "Invalid Error: stod: out of range" | an answer: the smallest numbers a FLOAT64 holds are not read |
| DuckGQL | any query on a graph type with a DECIMAL property, in the default storage | "INTERNAL Error: Unbound type does not wrap a type expression" | an answer |
| Ladybug (`lbug` 0.22.3) | `RETURN count(DISTINCT NULL)` | assertion failure, `UNREACHABLE_CODE` in `types.cpp` | 0 |
| Ladybug (`lbug` 0.22.3) | `MATCH (n:Company) RETURN count(NULL)` | "Trying to a create a vector with ANY type" | 0 |
| Ladybug (`lbug` 0.22.3) | `MATCH (n:Person) WHERE CASE WHEN CASE WHEN n.age < 0 THEN FALSE ELSE 20 < n.age END THEN FALSE ELSE TRUE END RETURN count(*)` | 12 | 5: an outer `WHEN NULL` takes the ELSE branch |
| Ladybug (`lbug` 0.22.3) | `MATCH (a:Person) OPTIONAL MATCH (b:Company) WHERE a.seen IS NULL RETURN count(*)` | 12 | 27 |
| Ladybug (`lbug` 0.22.3) | `MATCH (n:Person) RETURN count(n.balance)` (a DECIMAL) | binder error: COUNT rejects DECIMAL(18, 3) | 10 |

Ladybug answers both duplicated-type queries correctly (8 and 20).

Some differences are not bugs, and the report names them on their own. One is `match_mode`. In a MATCH, Neo4j
never uses one relationship twice (DIFFERENT RELATIONSHIPS). DuckGQL and Ladybug may (REPEATABLE ELEMENTS,
the GQL default). So `MATCH (a)-[]->(b), (a)-[]->(c)` returns more rows on them. Before graphfuzz reports such
a mismatch, it re-runs the query on Neo4j with `MATCH REPEATABLE ELEMENTS`.

## How it works

- **One typed AST, many dialects.** The generator tracks the type of every variable and expression, so each
  query reads, compares, inserts and sets values of the right type. Profiles in `profiles/` say how each
  dialect spells a feature, such as quantifiers, string concatenation, LET/FILTER/NEXT as WITH, or function
  names. They also list the features a dialect lacks.
- **Queries that reach data.** Filters compare properties with values the fixture actually holds, so most
  queries bind rows instead of returning empty. The report's *Data reached* section says how many bound
  nothing.
- **A random schema per seed.** With `schema.random`, the declared node and edge types are extended with random
  types and properties, including self-loop edge types. Each type's node count and edge density is drawn too.
  `seed: random` picks a new seed every run. `--seed N` on `run`, `repro` or `generate` repeats a run exactly.
- **Adversarial data.** `schema.adversarial` gives each seed a few shapes and values that break planners: cliques,
  cycles, hubs, self-loops, parallel edges, empty types, properties that are always NULL, boundary numbers, leap
  days, quotes.
- **Oracles:**
  - **Differential:** each engine under test against the reference, each on its own share of queries.
  - **Ground truth:** graphfuzz wrote the data, so it computes the right rows itself, under each engine's match
    mode. Its evaluator covers grouping and aggregates, DISTINCT, ORDER BY and LIMIT, CASE, EXISTS, set
    operations, shortest paths, undirected edges and path modes. This catches a bug that Neo4j shares with the
    engine under test.
  - **Planner and runtime variants:** each query also runs under other settings of the same engine, such as
    Neo4j's `planner=dp` or DuckDB with its optimizer off. The answer must stay the same.
  - **Rewrites that must not change the answer:** splitting, unrolling and reversing paths, moving filters,
    expanding label expressions, wrapping a part in NEXT, adding what is always true or never used. Others change
    it in a known way: partitioning a filter three ways (TLP), also under DISTINCT, GROUP BY and aggregates, or
    dropping a LIMIT or a conjunct, which may only add rows.
  - **Indexes and constraints:** queries are asked again with every property indexed and ids unique.
  - **Writes:** a multi-step change is compared by a digest of the whole graph. It must be invisible to other
    sessions, disappear on rollback, and leave no edge without its nodes.

  These run on every engine with `metamorphic: true`, including Neo4j, which then gets its own section in
  the report. They also cover queries the reference can't express.
- **Plan guidance.** graphfuzz reads EXPLAIN plans. Features whose queries get plans it has not seen are used more.
  Rewrites that the planner turns back into the original query are run less.
- **Reduction.** A failure's query is reduced, then the data and schema by delta debugging, then the query once
  more, as long as it fails the same way. What is left is usually a query of one line on a handful of nodes, written
  as a script to paste. Bugs are told apart by the oracle and the shape of the reduced query. One root cause can
  still show up under a few ids.
- **Normalized results.** Numbers are rounded to seven digits, dates printed as `YYYY-MM-DD`, and datetimes as
  UTC `YYYY-MM-DDTHH:MM:SS`. Nodes, relationships and paths are compared by their labels and properties.
- **Isolation.** Embedded engines run in crash-isolated workers, so a segfault is a finding and doesn't stop the
  run. Data changes are rolled back.

## Grammar coverage

`grammars/` holds the official ANTLR grammars:

- OpenGQL's `GQL.g4` for ISO/IEC 39075;
- openCypher 9's `Cypher.g4` (M23).

graphfuzz reads these grammars itself and tries every choice they offer:

- each alternative of each rule;
- each optional element, both present and absent;
- each repetition 0, 1 and 2 times;
- with `coverage: pairs`, each pair of alternatives.

Each choice gets the shortest well-typed sentence that makes it. graphfuzz also runs the same sentence without
that choice, as a baseline. A failure counts against the choice only when the baseline doesn't fail the same
way.

```sh
./target/release/graphfuzz sentences --config config.yml --grammar gql --count 30
./target/release/graphfuzz grammar --config config.yml    # writes grammar.md and grammar.jsonl
```

## Engines

Each engine in `config.yml` is a **connector**, which says how to reach it, plus a **dialect**, which says how
to write queries for it.

| connector | engine | data changes |
|---|---|---|
| `duckgql` | DuckGQL, through the linked libduckdb (cargo feature, on by default) | rolled back |
| `ladybug` | Ladybug, through the `lbug` crate (cargo feature `ladybug`) | rolled back |
| `neo4j_http` | Neo4j's HTTP Query API | rolled back |
| `bolt` | Neo4j or Memgraph, over Bolt | rolled back |
| `falkordb` | FalkorDB, over the Redis protocol | run on a copy of the graph |
| `age` | Apache AGE, through Postgres (cargo feature `age`) | rolled back |
| `spanner` | Spanner Graph or its emulator, over REST | skipped |
| `opencypher_http` | form-encoded openCypher over HTTP, like Amazon Neptune's `/openCypher` | skipped |

To add an openCypher endpoint, add a config entry. A new dialect is a new profile file, and a new protocol is
one `Engine` implementation in `src/engine.rs`. Engines whose connector isn't compiled in are skipped, with a
note. If `password` is left out of `config.yml`, it's read from `NEO4J_PASSWORD`.

`config.yml` has an entry, disabled, for each of these, with the `docker run` line to try it. Loading the fixture
deletes the database's data, so a Cypher server needs `allow_wipe: true`. Neptune's profile was written from its
documentation and has not been run against a cluster.

## Known bugs and CI

`run --corpus DIR` saves each bug as `DIR/<id>.json`, with its small graph, and as a `.gql` script. `replay` runs
them all again; it takes about a second for a dozen bugs.

```sh
graphfuzz run --budget 10m --corpus corpus                    # fuzz for ten minutes, a new schema every round
graphfuzz run --budget 10m --baseline corpus                  # exits 3 only if it finds something else
graphfuzz replay --corpus corpus --update                     # records which bugs are fixed
```

A bug marked fixed that fails again is a regression, for `replay` and for a run with that baseline. The exit code is 0
when nothing is new, 3 when something is, and 1 when graphfuzz itself failed.

A failure found too late to be reduced has no reliable id. The report lists such failures on their own, and they don't
fail the run. A run on a budget also skips queries with too many matches to judge, such as unbounded trails through a
clique. A run without `--budget` still tries them.

`--extra-queries FILE` puts your own queries through every oracle first: one per line, as GQL or as
`{"gql": "...", "cypher": "..."}`.

## Fuzzing a change

`diff-fuzz` aims ten minutes of fuzzing at one change of an engine:

```sh
uv tool install graphifyy                                     # optional: Graphify, for the code graph
graphfuzz diff-fuzz --repo ~/my-engine --base origin/main     # writes comment.md and plan.json
```

1. It finds the functions that the changed lines are in. [Graphify](https://github.com/Graphify-Labs/graphify) maps
   the engine's source, on your machine and without a model, and graphfuzz follows the calls to see what those
   functions are reached from.
2. It asks Claude once which features to use most, and for 15 to 20 queries that might break. The prompt has the
   functions, their callers and the most telling hunks: about 10,000 tokens at most, however large the change is.
3. It replays the corpus, checks those queries with every oracle, and fuzzes with that focus.
4. It writes the new bugs, reduced, as a comment for the pull request.

The model only aims; every bug reported is one that an oracle confirmed. A change of nothing but tests or documents
asks no model. When `seed: random` is used and `--seed` is omitted, `diff-fuzz` derives the seed from the diff, so
the same change keeps its graph and is not asked about twice as long as the output directory is kept.

**With an agent you already use.** `--agent` asks a coding agent on your machine, over the
[Agent Client Protocol](https://agentclientprotocol.com), with the login and plan it has. No API key is needed:

```sh
graphfuzz diff-fuzz --repo ~/my-engine --agent claude         # Claude Code, through its ACP adapter (npx)
graphfuzz diff-fuzz --repo ~/my-engine --agent codex          # Codex, through its ACP adapter (npx)
graphfuzz diff-fuzz --repo ~/my-engine --agent antigravity    # Google Antigravity, through `agy acp`
graphfuzz diff-fuzz --repo ~/my-engine --agent "gemini --acp" # any other ACP server, by its command
```

`--model` picks one of the agent's models. The agent only reads the prompt: it starts in an empty directory, in a mode
that asks before acting, every request is refused, and its answer is dropped if it uses a tool. The changed code goes
to that agent's provider.

**With the Claude API.** To sign in, run `ant auth login` or set `ANTHROPIC_API_KEY`. `--no-llm` picks the features by the names in the changed
code and its callers. `--llm-command` asks another model, `--model` another Claude model, and `--code-graph` takes a
`graph.json` you already have. If Claude declines a request, the API passes it to another Claude model (server-side
refusal fallbacks).

As a GitHub Action, on `pull_request`:

```yaml
permissions: {contents: read, pull-requests: write}
steps:
  - uses: actions/checkout@v4
    with: {fetch-depth: 0}
  # build and start your engine here
  - uses: rahul-iyer/graphfuzz@main
    with:
      config: graphfuzz.yml                  # your engine under test
      corpus: graphfuzz-corpus
      anthropic-api-key: ${{ secrets.ANTHROPIC_API_KEY }}
```

## For coding agents

`graphfuzz mcp` is an MCP server on stdin and stdout:

```sh
claude mcp add graphfuzz -- /path/to/graphfuzz mcp --config /path/to/config.yml
```

| tool | what it does |
|---|---|
| `describe` | the feature names, and the graph of a seed |
| `check_query` | one query on every engine, through every oracle |
| `fuzz_focus` | fuzzes chosen features for a limited time; one minute unless told otherwise |
| `replay_corpus` | runs the saved bugs again |

`run`, `check`, `replay` and `diff-fuzz` print the same results with `--json`.

## Commands

```sh
graphfuzz run      --config config.yml [--seed N]                    # fuzz; writes report.md and results.jsonl
graphfuzz repro    --config config.yml --gql "..." [--seed N]        # one query on every engine
graphfuzz generate --config config.yml --dialect opencypher --count 20 --tags
graphfuzz check    --gql "..." [--seed N]                            # one query through every oracle
graphfuzz replay   --corpus corpus                                   # the saved bugs again
graphfuzz diff-fuzz --repo DIR --base origin/main                    # fuzz what a change touches
graphfuzz scorecard runs/latest                                      # features by engine: right, wrong, rejected
graphfuzz mcp                                                        # tools for a coding agent
graphfuzz features                                                   # feature and group names for config.yml
```

`config.yml` documents every setting: the seed, schema, engines and phases, the weights per feature and per
group, `focus`, `disable`, and the checks.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --no-default-features      # needs no engine
```

CI can't build DuckGQL. Instead, it runs the checks above without the embedded engines, with the `claude` and `age`
features, and with Ladybug. Then it runs a short fuzzing session of Ladybug against Neo4j. See
[CONTRIBUTING.md](CONTRIBUTING.md).

## License

graphfuzz is licensed under either the [Apache License, Version 2.0](LICENSE-APACHE) or the
[MIT license](LICENSE-MIT), at your option. The bundled grammars are Apache-2.0; see [NOTICE](NOTICE).

Cypher and Neo4j are trademarks of Neo4j, Inc. graphfuzz isn't affiliated with Neo4j or the openCypher project.
