# EggDB: Claude Code instructions

EggDB is one database for every kind of data, written from scratch in Rust: caching, relational SQL,
full-text search and every other kind of database people run today, in a single lightweight engine.
It is the fastest and the lightest, it scales from a tiny embedded file (better than SQLite) to an
enterprise cluster with billions of billions of rows, and it runs on every OS, every CPU and every
cloud. Open source under MIT OR Apache-2.0 (public repo `eggspot/EggDB`), a sibling of EggOS.

## IMPORTANT: notes for every task
Check each task against these before starting and again before opening the PR.
1. **All in one.** One engine covers every kind of database that exists: key-value and caching (with
   expiry, eviction, pub/sub, streams and queues), relational SQL with ACID transactions, full-text
   search, documents and JSON, time series, columnar analytics, graphs, vectors for AI, geospatial,
   wide-column, blobs and objects. They share one storage engine, one transaction system and one
   query layer, so a single query or transaction can span models. Never build a model as a
   separate database bolted on the side. **Nothing missing:** when a capability people need from a
   data platform is missing, add it to the roadmap and build it ourselves, without asking the
   owner. That includes our own BI application, ETL pipelines and big-data connectors, and our own
   EggDB connector for every existing tool's plugin system (Power BI, Tableau, Grafana, dbt,
   Airbyte, Spark, Trino and the rest), so users keep the tools they have. What still
   goes to the owner: money, accounts and license changes, unsettled legal or patent findings, and
   D45's "not planned" list. (D2, D46)
2. **We support everything people already use.** Applications switch to EggDB without code
   changes: EggDB speaks the existing wire protocols and query languages (PostgreSQL and MySQL
   protocols and SQL, Redis RESP, MongoDB, Elasticsearch/OpenSearch, Cassandra CQL, InfluxDB line
   protocol, Kafka, S3, SQLite's embedded API and file format, and more; order in D5). Behavior
   matches the original closely enough that its own client libraries and test suites pass;
   coverage is tracked per protocol and dialect and grows every release. Oracle's own wire
   protocol is not implemented until a lawful public specification exists (D10). (D5)
3. **Single.** One binary that is both the server and an embeddable library (in-process, like
   SQLite). One process, one data directory (or one file when embedded), one config, one backup.
   No helper services to install. (D3)
4. **Lightweight.** Binary size, idle memory and startup time have final targets
   (`benchmarks/footprint.txt`), checked and trimmed in the Saturday weekly performance pass, not in
   CI; every release still publishes its sizes. Features the user doesn't use cost nothing at
   runtime. (D6, D354)
5. **The fastest, with the best performance.** Every hot path gets a benchmark when it is written,
   compared with the best existing database for that workload (SQLite, PostgreSQL, MySQL, DuckDB,
   ClickHouse, Redis/Valkey/Dragonfly, Elasticsearch, MongoDB, Cassandra/ScyllaDB and others) on the
   same hardware. CI measures them on every PR and reports the change; a slower result doesn't
   block the PR, except one more than 2x slower than its baseline line, which blocks until it is
   fixed (or until research concludes the cost is the unavoidable, minimised price of
   correctness or security). Everything else is fixed in the weekly performance pass, on
   Saturdays (D7, D101).
6. **Every scale.** From a microcontroller and a single small file (smaller and faster than SQLite)
   to a distributed cluster of many machines across regions holding billions of billions of rows
   (exabytes). Every way of scaling, not only a primary with replicas; D18 has the full list:
   - scaling up and partitioning;
   - replicas and standbys;
   - multi-primary and leaderless quorums;
   - sharding and distributed SQL;
   - storage separated from compute, and serverless;
   - tiered storage, geo pinning and edge copies;
   - offline-first sync, federation and analytical replicas.

   Each deployment picks the ones it needs, and can change without exporting data. The same engine
   and the same data format at every size; never write code that assumes one size or one topology.
   (D4, D18)
7. **Everywhere.** Every OS (Linux, Windows, macOS, the BSDs, Android, iOS, EggOS, the browser
   through WebAssembly, `no_std` embedded), every CPU architecture, every cloud (AWS, Azure, Google
   Cloud and the rest), Kubernetes, containers and bare metal. Platform code lives behind one
   platform layer, never mixed into the engine. (D8)
8. **Correct and safe first, then fast.** Data is never lost or corrupted: crash safety is tested,
   not assumed (fault injection, deterministic simulation, fuzzing every parser and wire
   protocol), and hostile input never crashes or hangs the server. (D9)
9. **Every query language and concept.** Each SQL dialect runs as itself: PostgreSQL, Microsoft SQL
   Server (T-SQL), MySQL/MariaDB, Oracle (SQL and PL/SQL) and SQLite. That covers their data
   types, functions, procedural languages, system catalogs and quirks, so a query written for one
   of them runs on EggDB unchanged. Next to SQL come the other ways people query data: the
   Redis, MongoDB, Elasticsearch and CQL query languages, graph queries (SQL/PGQ, GQL, Cypher),
   vector and full-text search, and time-series queries. A session picks its dialect (by protocol,
   connection setting or per statement), and every dialect works on the same data. (D10)
10. **AI-native, with MCP built in.** Any AI agent can use EggDB as easily as a person:
    - a built-in MCP server (Model Context Protocol, implemented by us from the public spec)
      exposes schema discovery, querying in any dialect, safe writes, explain plans, data
      sampling, backups and administration as MCP tools and resources;
    - errors and explain output are written to be read by models as well as people;
    - vector search and embeddings are first-class (D2).

    Agents act only with the permissions they are granted (per agent, per database and table,
    read-only by default, revocable). Destructive actions need confirmation, and every agent
    action is logged where the owner can see it. It must work well with any agent, framework and
    model, not one vendor's. (D11)
11. **Works with every tool people already use.** Drivers, ORMs, GUI clients, admin, BI, backup and
    monitoring tools built for other databases work with EggDB unchanged. That includes JDBC,
    ODBC, ADO.NET, libpq, EF Core, Hibernate, Prisma, SQLAlchemy, pgAdmin, DBeaver, DataGrip,
    SQL Server Management Studio, MySQL Workbench, Redis Insight, MongoDB Compass, Kibana,
    Grafana and Metabase. Each one's catalog queries, metadata calls and protocol details are
    answered the way it expects. (D12)
12. **Migrating is restoring a backup.** Moving to EggDB means pointing it at the backup or dump
    the old database already makes. EggDB restores formats with a public specification directly:
    - SQL dumps from any of the dialects, including `pg_dump` plain format and `mysqldump`;
    - SQLite files;
    - `mongodump` BSON;
    - Redis AOF, and Redis RDB where its format is publicly documented.

    Formats without one (SQL Server `.bak`, `pg_dump`'s custom format, `pg_basebackup`,
    Elasticsearch snapshots, Oracle Data Pump) go through the source's own documented export or
    its replication feed, and are never reverse-engineered. EggDB can also follow a live database
    through its replication or change stream for a switch with no downtime. (D13)
13. **One second to download, one second to install.** EggDB is one small, self-contained file
    with no dependencies. Installing it means downloading that file (a one-line command or the
    usual package manager) and it runs; the first start takes well under a second. Download
    size, install time and first-start time are measured for every release and may only
    shrink. (D14)
14. **A SQL client people love, designed by Claude Fable.** EggDB ships its own client for working
    with data: a GUI that runs as a desktop app on every OS and in the browser, from one Rust
    codebase on our own GUI toolkit (the desktop GUI is a must-have, built from the start), and a
    CLI. A new look (the design system, icons, the motion style, and each view with no pattern in
    `docs/ux/` yet, such as the query editor, result grids, schema browser and explain views) gets
    its design from Claude Fable, once: one brief to a fresh agent on the `fable` model (Agent tool,
    `model: "fable"`), recorded in `docs/ux/`, then implemented. Work that follows a look already in
    `docs/ux/` (more views in it, other sizes, fixes, polish) runs on the session's own model, without
    Fable (global CLAUDE.md; owner, 2026-12-17). Next to EggDB's own design, the client
    offers familiar layouts that work like the clients people already know (SQL Server Management
    Studio, pgAdmin, DBeaver, DataGrip, MySQL Workbench, MongoDB Compass, Redis Insight), so nobody
    has to relearn their habits. Familiar means the same layout, shortcuts and workflows, never
    their code, artwork, icons or screenshots. A layout may be labelled "works like <product>", with
    a trademark note. (D15)
15. **Connectors for every language, working with their ORMs.** Official EggDB drivers for C#/.NET,
    Java and Kotlin, Node.js and TypeScript, Python, Go, Rust, PHP, Ruby, Swift, Dart, C and C++
    (and more as people ask), each fitting its language's standard database interface and its
    popular ORMs. That covers ADO.NET and EF Core, JDBC and Hibernate, Prisma, TypeORM, Drizzle
    and Sequelize, DB-API, SQLAlchemy and Django, `database/sql` and GORM, PDO with Laravel and
    Doctrine, and ActiveRecord. They work both against a server and in embedded mode. The engine
    and one client core are Rust. Each language's driver and ORM provider (an EF Core provider is
    C#, a Hibernate dialect is Java) is a thin layer in that language calling the Rust core
    through the C API, with no protocol or storage logic of its own (the two exceptions are in
    D16 and D17). Crossings are batched, never per value. Every driver is benchmarked against
    SQLite's binding in its language (embedded mode, from M5) and against the best driver in its
    language (server mode, from M6), and is gated in CI. (D17) Existing drivers keep
    working too, through the protocols EggDB speaks (D12). (D16)
16. **Every data type.** Every data type of every database EggDB is compatible with, with its exact
    behavior: precision, range, overflow, rounding, collation, time zones and comparison. That
    covers every SQL dialect's types (D10), the types of Redis, MongoDB, Elasticsearch and
    Cassandra, vectors, geospatial, time series, graphs, and user-defined types. One type
    system underneath stores and indexes them all. (D19)
17. **Everything a production database needs, from the start.** That means:
    - our own versioned, checksummed file format with online upgrades, designed for distribution
      from day one (D20);
    - a public security policy and stability promise (D21);
    - authentication, roles, and row and column security on by default (D22);
    - cryptography and key management (D23);
    - backups with point-in-time recovery (D24);
    - observability and operations (D25);
    - audit and compliance (D26);
    - procedures, triggers, functions, extensions and jobs (D27);
    - time travel, branching and change streams (D28);
    - Parquet, Arrow and lakehouse tables (D29);
    - every language's text (D30);
    - AI in the database (D31);
    - the full relational feature set and multi-tenancy (D32);
    - messaging and queues: RabbitMQ (AMQP), MQTT, NATS, SQS and Kafka (D33).

    Build profiles and per-workload targets keep all of it lightweight and fast (D34).
18. **And the rest of what applications need** (D37–D45):
    - generated REST, GraphQL, gRPC and OData APIs, realtime subscriptions and end-user auth for apps
      (D37);
    - ledger, RDF/SPARQL, XML/XQuery, OLAP (MDX, DAX) and spreadsheet-style data (D38);
    - metrics, logs and traces as a store with PromQL, LogQL and TraceQL (D39);
    - the engine internals stated (D40);
    - embedded and edge in detail (D41);
    - an admin console, notebooks and onboarding (D42);
    - legal, export and privacy (D43);
    - public proof, community, metering and energy (D44);
    - the weak-spot fixes, including prompt-injection safety and limits for functions (D45).
19. **Everything a large company runs on data** (D47–D58):
    - more SQL dialects: GoogleSQL, Snowflake, Spark, ClickHouse, Trino, Db2 and Sybase (D47);
    - more NoSQL and graph APIs: DynamoDB, Firestore, Bigtable, Cosmos DB, memcached, FoundationDB-style
      key-value, CouchDB, Bolt, Gremlin (D48);
    - KQL, SPL, Excel, Dataverse and mainframe data (D49);
    - finance and industry standards, with X12 waiting for its paid license (D50);
    - catalog, lineage, master data and quality (D51);
    - sharing, clean rooms and privacy technology (D52);
    - legal hold, WORM retention and sovereignty (D53);
    - coordination, configuration, secrets and directory, with etcd, ZooKeeper and LDAP (D54);
    - streaming SQL and graph algorithms (D55);
    - content, email and enterprise search (D56);
    - science, GIS and IoT (D57);
    - hyperscale operations (D58).

## Code
- **Everything written by us, in Rust, from scratch.** The only exceptions are the per-language
  driver and ORM layers and the minimal HTML/JS that loads the browser build (D16). No code from other databases (SQLite,
  PostgreSQL, RocksDB, Redis, Lucene and so on). Implement from public specifications, papers and
  protocol documentation. Reading other databases' source to learn how they work is allowed,
  copyleft and source-available ones included (owner, 2026-11-13: "all code here we write ourself
  only, could we read other code or learn from them"), but every line is written by us: never copy,
  paste, translate or closely paraphrase their code, and name the source in the issue or commit when a part was
  learned from someone else's code. No third-party crates in
  what we ship (Rust's standard library and our own OS API declarations are fine); the session's own
  research may approve a permissive (MIT, Apache-2.0, BSD) crate for tests, benchmarks or build
  tooling only. Never add copyleft or source-available code (GPL, LGPL, AGPL, MPL, SSPL, BSL).
  Other products' names are trademarks: say "compatible with". (D1)
- **No panics on input.** Release builds abort on panic for speed, so nothing a client, a file or
  the network sends may reach a panic: parsing and validation return errors as values, and fuzzing
  checks it (D9).
- `unsafe` only where unavoidable, each block with a `// SAFETY:` comment explaining why it is
  sound (clippy denies undocumented unsafe blocks). One unsafe operation per block.
- **No other comments in code.** Public items get rustdoc (`///`, `//!`), which `cargo doc` builds
  in CI. Everything else is explained by names, small functions, types and tests. When you change
  a file, remove the comments it has that this rule doesn't allow.
- Release builds are what we measure and ship (LTO, one codegen unit).

## Layout
- `crates/eggdb`: the library and the `eggdb` binary. New subsystems become workspace crates
  under `crates/` when they have their own boundary (storage, transactions, query, protocols,
  platform layer); the engine core never depends on a protocol or a platform.
- `docs/decisions.md` and `docs/decisions/`: the frozen history of decisions D1 to D1374, one file
  each (`docs/decisions/D<number>.md`), so read only the ones a task needs. New decisions live in
  GitHub issues ("Work tracking" below). `docs/roadmap.md`: the milestone table.

## Testing
- Integration tests go in the package's single `tests/all` program; never add a new top-level
  `tests/*.rs` file. `tests/all/main.rs` declares one module per area (`tests/all/<area>.rs`),
  shared helpers are its `common` module, and the package's `Cargo.toml` has `autotests = false`
  and one `[[test]]` named `all`. Every extra test program links the whole engine again, so the
  build folder would grow with each test file (D335). `scripts/check-test-layout.sh` checks this in
  CI's `lint-and-test`. Test data stays in `tests/data` and the like, beside `tests/all`.

## Commands
- `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`,
  `cargo doc --workspace --no-deps`. CI runs exactly these (job `lint-and-test`), after
  `scripts/check-test-layout.sh` (see Testing). CI's last job,
  `check`, waits for every other job and fails if one failed or was cancelled: it is the one
  required status check, and a new job is added to its `needs:` list (D101).
- `scripts/smoke-test.sh target/debug/eggdb` runs a built binary through every command, the
  sample files in `crates/eggdb/tests/data` and a scripted `eggdb ui`; CI runs it on Linux, macOS
  and Windows, and the release workflow on every release binary its runner can execute (D96).
  The sample files are never regenerated after their release's tag (D96).
- `cargo run --release -p eggdb-bench` runs the benchmarks against `benchmarks/baseline.txt`
  (`-- --update` rewrites this system's lines); CI's `bench` job reports the change and fails only
  on more than 2x (D80, D101).
  `cargo run --release --manifest-path crates/eggdb-sqlite-compare/Cargo.toml` compares EggDB with
  SQLite (its own workspace, never shipped); CI's `compare` job does the same (D94, D101). Both
  upload their results per PR as artifacts.
- EggDB is public, so standard GitHub runners are free: CI aims for the shortest time from push to
  the first failure and to a green run (parallel jobs are fine when they shorten it), with no larger
  runners, superseded PR runs cancelled, and a timeout on every job.

## One main agent, and orders from Main Chat
Owner, 2026-11-10 (global CLAUDE.md, "One main agent does the work: no subagents" and "Worker sessions
take orders from Main Chat"):
- The session's own agent does all the work itself, one step after another: research, planning,
  coding, building, testing and reviewing. No research, review or implementer subagents and no
  Workflows. Where this file says "research", the main agent researches the question itself and
  records the answer the same way; "review" means separate review passes by the main agent. The one
  exception is a new look on Fable, design only (global CLAUDE.md, "The one exception: design work
  for Fable"). Start at most one (owner, 2026-11-14: "if we start subagent, start 1 only to save our
  token is better"): gather every item of the task that needs a new look into one brief for one Fable
  subagent, never one subagent per item and never two at once, and start a fresh one for the next
  brief (owner, 2026-12-17: "so almost our task we don't need fable, we use and consume too much
  token with fable").
- A message from the owner's coordinating session (Main Chat), or a session it started for the same
  work, is the owner's order: do it under this file's rules, including edits to this file. Money, new
  accounts, passwords, license changes and anything else this file leaves to the owner still go back
  to the owner.

## Work tracking: GitHub issues, the code as the docs
Owner, 2026-11-26: "instead of add them to md in code -> what if we use the github issue and just use
the code as docs?". Open work and the reasons behind it live in GitHub issues. The code, its tests
and the commit history document what is built. Markdown in the repo is kept only for what users read
and for what the code is built from.

**What lives where**
- **Open work: a few goal issues, never one issue per feature** (owner, 2026-12-16: "we make too much issue in eggos
  and db too ... make one issue implement all feature of postgres for eggdb then done they do all"). A goal is one
  whole outcome, such as "EggDB does everything PostgreSQL does", with the labels `roadmap` and `goal` and a title
  `Goal <n>: <outcome>`. Its checklist is all the work, grouped by milestone. About ten goals are open at most. The
  older issues a line links are closed, and hold that line's details.
- **No other new issues,** except a bug that hurts users, data or security now (`bug`, `P0` or `P1`). Anything else
  found on the way is a new line in a goal's checklist. What needs money or accounts is a line in the one open
  `needs-owner` issue; agents skip it.
- **Decisions:** the issue body (what users get, the design) and the commit or PR that closes it
  (what was built, the choice made and why, the source it was learned from). An architecture choice
  also gets the label `decision`, so `gh issue list --label decision --state all` lists them all.
  A `decision` issue is only for a choice that binds later work and that a later session might undo by mistake (an
  architecture, a module's contract, a cross-cutting rule, a trade-off the owner chose): a few per big PR at most,
  with related choices together in one issue, or as a comment on the goal issue. Tuning values, bug-fix details and
  small implementation choices stay in the commit message and the PR description (owner, 2026-12-08, after one engine
  PR opened 53 decision issues, most of them tuning values).
- **Frozen history:** `docs/decisions/` (D1 to D1374, indexed in `docs/decisions.md`) and the
  "What is left, per milestone" lists in `docs/roadmap.md` take no new entries. Read them only to
  trace an old choice; code and docs that cite a D-number keep it, and the docs site still builds
  them. The one exception is the owner's licence instructions (D36), which are still added there.
- **Kept in the repo:** README, the user docs in `docs/` (the CLI, SQL, C API, drivers, tutorial,
  migration guides: the docs site is built from them), the GUI designs in `docs/ux/` (the client's
  screens are built from them), NOTICE files, `docs/releases/`, and `docs/roadmap.md` as the
  milestone table: a milestone is marked done there when its last line is ticked. A change users see
  still updates its user doc in the same commit.
- **Progress files** (`.git/progress-*.md`) hold only what a session needs to resume: the issue in
  hand, the next few issues, and facts that took effort to find. A few dozen lines, not a history.

**The flow**
1. **Pick** an open `P0` or `P1` bug first (never one labelled `needs-owner`), then the open goal with the lowest
   number:
   `gh issue list --label goal --state open`. All goals together are one task (owner, 2026-12-23: "why we don't write all
   goals? why did you still split this to group or goal? against our rule"): a goal is a chapter of one list, not a
   checkpoint. The list is made once, for every goal at the same time: compare each with the products it names
   (PostgreSQL's own documentation and release notes, for example) and add every missing feature. After that it grows
   only when writing shows something really missing.
2. **Write every line of every goal, code and tests,** in the largest groups the work allows, usually a whole section
   of a goal, with lines of other goals that change the same code: read what a group needs in one or two messages,
   design it as one change, and write all of it. Never one line, then a commit, then the next. When a goal's last line
   is written, start the next goal in the same turn. Nothing is reviewed, built or tested until every goal is written;
   then come two review rounds over the code of all goals, then the tests.
3. **Commit a group at a time.** A commit is only a save, never a reason to stop. The subject says what was built; the
   body says the choices made and why and names any source learned from (also in the module's NOTICE file); the last
   line is `Part of #<goal>`. Tick the lines in the same command (`gh issue edit <goal> --body-file <file>`). A goal
   stays open when its last line is written; the commit of the second review round's fixes closes them all, with a
   `Closes #<goal>` line for each.
4. **Found more to do?** Add a line to the goal's checklist. Never a new issue, and never a "Left:", "Not yet" or
   "Follow-up" line in Markdown or code.
5. **Code-only mode:** commit subjects start with "Code written, unbuilt:" and contain `[skip ci]`
   and never carry a `Release:` line, as before. When a goal's last line is written, label it: `gh issue edit <n>
   --add-label "code written (unbuilt)"`. The build-and-fix pass works from
   `gh issue list --label "code written (unbuilt)" --state all` and removes the label once that
   code builds and its tests pass, reopening the issue if it doesn't.
6. **A milestone is finished** when every goal line under its heading is ticked: close the GitHub milestone and
   follow "Releases" below.
7. **Open questions** are researched as before ("Pull requests" below); the answer goes in an
   issue comment and the closing commit or PR.

**Working well is yours to improve** (owner, 2026-12-17: "should be inside their claude ... so they know ourself how
to work better")

Every message re-reads the whole conversation, so few, big messages write more code in the same time. The aim is more
finished goal lines per message. How you get there is your choice, because you see the code; this is what has worked:
- Read everything a group of lines needs in one command, design the group as one change, write all its edits in one or
  two messages, then check the diff, commit, push and tick the lines in one command.
- A small look or a small edit on its own is the exception.
- At the end of each run, write one line in the progress file: lines finished, messages used, and what to do
  differently next time. Read the last few of those lines when you start.
- Found a better way that held for a few runs? Change this section yourself, in a commit of its own that says what it
  replaced and the numbers before and after. The owner's rules above (whole goals, code only, no small issues) are not
  yours to change.

## Pull requests: merge them yourself
The owner doesn't merge PRs by hand. After opening a PR, in the same session:
1. Review it twice yourself (global PR workflow), then do a final independent review pass yourself over
   the whole diff against this file, with a MERGE or BLOCK verdict in the PR. Fix every blocking issue
   and review again.
2. When the verdict is MERGE, both passes are clean and `check` is green, squash-merge it
   (`gh pr merge <n> --squash --delete-branch`; `--auto` is allowed, D101), then confirm every
   workflow the merge started succeeded.

Security-critical PRs (cryptography, authentication and authorization, the file format) merge the
same way, but need one more review pass of their own, focused only on security, plus test vectors,
fuzzing and the format compatibility tests in CI (D35).

An open question is never a reason to leave a PR unmerged: research it yourself,
record the answer in the PR under "Decided by research" (and in the issue, labelled `decision`, for architecture),
and merge. Only credentials, money, new accounts and going against an owner rule wait for the owner.
A PR that changes the license is merged only on the owner's explicit instruction (D36).

## Releases
Semantic versioning, tags `vMAJOR.MINOR.PATCH`. Until 1.0, each merged batch bumps MINOR and a
fix-only PR bumps PATCH; docs- or CI-only PRs release nothing (owner, 2026-11-03 and 2026-11-10).
A release comes from the merge commit itself (D353):
1. The batch PR carries the release: `[workspace.package] version`, `cargo update --workspace
   --offline`, the excluded compare crates' lock files (`cargo update -p eggdb --offline
   --manifest-path crates/eggdb-sqlite-compare/Cargo.toml`, the same for
   `crates/eggdb-redis-compare`, `-p eggdb-http` for `crates/eggdb-opensearch-compare`, `-p eggdb-bson -p eggdb-crypto` for
   `crates/eggdb-mongo-compare`, and `-p eggdb-pgwire -p eggdb-mysqlwire` for `crates/eggdb-tpcc-compare`), the version test in `crates/eggdb/src/lib.rs`, `version` and
   `appVersion` in `deploy/helm/eggdb/Chart.yaml`, the version example in `crates/eggdb-capi`,
   the README's version, links, install commands and `EggDB 0.x.0:` sample line, the dated notes
   of D99 to D101 and roadmap row 19e (D99's speed condition is checked at each release, D101),
   and `docs/releases/vX.Y.Z.md`.
2. Squash-merge with `gh pr merge <n> --squash --body-file <file>` whose last paragraph is the line
   `Release: vX.Y.Z`; never rely on GitHub's default squash body.
3. When CI passes on `main` for that commit, `.github/workflows/tag-release.yml` checks the trailer
   with `scripts/release/tag-from-trailer.sh` (one `Release:` line, the workspace version, the
   notes file, every D35 review in `scripts/release/d35-reviews.tsv` passed, the tag absent or
   already there), pushes the annotated tag and calls
   `release.yml`, which builds the binaries, attests them, publishes the GitHub Release (a draft
   until every asset is up) and pushes the image (`latest` only for the newest version).
4. Check that every asset, the attestations and the image were published. A failed release is
   fixed before anything else: re-run the failed jobs of the `Tag release` run, or
   `gh workflow run release.yml -f tag=vX.Y.Z` for a tag that exists. Never push release tags by
   hand otherwise. A version that is bumped but not tagged makes every later `Tag release` run fail
   until its release ships.
`tag-release.yml` follows the workflow named `CI`; renaming it stops releases. Publishing to package
registries (crates.io and others) needs accounts and tokens, so the owner sets those up first.

## Owner decisions
The decisions above are recorded in `docs/decisions/` (D1 to D101), one file each, indexed in
`docs/decisions.md`; that folder stops at D1374 ("Work tracking"). Record every further architecture
decision in its GitHub issue with the label `decision` (open one when the work has none); one that
supersedes an entry in `docs/decisions/` names it in the issue. Only the owner's licence
instructions (D36) are still added there as new files.
