# The `eggdb` command

`eggdb` works with an EggDB database file from a shell, a script or an AI agent: create a file,
store, read and remove values, list entries in key order, check the file's health, see its
statistics, export it to a text file that another database imports, restore another database's
dump into it, run SQL on it in the PostgreSQL, MySQL, SQLite, Oracle or SQL Server dialect, and
serve it to PostgreSQL, MySQL and SQL Server clients with `eggdb serve`. Every other command opens the file in its own
process, like `sqlite3`. The design behind every choice here is
[ux/cli.md](ux/cli.md) (D15, D90, D93); the embedded Rust API is [embedded.md](embedded.md).
Installing it is downloading one file: see the README, "Install".

## Quickstart

```sh
eggdb create app.db
eggdb put app.db user:1 Ada
eggdb put app.db user:2 Grace
eggdb get app.db user:1                      # Ada
eggdb scan app.db --prefix user:             # user:1  Ada / user:2  Grace
cat photo.jpg | eggdb put app.db photo       # any bytes, up to 1 GiB
eggdb get app.db photo > copy.jpg            # bytes back, exactly
eggdb scan app.db --format json | jq .key    # for scripts and agents
eggdb check app.db                           # "ok: every page passed its checksum …"
eggdb stats app.db
eggdb ui app.db                              # browse it full screen; q quits
eggdb backup app.db app.bak                  # a consistent copy, while others read
eggdb compact app.db                         # give free and leaked pages back to the disk
eggdb export app.db backup.jsonl             # every entry, as JSON lines
eggdb import --create copy.db backup.jsonl   # and back, into a new file
eggdb sql app.db -c "CREATE TABLE users (id integer PRIMARY KEY, name text)"
eggdb sql app.db -c "SELECT name FROM users WHERE id = 1"
```

## Commands

```
eggdb <command> <file> [arguments] [options]
```

| Command | Opens the file | Does |
|---------|----------------|------|
| `create <file>` | creates it; fails if anything is at the path | makes an empty database; `--page-size <bytes>` picks a power of two from 4k to 64k (4k by default) |
| `put <file> <key> [<value>]` | for writing | stores the value under the key and commits, replacing any earlier value |
| `get <file> <key>` | read-only | prints the value, or exits 1 |
| `del <file> <key>` | for writing | removes the key and commits; exits 1 if it was not there. `delete` is the same command |
| `scan <file>` | read-only | prints entries in key order (options below) |
| `ttl <file> <key>` | read-only | prints how long the key still lives, or `never`; exits 1 if it is not there |
| `expire <file> <key> <time>` | for writing | gives the key a time to live (`30s`, `5m`, `1h30m`, `7d`, `1500ms`); exits 1 if it is not there |
| `persist <file> <key>` | for writing | removes the key's time to live; exits 1 if it is not there |
| `incr <file> <key> [<n>]`, `decr …` | for writing | adds `n` (1) to the counter under the key, or subtracts it, and prints the new value |
| `cas <file> <key> (<expected> \| --if-absent) (<new> \| --delete)` | for writing | replaces the value only while it is `<expected>`; exits 1 when it is not |
| `check <file>` | read-only | reads every page and reports the file's health |
| `stats <file>` | read-only | the page size, pages, file size, last commit and log, without reading a page |
| `backup <file> <copy>` | read-only | writes a copy of the last commit to the new file `<copy>`, while other readers keep working (below); given a directory, archives a timestamped, verified copy into it and records it in its `manifest.jsonl`, and `eggdb restore <new> <directory> [--at <time>]` restores the newest copy taken at or before the time (or before a restore point named with `pg_create_restore_point`), then replays the change archive kept in `<directory>/changes` (written by `--archive-changes`, below) up to the last commit at or before the time, so the restore reaches any commit, not only a copy (D1019; from a bucket too, when `--archive-changes` ships there, #316), while `eggdb sql <directory> --at <time> -c ...` queries that copy read-only, in place (D208); given `s3://bucket[/prefix]`, archives the same verified copy into an S3-compatible bucket (the endpoint in `AWS_ENDPOINT_URL`, `http://` or `https://` (D920), the keys in `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`, the region in `AWS_REGION`) with its `manifest.jsonl` beside it (a copy of a database up to 1 GiB is built and checked in memory and uploaded with no staging file on disk, a larger one beside the file, D1100), and `eggdb restore <new> s3://... [--at <time>]` restores from there (D226), while `eggdb sql s3://... [--at <time>] -c ...` queries a read-only edge copy kept in a local cache under its SHA-256 (`EGGDB_EDGE_CACHE`, or `eggdb-edge` in the temporary directory), downloaded once (D227); with `--lock-days <n>`, each copy archived into the bucket is stored under S3 Object Lock in compliance mode for `n` days (1 to 36,500), so nobody can delete or overwrite it until then (the bucket needs Object Lock enabled; D919), and its manifest line too, in `manifest.d/`, which restores trust over `manifest.jsonl` (D1022); into a directory, `--lock-days <n>` makes each archived file read-only and, where the file system and the user's privileges allow, immutable (`chflags uchg`, `chattr +i`), records `locked_until` in the manifest, and `--keep` never removes a locked file before then (D1022); into a directory, `--differential` archives only the keys changed since the newest full copy there (a `.eggdelta` file restored on top of that copy), `--backup-key-file <file>` (64 hexadecimal digits) seals each archived file with AES-256-GCM (`.enc`; `restore` needs the same option), and `--keep <n>` keeps the newest `n` full copies and their differentials and removes the rest, `--keep-days <n>` those of the last `n` days (with both, a copy either keeps stays; the newest always does), each also removing the change archive segments no kept copy needs, in a directory and in a bucket (there also the whole archive of a machine that was replaced, once every kept copy is from the one restored after it), where a copy still under Object Lock is never removed (#316); given a served directory of `<name>.eggdb` databases as the file, archives each into its own subdirectory, several at once (D1020); a terminal shows the copy's progress on standard error (D1023); clients of `eggdb serve` back up with `BACKUP TO '<path>' [CLONE]` or T-SQL's `BACKUP DATABASE <name> TO DISK = '<path>'`, as a superuser (D1023); `--clone` makes the copy a copy-on-write clone where the file system can (APFS, Btrfs, XFS): instant and sharing the file's blocks until either side changes, so a clone serves as a branch of the database for development, tests and trial migrations; elsewhere, and for encrypted files, it is an ordinary copy, and the output says which (D1021); `--for-release <major.minor>` checks first that the copy opens in that earlier release and refuses with what it lacks otherwise, the downgrade path to the previous minor version: a copy always holds plain values and keeps LSM tables as B-tree tables (D1121) |
| `sqlite diff\|show\|restore\|copy <file> [other]` | read-only, `restore` and `copy` write the other file | SQLite's own tools on SQLite files (below) |
| `compact <file>` | read-only | rewrites the file without free or leaked pages and swaps it in atomically, while readers in other programs keep working (below) |
| `ui <file>` | yes (`--read-only`: no) | browse and edit keys and values full screen in the terminal (below) |
| `export <file> [<out> \| -]` | read-only | writes every entry to `<out>`, or stdout, as JSON lines (below); with `--table <name> --parquet <out>`, the table's rows as a Parquet file (D202), its pages compressed with `--parquet-compression gzip` or `zstd` (D734); with `--table <name> --arrow <out>`, as an Apache Arrow IPC stream that pyarrow, Polars and DuckDB read (D240), or as an Arrow IPC file when `<out>` ends in `.arrow` or `.feather` (D573); with `--table <name> --ndjson <out>`, one JSON object per line (D505); with `--table <name> --xlsx <out>`, an Excel workbook with a heading row (D506); with `--table <name> --avro <out>`, an Avro object container file (D509); with `--sql postgresql\|mysql\|sqlserver\|oracle\|sqlite`, the database as plain SQL in that dialect that the dialect's own client or `eggdb restore` loads: with `postgresql`, every object from one snapshot, in an order that loads (roles, schemas, types and domains, routines, operators, tables with their partitions, identity and generated columns, rows, indexes and constraints by name, views and materialized views, rules, triggers, policies, publications, comments, owners and grants), what another dialect made as `DO LANGUAGE <dialect>` scripts of its own statements ([sql.md](sql.md#scripts-of-another-dialect-in-postgresqls)), and the few things no statement can make as `-- not written:` lines the summary counts; with the other dialects every table (`CREATE TABLE`, multi-row `INSERT`, `CREATE INDEX`), with the views counted, not written; with `--dump`, one logical file of the whole database that `eggdb restore` loads: a first line `-- eggdb-dump 1, sql <n> bytes`, the PostgreSQL SQL dump of `--sql postgresql` in the next `<n>` bytes, then eggdb-jsonl version 2 lines of every collection and of the default key space's entries that are not SQL's (D899); `--with-statistics` adds to `--sql postgresql` and `--dump` what `ANALYZE` found about each table, so the restored database plans its queries as well at once; with `--table <name> --iceberg <directory>`, a new Apache Iceberg table (format version 1, unpartitioned, one Parquet data file, `file://` paths, a name mapping for readers) (D1003) |
| `import <file> [<in> \| -]` | for writing; `--create` makes it | loads an export from `<in>`, or stdin (below); with `--csv <file> --table <name>`, a CSV file into a SQL table; with `--parquet <file> --table <name>`, a Parquet file into a SQL table, created from the file's columns when it does not exist (D202); with `--arrow <file> --table <name>`, an Apache Arrow IPC stream or `.arrow` file, every record batch (D573); with `--ndjson <file> --table <name>`, one JSON object per line, columns in the order keys first appear and typed from their values (D505); with `--xlsx <file> --table <name>`, the first worksheet of an Excel workbook, its first row naming the columns (D506); with `--dbf <file> --table <name>`, a dBase or FoxPro table, its `.dbt` or `.fpt` memo file read from beside it (D507); with `--copybook <file> --ebcdic <file> --table <name>`, EBCDIC records laid out by a COBOL copybook (D508); with `--avro <file> --table <name>`, an Avro object container file (D509); with `--iceberg <table directory or metadata file> --table <name>`, the rows of an Apache Iceberg table's current snapshot (format versions 1 and 2, Parquet data files on the local file system, a table moved after writing read from its new place; row-level deletes refused) (D1002) |
| `sql <file> [-c <sql> \| <script> \| -]` | for writing (`--read-only`: no); `--create` makes it | runs SQL statements, PostgreSQL dialect, or MySQL's, SQLite's, Oracle's or SQL Server's (Transact-SQL) with `--dialect` (below, and [sql.md](sql.md)) |
| `explain <file> -c <sql>` | read-only | shows the plan for one statement, in its dialect's EXPLAIN form, without running it (below) |
| `table list\|show\|sample <file> [<table>]` | read-only | lists the tables and views, shows one in full, or prints its first rows (below) |
| `row list <file> <table>` | read-only | the rows of one table in the order they are stored, a page at a time with `--limit` and `--after` (below) |
| `serve <file>` | for writing (`--read-only`: no); `--create` makes it | serves the file to psql and PostgreSQL drivers, with `--mysql-listen` to the `mysql` client and MySQL drivers, and with `--tds-listen` to `sqlcmd` and SQL Server drivers over TDS; on a loopback address without TLS, on any address with TLS (below); given a directory, serves each `*.eggdb` file in it as a database named by its stem (`psql -d <name>`, D184), and `CREATE DATABASE` and `DROP DATABASE` add and remove such files while it runs (D270) |
| `shell <file>` | for writing (`--read-only`: no); `--create` makes it | an interactive prompt for the key-value commands and SQL, or a batch from `-c` or stdin (below) |
| `restore <file> [<dump.sql> \| -]` | for writing; `--create` makes it | restores a PostgreSQL dump in plain SQL form (`pg_dump`'s), or with `--dialect sqlserver` an SSMS or sqlpackage script, or with `--dialect oracle` a SQL*Plus-style script, or with `--dialect mysql` a `mysqldump` file, or a whole-database dump from `eggdb export --dump` (its SQL part, then its key-value entries; D899), into the file, with a report (below, and [migrate.md](migrate.md)) |
| `mcp <file>` | read-only, for each call; `--allow-write`: read-write for each `write_sql` call | serves the file to an AI agent over MCP on stdin and stdout, read-only unless `--allow-write` (below, and [mcp.md](mcp.md)) |
| `audit <file> [--verify]` | never: reads `<file>.mcp-audit.jsonl` | lists the calls AI agents made through `eggdb mcp` (below); `--verify` checks that every record links to the one before it by its SHA-256, so a record changed, removed or inserted since it was written is found (exit 3, `audit_changed`) (D231) |
| `collection list\|add\|delete\|move <file> [<name>] [<new-name>]` | read-only for `list`, for writing otherwise | lists, adds, deletes or renames the named key spaces in the file (below) |
| `help [<command>]` | | the help, or one command's help; `--help` and `-h` work after any command |
| `version` | | the version; also `--version` and `-V`; `--json` prints `{"version":…}` |

The command comes first and the file second; options may go anywhere after the command, and
`--` ends them, so `eggdb get app.db -- -k` reads the key `-k`.

**Only `create`, `put --create`, `import --create`, `sql --create`, `serve --create`, `shell --create` and `restore --create` make a database file.** A wrong path such
as `app.bd` is an error that says how to create the file, never a new empty database that later
reads as "empty".

**Read-only commands share the file.** `get`, `scan`, `check`, `stats`, `backup`, `compact`, `export`, `table`, `row`, `explain`, `sql --read-only`, `restore --dry-run` and `import --csv --dry-run` can run
together, and next to an application that has the file open read-only. A program that has it
open for writing keeps them out, and `put`, `del`, `import` and `sql` wait for nobody: they exit 5 at
once when the file is open anywhere (see "Exit codes"). That includes an AI agent's call through
`eggdb mcp`, which holds the file read-only for up to its time limit; the busy message says it
may be one.

**Collections.** `-C <name>` (`--collection <name>`) on `get`, `put`, `del`, `scan`, `export`,
`import`, `ttl`, `expire`, `persist`, `incr`, `decr` and `cas` makes the command work in that
collection instead of the default key space (see "Collections" below).

**Large values.** `put` sizes its page cache to the value, so any value up to 1 GiB works
without an option. `--cache <bytes>` sets the cache for any command (`--cache 64m`).

**A file another program has open.** Every command waits up to five seconds for the file when
another program has it open (an `eggdb mcp` call, another `eggdb` command), trying again every
few milliseconds, and exits 5 (busy) only when the file is still taken after that.
`--busy-timeout <ms>` sets the wait for any command (0 to 3,600,000; `--busy-timeout 0` fails at
once). Programs using the Rust API set it with `Options::busy_timeout` (D258).

**Compressing large values.** `--compress lz4|zstd|off` on `create`, `put`, `import`, `sql`,
`shell`, `serve`, `restore` and `follow` compresses values of 4 KiB or more that the command
writes, with EggDB's own LZ4 codec or its own Zstandard codec (slower, for cold data). The first
compressed value marks the file so older releases refuse it; reading needs no option. Programs
using the Rust API set it with `Options::value_compression` (D357).

## Keys and values

Every key, value and range argument is read by its first characters:

| You type | You get |
|----------|---------|
| `user:1` | the text as typed (UTF-8) |
| `0x48656c6c6f` | the bytes in hex: an even number of digits, either case |
| `@path/to/file` | the file's contents, exactly |
| `@-` | everything on stdin, exactly |
| `=text` | the text after the `=`, for text that starts with `0x`, `@` or `=` |

An empty argument (`""` or `=`) is zero bytes, a valid key and value. Scripts that handle
arbitrary text prefix every argument with `=`: `eggdb put app.db "=$key" "=$value"`.

`put` without a value reads it from stdin when stdin is not a terminal, so
`cat photo.jpg | eggdb put app.db photo` stores the photo. Bytes are stored exactly:
`echo hi |` stores a trailing newline and `printf hi |` does not. On a terminal a forgotten value
is an error, never an empty value. Stdin can be read once per command.

## Output formats

`--format text|json|hex|raw` (short `-F`), and `--json`, the same as `--format json` (the last
of them given wins). By default a terminal gets `text`, and a pipe or a file gets `json`, except
`get`, which gets `raw` so that `eggdb get app.db photo > photo.jpg` gives back the bytes,
streamed a page at a time, and
`sql`, `help` and `version`, which keep their text in a pipe. `ui`, `shell` and `mcp` take no
`--format`. `hex` and `raw` are for `get` and `scan`, the
commands that print data.

| Format | `get` | `scan` | `put`, `del`, `create`, `check`, `stats`, `export`, `import` |
|--------|-------|--------|------------------------------------------|
| `text` | the value; binary as `0x…` hex | `key<tab>value` lines, the count on stderr | nothing, `created app.db (4 KiB pages)`, or the report |
| `json` | `{"key":"user:1","value":"Ada"}` | one object per line | one object |
| `hex` | the value in hex | `<key hex><tab><value hex>` | |
| `raw` | the bytes, nothing added | `key<tab>value` unescaped, for data known to be text | |

In `json`, a key or value that is not valid UTF-8 appears as `key_hex` or `value_hex`, in
lowercase hex, instead of `key` or `value`. Numbers are plain integers. The fields are stable:

| Command | JSON |
|---------|------|
| `get` | `{"key":…,"value":…}`; nothing when the key is absent (exit 1) |
| `put` | `{"key":…,"stored":true}` |
| `del` | `{"key":…,"deleted":true}`, or `false` with exit 1 |
| `create` | `{"file":"app.db","page_size":4096}` |
| `scan` | `{"key":…,"value":…}` per entry, `{"key":…}` with `--keys-only` |
| `check` | `{"ok":true,"file","commit_stamp","commit_time","page_size","pages","file_bytes","entries","key_bytes","value_bytes","tree_height","tree_pages","overflow_values","overflow_pages","free_pages","log_pages","leaked_pages"}`; when damaged `{"ok":false,"file","problem","page","what_to_do"}`, `page` only when the problem names one |
| `stats` | `{"file","page_size","pages","free_pages","file_bytes","last_commit_stamp","last_commit_time","log_bytes_since_checkpoint"}`, and `"collections"` with `--collections`; the commit fields are `null` before the first commit |
| `export` | `{"file","out","entries","collections"}` when the export goes to a file; to stdout, the export itself |
| `sql` | with `--json`, one line per statement: `{"tag","columns","rows","row_count","notices"}`, the last four only when the statement has them, as MCP's `run_sql` returns them without its envelope |
| `explain` | one `sql --json` line, `{"tag":"EXPLAIN","columns","rows","row_count"}` |
| `table list` | one record per table and view, tables first: `{"schema","name","kind","columns","comment"}`, `comment` only when there is one |
| `table show` | `{"schema","name","kind","columns","primary_key","indexes","comment","rows":{"count","exact"}}`, as MCP's `describe_table` without its notice; a view has no `primary_key` or `indexes` |
| `table sample` | one `sql --json` line plus `"truncated"`, `true` when the table has more rows than shown |
| `version` | with `--json`, `{"version":…}` |
| `import` | `{"file","from","entries","imported","skipped","created","dry_run"}`; `from` is `-` for stdin; `imported` counts the keys stored, so a key repeated in the export counts once under `--on-conflict overwrite`; with `--dry-run` the counts and `created` say what the import would do |

`text` shows bytes as text when they are valid UTF-8 without control characters, and as `0x`
hex otherwise; `get` also keeps newlines, tabs and carriage returns as text. `scan` cuts a value
after 128 bytes and says so: `… (12,345 bytes)`. Only `text` ever shortens anything.

Commit times are UTC with microseconds, next to the exact hybrid-clock stamp:
`2026-10-26 09:14:07.123456 UTC (stamp 1793006047123456.0003)`, and `2026-10-26T09:14:07.123456Z`
in JSON.

## `scan`

| Option | Meaning |
|--------|---------|
| `-p`, `--prefix <bytes>` | keys that start with these bytes |
| `--from <bytes>` | first key, inclusive |
| `--to <bytes>` | end key, exclusive |
| `-r`, `--reverse` | largest key first |
| `-n`, `--limit <count>` | stop after this many entries (`-r -n 1` is the last entry) |
| `-k`, `--keys-only` | keys without values |

`--prefix` cannot be combined with `--from` or `--to`; `--from` above `--to` lists nothing. The
scan reads one snapshot, however long it takes. Keys compare as unsigned bytes.

## `check` and `stats`

```
$ eggdb check app.db
checked app.db as of commit 2026-10-26 09:14:07.123456 UTC (stamp 1793006047123456.0003)
  file            2.0 MiB, 512 pages of 4 KiB
  entries         12,480
  key bytes       198.2 KiB
  value bytes     1.6 MiB
  tree            height 3, 441 pages
  large values    3, on 12 overflow pages
  free pages      40
  log pages       16
  leaked pages    0
ok: every page passed its checksum, every key is in order, and every page of the file is accounted for.
```

Leaked pages (pages the file lost track of) are harmless and still exit 0. `check` also reads
every collection's kept entry count (D320) and compares it with a scan of the collection's keys,
expired ones included until the sweep removes them; a count that is damaged or differs exits 4
with `the collection "<name>" keeps a count of … but holds …`, which names both figures and says
to restore from a backup or remove the collection with `eggdb collection delete`. Damage exits 4
and says what to do:

```
checked app.db as of commit 2026-10-26 09:14:07.123456 UTC (stamp 1793006047123456.0003)
damaged: page 77 failed its checksum: it is damaged, torn by a crash, or belongs elsewhere
  what was checked  every page read before the damage passed its checksum; the check stopped at the damage
  what to do        EggDB does not repair files yet. Restore app.db from your latest backup.
                    Keep the damaged file unchanged: `eggdb scan` may still read part of the data,
                    and an issue at https://github.com/eggspot/EggDB/issues with this output helps us.
```

When the damage is found while the file opens, the first line is `checked app.db` alone and the
second label says that opening read the header, the free list and the log.

```
$ eggdb stats app.db
app.db
  page size       4 KiB
  pages           512 (40 free)
  file size       2.0 MiB
  last commit     2026-10-26 09:14:07.123456 UTC (stamp 1793006047123456.0003)
  log since checkpoint  0 B (the next open replays nothing)
```

## `backup` and `compact`

```
$ eggdb backup app.db app.bak
backed up app.db to app.bak as of commit 2026-10-26 09:14:07.123456 UTC (stamp 1793006047123456.0003)
  entries         12,480
  copy            1.7 MiB, 441 pages of 4 KiB
  time            812 ms
ok: app.bak is complete: its 12,480 entries were counted again after writing and syncing.
$ eggdb compact app.db
compacted app.db as of commit 2026-10-26 09:14:07.123456 UTC (stamp 1793006047123456.0003)
  entries         12,480
  before          2.0 MiB, 512 pages of 4 KiB
  after           1.7 MiB, 441 pages
  reclaimed       43 pages (40 free, 3 leaked)
  time            903 ms
ok: app.db was rewritten without free or leaked pages and swapped in whole; 43 pages reclaimed.
```

`backup` copies one commit, entry by entry, with every collection, SQL table and time to live,
so the copy has no free or leaked pages and is often smaller than the file. It is built as
`<copy>.backing-up`, synced, its entries counted again, and only then renamed to `<copy>`, so a
crash, a full disk or Ctrl-C never leaves part of a copy. `<copy>` must not exist: a backup never
replaces a file, and `-` is refused. A `<copy>.backing-up` left by a backup that did not finish
is refused too, and never removed for you: remove it and back up again. Both commands open the
file read-only, so they run beside other readers and exit 5 when a program has it open for
writing. To back up a file a program writes to, back up from inside it: `backup <copy>` in
`eggdb shell` (which holds the file), or `Database::backup_to` in an application
([embedded.md](embedded.md)).

`compact` checks the file first (a damaged file exits 4 and is left as it is), rebuilds it as
`<file>.compacting`, syncs and counts it, and renames it over the file in one step: a crash at
any moment leaves the old file or the compacted one, never a mix. Programs reading the file keep
reading the one they opened until they open it again. A file with nothing to reclaim is
rewritten all the same, which packs it. `eggdb shell` cannot run
`compact` on the file it holds; there, and through `eggdb serve`, SQL compacts it while it stays
open: `VACUUM FULL` (`VACUUM` in the SQLite dialect, `OPTIMIZE TABLE` in MySQL's, `DBCC
SHRINKDATABASE` in SQL Server's, [sql.md](sql.md#compacting-the-file)).

In a pipe each prints one JSON line: `backup` gives `file`, `copy`, `commit_stamp`,
`commit_time`, `entries`, `page_size`, `copy_pages`, `copy_bytes` and `elapsed_ms`; `compact`
gives `file`, `commit_stamp`, `commit_time`, `entries`, `page_size`, `pages_before`,
`file_bytes_before`, `pages_after`, `file_bytes_after`, `free_pages_before`,
`leaked_pages_before`, `pages_reclaimed` and `elapsed_ms`. A backup is a file EggDB opens as it
is; `export` is the text form that other databases and older releases read. Design:
[ux/cli.md](ux/cli.md) section 22, [decision D141](decisions/D141.md).

## `eggdb gui`

`eggdb gui app.db [--read-only]` opens the file in EggDB's desktop client, the `eggdb-gui`
program installed beside `eggdb`, as opening it from the client's connect screen does, and waits
until its window closes (D571). A missing file is not created. When `eggdb-gui` is not beside
`eggdb` the command fails with `not_found`; run `eggdb-gui` alone for the connect screen.

## `eggdb ui`

```
eggdb ui <file> [--read-only] [--mono] [--ascii] [--cache <bytes>]
```

Opens the file full screen: the keys in order on the left, the selected key's value on the
right, and editors that change one key per confirmed commit. `--read-only` opens the file
read-only, which refuses every change and works beside another reader; without it the file is
open for writing, so no other program can open it meanwhile. The design is
[ux/ui.md](ux/ui.md). The screens below are the UI's own frames at 80 × 24, drawn into the
fake terminal of its tests (`crates/eggdb-ui/tests/screens/`); a test fails when this page
differs from them. The main screen, with a JSON value selected:

```text
 EggDB  app.db                    1.2 MiB · 312 pages · 24 keys · 09:14:03Z  RW
 Keys                1–20 of 24 │ Value  json (auto) · 87 B        line 1–10/10
  bin                         40│ doc:json
> doc:json                    87│───────────────────────────────────────────────
  empty                        0│ {
  large                   14.0 K│   "name": "Ada Lovelace",
  user:1                      41│   "born": 1815,
  user:10                     43│   "tags": [
  user:11                     43│     "math",
  user:12                     43│     "poetry"
  user:13                     43│   ],
  user:14                     43│   "active": true,
  user:15                     43│   "notes": null
  user:16                     43│ }
  user:17                     43│
  user:18                     43│
  user:19                     43│
  user:2                      41│
  user:20                     43│
  user:3                      41│
  user:4                      41│
  user:5                      41│

 ↑↓ move  / filter  e edit  a add  d delete  s sql  c check  ? help  q quit
```

| Keys | In the key list | In the value viewer |
|------|-----------------|---------------------|
| `↑` `↓` or `j` `k` | move the selection | scroll one line |
| `PgUp` `PgDn` | move one window | scroll one pane |
| `Home` `End` or `g` `G` | first or last key | top or bottom of the value |
| `←` `→` | | scroll sideways by 8 columns |
| `Enter` | open the value | load a value above 64 MiB |
| `Tab` `Shift-Tab` | switch pane | switch pane |
| `/` | filter by key prefix as you type (`\xNN` is a byte); `Enter` keeps it, `Esc` restores | |
| `v` | cycle the view: text, JSON, hex, automatic | same |
| `w` | | wrap long lines (text) |
| `e` | edit the selected value | edit this value |
| `a` | add a key | add a key |
| `d` | delete the selected key (asks for `d` again) | delete this key |
| `t` | set or clear the selected key's time to live (asks, then confirms) | same |
| `+` `-` | add to or subtract from the selected counter (asks how much, 1 if empty) | same |
| `c` | check every page and show the stats | same |
| `m` | show the last message in full | same |
| `r` | re-read the keys, the value and the stats | same |
| `?` | every key and the database's limits | same |
| `q` `Ctrl-C` | quit | quit |

In the editors: `Enter` confirms a one-line value and `Ctrl-S` any value, `Alt-Enter` adds a
line break, `Esc` cancels (asking first when something changed), `Ctrl-Z`/`Ctrl-Y` undo and
redo, `Ctrl-A`/`Ctrl-E` go to the line's start and end, `Ctrl-U`/`Ctrl-K` delete to them,
`Ctrl-←`/`Ctrl-→` move by word, `F1` shows the help, and `Ctrl-C` quits (asking first when an
edit is not committed).

- **Views.** A value opens as JSON (pretty-printed by our own strict parser) when it is an
  object or array, as hex when it is not UTF-8 text or holds control bytes, and as text
  otherwise. Forcing JSON on a value that is not JSON says where it stopped:
  `Not JSON: expected ',' or '}' at byte 212`.
- **Changes.** A value is edited as bytes in the same spelling the screen shows: `\xNN` is a
  byte, `\u{202e}` a character, `\n`, `\t`, `\r` and `\\` what they are in Rust; a backslash
  that starts nothing else is refused with `Bad escape at column 12: expected two hex digits
  after \x` and the cursor on it. A paste is taken literally, so pasted bytes are stored as
  they are, except that its line breaks, which terminals send as `\r` or `\r\n`, are stored as
  `\n`; a paste of more than 1 MiB is refused whole with a message, never cut, and none of it
  arrives as keys. Confirming shows
  the key with its length and the value's sizes (`58 B → 61 B`); `Enter` (for a delete, `d`
  again) then runs one write transaction (put or delete, commit) that is on disk before the
  screen redraws, and the status line says `Committed user:1 (61 B) at 09:14:03Z`. A
  confirmation takes keys only once it has been drawn and then 300 ms passed with no input
  (time inside an open bracketed paste does not count); keys arriving sooner are dropped. With
  bracketed paste, pasted bytes are never keys unless the terminal passes a raw `ESC[201~`
  through. Without it, keys typed ahead or pasted cannot
  answer a confirmation while they keep arriving within 300 ms of each other, but a paste that
  pauses longer than that, or that carries a raw `ESC[201~` the terminal passes through, can:
  the guard is seeing the question and 300 ms of quiet, not an absolute guarantee. `Ctrl-C` is
  handled first and never confirms a change: it quits at once, or, with an unsaved edit, asks
  first and quits on a second `Ctrl-C`. No transaction is open while an editor is. The editor
  takes values up to 4 MiB of text; store larger ones with `eggdb put <file> <key> @file`,
  which streams the file into the database a page at a time.
- **When a change fails**, nothing is committed and the editor keeps its text. Errors read
  `Error (<Kind>): <message>` with the engine's kind and message: `TooLarge` (one commit's
  pages must fit in the page cache, so a larger `--cache` helps), `WriterActive` (`r` waits up
  to 5 s for the other writer), `NeedsReopen` (`r` reopens the file and offers the edit again),
  `Corrupt` (`c` runs the check). A long message ends with `(m)` in the status line, and `m`
  shows it in full. Messages clear at the next key or after 8 s.
- **Check.** `c` shows the header's stats at once and runs `Database::check` on a worker
  thread, then the report (`Check  OK — every page accounted for`) or `Check  FAILED` with the
  damage; `Enter` goes back. Quitting while a check runs leaves the file closed without a
  checkpoint, which loses no commit; the next open replays the short log.
- **Any size.** The list is a window over a scan, so it moves as fast over a billion keys as
  over twenty; the key count runs in steps between key presses (`1,204+ keys` until it is done).
  A value is read whole when it is selected, except above 64 MiB, which waits for `Enter`.
- **Terminals.** Both stdin and stdout must be terminals; otherwise the command exits 2 with
  `eggdb ui needs a terminal; use eggdb get/scan instead`. The screen needs 40 × 10 and shows
  two panes from 80 columns. `NO_COLOR` or `--mono` drops colours, `--ascii` uses ASCII for
  box lines and arrows, and `TERM=dumb` or `--mono --ascii` draws no styles at all, which also
  suits screen readers. The terminal is put back as it was on quit, on a panic, and on
  `SIGTERM`, `SIGHUP` and `SIGQUIT` (on Windows when the console closes).

### More screens

`d` on `user:1` asks before it deletes anything:

```text
 EggDB  app.db                    1.2 MiB · 312 pages · 24 keys · 09:14:03Z  RW
 Keys                1–20 of 24 │ Value  text (auto) · 41 B          line 1–3/3
  bin                         40│ user:1
  doc:json                    87│───────────────────────────────────────────────
  empty                        0│ User 1
  large                   14.0 K│ user1@example.com
> user:1                      41│ born 1801-12-10
  ┌ Delete key ──────────────────────────────────────────────────────────────┐
  │ Key    user:1 (6 B)                                                      │
  │ Value  41 B, text: User 1                                                │
  │                                                                          │
  │ Deletes this one key in one commit, written to disk before you continue. │
  │ There is no undo.                                                        │
  │                                                                          │
  │                          d delete     Esc keep                           │
  └──────────────────────────────────────────────────────────────────────────┘
  user:19                     43│
  user:2                      41│
  user:20                     43│
  user:3                      41│
  user:4                      41│
  user:5                      41│

 d delete  Esc keep
```

`c` checks the whole file on a worker thread and then shows the report:

```text
 EggDB  app.db                    1.2 MiB · 312 pages · 24 keys · 09:14:03Z  RW

  Stats (from the header, read without touching a page)
    page size 4.0 KiB · 312 pages · 18 free · file 1.2 MiB
    last commit 2026-10-26 09:14:03.512000 UTC (stamp 1793005243512000.0001)
    cache 16.0 MiB, 211 pages held, 98.2% hits · log since checkpoint 24.0 KiB

  Check  OK — every page accounted for, 0.0 s
    24 keys · keys 152 B · values 15.0 KiB
    tree height 2, 9 pages · 1 large values on 4 overflow pages
    18 free pages · 30 log pages · 0 leaked pages












 Enter back  q quit
```

`s` opens the query screen: a SQL editor on top and the last result below. `F5` or `Ctrl-R`
runs the editor's whole text as `eggdb sql` runs a script (`Ctrl-Enter` cannot be told from
`Enter` by a terminal, so `Enter` is a line break); `Tab` moves between the editor and the
result grid, which scrolls by rows (`↑` `↓` `PgUp` `PgDn` `Home` `End`) and by whole columns
(`←` `→`); `Ctrl-P` and `Ctrl-N` recall earlier runs; `Esc` goes back to the keys, which are
read again. A run holds nothing afterwards: a `BEGIN` without `COMMIT` is rolled back with a
warning in the status line, which lists every statement's command tag. An error replaces the
grid in psql's style and puts the cursor on the character it points at:

```text
 Result  ERROR
 ERROR:  relation "users" does not exist
 LINE 1: SELECT name FROM users WHERE id = 1;
                          ^
 SQLSTATE:  42P01
```

## `export` and `import`

```
eggdb export <file> [<out> | -]
eggdb import <file> [<in> | -] [--create [--page-size <bytes>]] [--on-conflict error|overwrite|skip] [--dry-run]
eggdb import <file> --csv <csv file | -> --table <name> [--header] [--delimiter <c>] [--null <text>]
```

`export` writes every entry, from one snapshot, to `<out>`, or to stdout without it or with `-`.
It never replaces a file, and removes what it wrote when it fails. `import` loads such a file
into the database, from `<in>`, or from stdin without it or with `-`. Together they back up and
restore a database, move it to another machine or version, and load data made by other tools:

```sh
eggdb export app.db backup.jsonl
eggdb import --create restored.db backup.jsonl
eggdb export app.db | ssh other-host eggdb import --create app.db
eggdb import app.db changes.jsonl --on-conflict overwrite
```

| Option | Meaning |
|--------|---------|
| `--create` | create the database if it is missing, with the export's page size |
| `--page-size <bytes>` | the new file's page size instead (only with a file `import` creates) |
| `--on-conflict error` | stop at a key already in the database, or twice in the export (the default) |
| `--on-conflict overwrite` | store the export's value; of a key twice in the export, the last |
| `--on-conflict skip` | keep the value already there; of a key twice in the export, the first |
| `--dry-run` | check the whole export and report what would happen, writing nothing |

**What a failed import leaves.** From a regular file, `import` checks the whole export first
(every line, the trailer's count, the key order and sizes, and with `--on-conflict error` every
key against the database) and writes nothing when something is wrong. It then rewinds the same
file and commits in batches of at most 4 MiB. The export itself can no longer stop it then, but
other things still can, after some batches were committed:
- an I/O error or a full disk;
- a `--cache` too small for a batch or an entry;
- Ctrl-C;
- another program opening the file in the moment `import` reopens it with a larger cache for a
  large entry (only from stdin or a pipe, where the largest entry is not known in advance).

Stdin, and a path that can be read only once (a named pipe, `/dev/stdin`, a shell's `<(…)`), is
read in one pass: a bad line stops the import after the batches before it, and the error says
how many entries were committed. Fix the export and import it again with `--on-conflict skip`. A new file
(`--create`) is built as `<file>.importing` and renamed to `<file>` only when the whole import
succeeded, so a failed restore leaves no file; a `<file>.importing` left by a crash is refused
until you remove it.

**Memory.** Neither command holds the export in memory: `export` streams from one read
transaction, and `import` decodes each line straight into its key and value. The largest entry
needs its size in memory, and `import` sizes its page cache to it (32 MiB by default, more for an
entry above about 30 MiB), as `put` does.

**Progress.** When stderr is a terminal, both show how far they are on stderr, redrawn once a
second from the first second on and erased before the result line, also with `--format json`:
`exporting app.db: 1,204,000 entries…`, `exporting collection cache of app.db: 120,000 of
1,000,000 entries…` (with `-C` and a kept count), `importing dump.eggdb into app.db: 1,204,000
entries…` (entries read, skipped ones included) and `checking dump.eggdb: …` (`--dry-run`, and an
import's first pass over a file). An export written to a terminal's stdout shows none, and
`restore` draws its `restoring dump.sql: line …` line the same way (D339).

**Collections.** A file with collections exports as version 2 (below): the default key space
first, then each collection's entries tagged with its name, and an empty collection as a line of
its own. `import` puts every entry back into its collection and makes the collections it meets
(`"collections_added"` in its JSON summary; `export` to a file reports `"collections"`).
`export -C <name>` writes only that collection, as a plain version 1 export, and
`import -C <name>` loads every entry of an export into that collection, made if missing, whatever
collection the entries came from, so `eggdb export app.db -C users | eggdb import archive.db -C
users` copies one collection. `--on-conflict` applies within a key space: the same key in two
collections is not a conflict, except when `import -C` puts them into one.

### Loading a CSV file into a table: `import --csv`

```
eggdb import <file> --csv <csv file | -> --table <name> [--header] [--delimiter <c>] [--null <text>] [--dialect postgresql|oracle]
```

With `--csv`, `import` loads a CSV file (or stdin, with `-`) into an existing SQL table instead,
as `COPY <name> FROM STDIN (FORMAT csv)` does ([sql.md](sql.md#copy), D117): every row goes
through the path of `INSERT`, so constraints, defaults, `serial` columns and indexes apply, and
the whole file loads in one transaction, all rows or none. `--table` is the table as SQL writes
it (`people`, `app."People"`, or `people (name, id)` for the columns the file holds, in its
order); `--header` skips a first line of column names; `--delimiter` and `--null` change the
separator (a comma) and the unquoted text that means NULL (empty). It prints `imported 2 rows
from people.csv into people in app.db`, or in a pipe one JSON line with `file`, `from`, `table`
and `rows`; a bad row prints the error with its line and column, `Nothing was imported`, and
exits 3. The page cache grows with the file (four times its size plus 16 MiB, between 256 MiB
and 1 GiB) since the load must fit in it; `--cache` sets it for larger files. `--dry-run` loads
the CSV into a copy of the file (`<file>.importing`, removed after) and prints `checked
people.csv: 2 rows would be imported into people in app.db` (`"dry_run":true` in JSON), so a bad
row is found without touching the file or moving its sequences. `--on-conflict` and
`--page-size` are for eggdb-jsonl imports, and `--create` is refused: a new
file has no table to load into, so create the file and the table with `eggdb sql --create`.
`--dialect oracle` loads SQLcl `UNLOAD` and SQL*Plus `SET MARKUP CSV ON` files: the table name is
read as Oracle writes it (`hr.employees`), dates by Oracle's NLS format (`DD-MON-RR`) and then
as ISO 8601, and an empty field, quoted or not, is NULL, since Oracle keeps no empty strings.

```sh
eggdb sql app.db -c "CREATE TABLE people (id integer PRIMARY KEY, name text, born date)"
eggdb import app.db --csv people.csv --table people --header
gunzip -c more.csv.gz | eggdb import app.db --csv - --table "people (name, id)"
```

To unload a table as CSV, run `COPY ... TO STDOUT` with `eggdb sql`:
`eggdb sql app.db -c "COPY people TO STDOUT (FORMAT csv, HEADER)" > people.csv`.

### The export format, eggdb-jsonl versions 1 and 2

UTF-8 text with one JSON object per line, each line ended by a line feed:

```
{"format":"eggdb-jsonl","version":1,"eggdb":"0.2.0","page_size":4096,"exported_at":"2026-10-27T09:14:07.123456Z"}
{"key":"","value":"the empty key"}
{"key_hex":"00ff10","value_hex":"deadbeef"}
{"key":"user:1","value":"Ada Lovelace\nmathematician"}
{"entries":3}
```

- **The header** comes first. `format` and `version` are required; `eggdb` (the version that
  wrote it), `page_size` (what `import --create` gives a new file) and `exported_at` (UTC) are
  optional.
- **An entry** has exactly two fields: the key as `key` or `key_hex`, and the value as `value` or
  `value_hex`. A JSON string (`key`, `value`) holds the bytes when they are UTF-8; export writes
  one when they are UTF-8 without control characters other than tab, line feed and carriage
  return. Hex (`key_hex`, `value_hex`) holds any bytes, two digits each, either case on import,
  lowercase from export. Keys are in ascending order of their bytes, compared unsigned.
- **The trailer** comes last: `{"entries":N}` with the number of entry lines. A file without it,
  or with a count that differs, was cut or changed and is refused.

**Version 2** is version 1 plus collections, and `export` writes it only for a file that has
collections, so an export of a file without them stays byte for byte a version 1 export and an
older `eggdb` refuses a version 2 file as made by a newer EggDB instead of failing on a field:

```
{"format":"eggdb-jsonl","version":2,"eggdb":"0.3.0","page_size":4096,"exported_at":"2026-10-30T09:14:07.123456Z"}
{"key":"user:1","value":"Ada"}
{"collection":"cache"}
{"collection":"sessions","key":"s:1","value":"{\"user\":1}"}
{"collection":"sessions","key_hex":"00ff","value_hex":"deadbeef"}
{"entries":3}
```

- An entry with a `collection` field (its name, 1 to 128 bytes of text) belongs to that
  collection; one without belongs to the default key space. Export writes the field first, the
  default key space's entries first, then each collection's in byte order of its name, each in
  key order.
- A line with only `collection` is a **collection line**: the collection exists, even with no
  entry. Export writes one for each empty collection; import makes it.
- The trailer counts entry lines; collection lines are not entries.
- `collection` in a version 1 file, or in the header or the trailer, is refused.

Import accepts any JSON that means the same thing (spaces between tokens, fields in any order,
every JSON escape including `\uXXXX` and surrogate pairs) and refuses everything else with the
line number and what is wrong: an unknown or repeated field, a raw control character, a lone
surrogate, invalid UTF-8 in `key` or `value`, an odd number of hex digits, an empty line,
anything after the trailer, or a `version` above 2 (made by a newer EggDB: upgrade).
`scan --format json` prints entry lines in the same spelling, except that it writes text for any
UTF-8, so its lines are valid entries too.

## Collections

A collection is a named key space inside the database file, beside the default key space that
every command uses unless given `-C <name>` (D139; [embedded.md](embedded.md) "Collections").
Names are 1 to 128 bytes of UTF-8 with no spaces or control characters. Keys of a collection
never appear in a scan of the default key space.

```
eggdb collection list <file>
eggdb collection add <file> <name>
eggdb collection delete <file> <name>
eggdb collection move <file> <name> <new-name>      # alias: rename
```

```sh
eggdb collection add app.db sessions
eggdb put app.db -C sessions s:1 '{"user":1}'
eggdb get app.db -C sessions s:1
eggdb scan app.db -C sessions --prefix s:
eggdb put --create app.db -C cache c:1 hot       # makes the collection (and the file) on the way
eggdb collection list app.db
eggdb collection delete app.db cache
```

- `list` prints the names in byte order, one per line, each with its entry count right-aligned
  after the longest name (`cache     1,204 entries`, `sessions     no entries`), and the number
  of collections on stderr (`3 collections`, `no collections`). In a pipe it prints
  `{"file":"app.db","collections":["cache","sessions"],"counts":[{"name":"cache","entries":1204,"key_bytes":19264,"value_bytes":2411724},…]}`:
  `collections` is unchanged and `counts` has `stats --collections`'s objects (D320).
- Each collection keeps its count of entries, key bytes and value bytes up to date on every write,
  so `list` and `stats --collections` read one record per collection. Keys whose time to live has
  run out count until the expiry sweep removes them. A collection made by a release before D320
  is counted once from its keys; `list` and `stats` then keep that count (they reopen the file
  for writing for a moment, and skip it when another program holds the file), and every write
  keeps it from then on. A file with kept counts opens only read-only in releases before D320,
  so even a `list` or `stats` run by this release leaves an older file writable only by this
  release and later ones.
- `add` prints `added collection sessions to app.db`; `delete` removes the collection and every
  key in it, asks nothing, and prints `deleted collection cache from app.db`. In a pipe they print
  `{"file":…,"collection":…,"added":true}` and `…"deleted":true}`. The first commit of a delete
  takes the name away, so nothing sees the collection again, and its keys go in commits of 512,
  so a collection of millions of keys deletes in the default page cache; keys a crash leaves
  behind are never read and the next commits remove them (D292). On a terminal, a delete that
  takes more than a second shows its progress on stderr, overwritten every second and cleared
  before the result: `deleting collection cache: 120,000 of 1,000,000 entries…` (or
  `120,000 entries…` for a collection without a kept count).
- `move` (or `rename`) gives a collection a new name with all its keys in one commit, and prints
  `renamed collection sessions to old-sessions in app.db` (in a pipe
  `{"file":…,"collection":…,"new_name":…,"moved":true}`). A missing collection exits 1
  (`nothing to rename: …`); a new name a collection already has exits 3 (`already_exists`) and
  changes nothing.
- `add` of a collection already there, and `delete` of one that is not, exit 1 with
  `nothing to add: …` or `nothing to delete: …`, as `del` of a missing key does.
- `-C` on a collection that does not exist exits 1, with the command that adds it:
  ```
  eggdb: cannot read s:1 from app.db: no collection named sessions. Add it with `eggdb collection add app.db sessions`.
    try: eggdb collection add app.db sessions
  ```
  `put --create -C <name>` and `import -C <name>` make it instead. A name that cannot be one is
  a usage error (exit 2).
- A collection's keys are ten bytes shorter than the default key space's (502 bytes with 4 KiB
  pages), since ten bytes of each say which collection it is in.
- `eggdb shell` works in one key space at a time: `.collection` lists them, `.collection <name>`
  chooses one and `.collection -` returns to the default key space, and the prompt shows the
  choice (`app[sessions]=> `). The shell also runs `collection list|add|delete|move|rename` as
  the command line does, without the file (`collection move sessions logins`); when the
  collection in use is renamed the shell follows it (`collection: logins (followed the rename)`),
  and when it is deleted the shell returns to the default key space. Inside a transaction block
  `collection list` reads the last commit, and `add`, `delete`, `move` and `rename` are refused
  (exit 2) until COMMIT or ROLLBACK. `eggdb ui` shows one key space at a time too: `C` opens the
  collection picker, which ends each row with the collection's entry count, dimmed, adds
  collections (`a`) and renames the highlighted one (`e`), and from 110 columns a sidebar lists
  them ([ux/ui.md](ux/ui.md) "Collections", D339).
- `stats --collections` adds each collection's entries, key bytes and value bytes from its kept
  count (`"collections":[{"name","entries","key_bytes","value_bytes"}]` in JSON), so it stays as
  instant as plain `stats`.
- SQL does not see collections in this release, and `check` reports the whole file, every
  collection's kept count compared with its keys included.

## Expiring keys and counters

A key can have a **time to live**: at its deadline reads and scans no longer see it, and later
commits remove it (D140; [embedded.md](embedded.md) "Expiring keys and counters"). A **counter**
is a value that is a whole number stored as text, changed atomically. All of these commands take
`-C <name>`.

```sh
eggdb put app.db -C sessions s:1 '{"user":1}' --ttl 30m
eggdb ttl app.db -C sessions s:1          # 29m59s
eggdb ttl app.db user:1                   # never
eggdb expire app.db user:1 7d
eggdb persist app.db user:1
eggdb incr app.db hits                    # 1
eggdb incr app.db hits 10                 # 11
eggdb decr app.db hits 2                  # 9
eggdb cas app.db lock --if-absent worker-7
eggdb cas app.db lock worker-7 --delete
```

- **Times** are counts with a unit, `ms`, `s`, `m`, `h` or `d`, joined from the largest down:
  `1500ms`, `30s`, `5m`, `1h30m`, `7d`. A bare number, a decimal, a space or a repeated unit is
  a usage error, and so is 0 (`eggdb del` removes a key now). `ttl` prints times in the same
  grammar, whole seconds rounded down (`29s`, `1h4m12s`) or milliseconds under one second, so a
  printed time can be typed back.
- `put --ttl <time>` stores the value with a time to live; a `put` without `--ttl` makes the key
  permanent again, and so does `persist`. `expire` replaces the time to live of a key that is
  there, and exits 1 with `nothing to expire: …` for one that is not.
- `incr` and `decr` add or subtract `n`, 1 without it, from 0 to 9223372036854775807; to
  subtract use `decr`, since `-5` is an unknown option. An absent key counts as 0. A value that
  is not a whole number, or a result outside -9223372036854775808 to 9223372036854775807, exits
  3 and changes nothing. The time to live is kept.
- `cas` compares and stores in one transaction. `--if-absent` stands for an `<expected>` of "not
  there" and `--delete` for a `<new>` of "remove the key". When the value is not the one
  expected it exits 1 and says what it found: `not swapped: lock is already in app.db (holding
  worker-7). Nothing changed.` A swap that stores a value makes the key permanent.
- In a pipe each prints one JSON line: `{"key":"s:1","stored":true,"ttl_ms":1800000,"expires_at":"2026-10-30T09:44:07.123Z"}`
  for `put --ttl`, `{"key":"s:1","ttl_ms":1799412,"expires_at":"…"}` for `ttl` (both `null` for
  a permanent key), `{"key":"user:1","expires":true,…}`, `{"key":"user:1","persisted":true}`,
  `{"key":"hits","value":"11"}`, and `{"key":"lock","swapped":false,"value":"worker-7"}`.
- `eggdb shell` takes the same commands without `eggdb <command> <file>`, in the collection
  chosen with `.collection`. `eggdb ui` shows an expiring key's time left in the key list and
  `expires in …` above its value, `t` sets or clears it, and `+` and `-` change a counter.
- Keys with a time to live are 14 bytes shorter than other keys (498 bytes in the default key
  space with 4 KiB pages). `export` writes the keys that are live, without their deadlines.

## `eggdb sql`

The file name `:memory:` runs on a database in memory, as SQLite's does: `eggdb sql :memory:`
starts empty, writes nothing to disk, and is gone when the command ends. Every command that
opens a database takes it.

A file in SQLite's format opens as it is (`eggdb sql app.sqlite`, `eggdb shell app.sqlite`,
`eggdb serve app.sqlite`). EggDB reads its tables into memory, and every commit is written into the
file's own b-trees, through the rollback journal or, for a file in WAL mode, the write-ahead log
and its `-shm` index, with the same locks SQLite takes. SQLite programs can use the file at the same
time: each side sees the other's commits, and a file another program is writing to answers
`database is locked` after `--busy-timeout`. The file keeps its page size, its text encoding
(UTF-8 or UTF-16), its `WITHOUT ROWID` tables, its free pages and its auto-vacuum mode, and a
journal a crash left behind is rolled back first, as SQLite does. `--read-only` writes nothing.
What an SQLite file cannot hold, such as a table in another schema or a key of the key-value
commands, is refused and nothing is written. A statement of the file's schema that EggDB refuses is
skipped with a note on stderr.

`eggdb sql` runs SQL statements on the file: from `-c "<sql>"`, from a script file, or from
stdin (a script of `-`, or none at all when stdin is not a terminal). This release runs the
first parts of the PostgreSQL dialect: tables with a primary key, `INSERT`, `SELECT` with
`WHERE`, inner, left, right, full and cross joins, subqueries, `WITH` queries, `UNION`,
`INTERSECT` and `EXCEPT`, `GROUP BY` with aggregates, `HAVING`, `DISTINCT`, `ORDER BY`, `LIMIT`
and `OFFSET`, `UPDATE`, `DELETE` and transaction blocks, with the integer,
floating-point, exact `numeric`, boolean, text, `char(n)`, `bytea`, `uuid`, `date`, `time`,
`timetz`, `timestamp`, `timestamptz`, `interval`, `json` and `jsonb` types and `serial` and identity columns. `--dialect mysql` reads MySQL's SQL instead, on the
same tables, and reports errors as MySQL does (`ERROR 1146 (42S02): Table 'eggdb.t' doesn't
exist`) and warnings as `Warning 1062: ...` on stderr; `--dialect sqlite` (or `sqlite3`) reads
SQLite's SQL (type affinity, `INTEGER PRIMARY KEY` row ids, upserts, PRAGMAs, `sqlite_schema`)
and reports errors as SQLite does, with the extended result code on a second line (`Error:
near "FORM": syntax error`, `Result code: SQLITE_ERROR (1)`); `--dialect oracle` reads Oracle's
SQL (`DUAL`, `ROWNUM`, `FETCH FIRST`, upper-case names, `''` as NULL, Oracle's types and
functions), reports errors as Oracle does (`ORA-00942: table or view does not exist`), keeps
the transaction that the first change starts open until `COMMIT`, `ROLLBACK` or DDL, and
commits it when the run ends, as SQL*Plus does on exit (there is no Oracle wire protocol,
D10); `--dialect postgresql` is the default.
[sql.md](sql.md) lists exactly what runs and what comes next.

```sh
eggdb sql --create shop.db -c "CREATE TABLE items (id integer PRIMARY KEY, name text NOT NULL, price double precision)"
eggdb sql shop.db -c "INSERT INTO items VALUES (1, 'egg', 0.25), (2, 'bread', 2.5)"
eggdb sql shop.db -c "SELECT * FROM items ORDER BY price DESC"
eggdb sql shop.db schema.sql
cat queries.sql | eggdb sql shop.db
```

Results print as `psql` prints them, in its aligned format: a centred header, numbers
right-aligned, NULL as an empty cell and a row count; other statements print their command tag
(`INSERT 0 2`, `UPDATE 1`, `CREATE TABLE`).

```
 id | name  | price
----+-------+-------
  2 | bread |   2.5
  1 | egg   |  0.25
(2 rows)

```

- Statements run in order, each in its own transaction unless `BEGIN` opened a block; a block
  is one write transaction until `COMMIT` or `ROLLBACK`, and SQL left open at the end is rolled
  back with a warning on stderr.
- The first statement that fails stops the run: stderr gets the error as PostgreSQL words it,
  with the line and a caret under the place it refers to, any detail and hint, and the
  SQLSTATE code, and the exit code is 3 (4 when the file is damaged, 5 when it is busy).
  Statements before it keep their effects: committed outside a block, rolled back inside one.

```
ERROR:  relation "nope" does not exist
LINE 1: SELECT * FROM nope
                      ^
SQLSTATE:  42P01
```

- SQL keeps its tables in the same file as every other key, under keys that start with the bytes
  `0xff 'S' 'Q' 'L' 0x00` (D98). `eggdb scan`, `export`, `import` and `check` see and carry
  them like any other key; writing keys with that prefix through `put` or the embedded API
  changes the tables underneath SQL.
- `COPY ... FROM STDIN` and `COPY ... TO STDOUT` ([sql.md](sql.md#copy)) work as with psql: in
  a script (a file, or stdin), the data follows the statement's line up to a line `\.`, as
  `pg_dump` writes it; with `-c`, the data is read from stdin
  (`eggdb sql app.db -c "COPY people FROM STDIN (FORMAT csv)" < people.csv`). `COPY ... TO
  STDOUT` prints the rows themselves, with no table around them and no `COPY n` line, so its
  output can be saved as it is. An error in the data adds a `CONTEXT:` line naming the line
  and the column. When the SQL contains `COPY`, the page cache grows with the script (as for
  `import --csv`) so a large load fits in its one transaction.
- `-c` takes UTF-8 text, given once (put several statements in it, separated by semicolons);
  `-c` and a script together, a script that cannot be read, or SQL that is not UTF-8 are usage
  errors (exit 2).
- With `--dialect sqlserver`, the SQL runs batch by batch at its `GO` lines, as sqlcmd sends
  it: `GO` alone on its line, in any case, with an optional count that runs the batch again
  (`GO 3`) and a comment after it, outside strings, names and comments. Each batch starts
  fresh, so `CREATE VIEW` and `CREATE PROCEDURE` can open one; the first error stops the run,
  and its `Msg` counts lines from the batch's start, as sqlcmd does. sqlcmd's own commands
  (`:setvar`, `:r`, `!!`) are not run: a script with them fails with exit 3 and is restored with
  `eggdb restore --dialect sqlserver`, or run with `sqlcmd -i` against `eggdb serve`.
- With `--dialect oracle`, a script (a file or stdin; `-c` stays plain SQL, so `'Ada & Co'`
  runs as written) is read as `eggdb restore --dialect oracle` reads it (D127, D150): statements
  end at `;` or a `/` line, a PL/SQL block at a `/` line, `DEFINE` and `&name` substitute
  (`--define name=value`, repeatable, sets a variable before the first line), `@`, `@@` and
  `START` include other scripts (`@@` from the script's folder, the others from the working
  directory), `ACCEPT` takes its `DEFAULT` and never prompts, `PROMPT` prints its text on stdout
  in order with the results, `CONNECT user` switches to the user's schema (`ORA-01435` when it
  does not exist; no login is made), and `EXIT` or `QUIT` ends the run and commits (`EXIT
  ROLLBACK` rolls back). `EXECUTE p`, PL/SQL blocks and `CREATE PROCEDURE`, `FUNCTION` and
  `PACKAGE` run in the engine (tag `PL/SQL BLOCK` for a block), and `SET SERVEROUTPUT ON [SIZE
  n|UNLIMITED]` prints the `DBMS_OUTPUT` lines of each statement on stdout before its result (off
  until then, as in SQL*Plus; `-c` and the shell have it on; `--json` prints
  `{"server_output":["..."]}` before the statement's line). `SPOOL file` never writes a file, `HOST` never runs a program, and `WHENEVER
  SQLERROR CONTINUE`, `EXIT` status words, a statement ended by `.`, text with no `;` or `/` at
  the end and a line EggDB does not know each get one `NOTICE:` on stderr; every other command
  (`SET`, `COLUMN`, `TIMING`, `/` after `;`, ...) has no effect and is counted in one closing
  notice. With `--json`, `PROMPT` prints `{"prompt":"..."}` and a notice `{"notices":["..."]}` in
  its place on stdout. An undefined variable, a refused `SET SQLTERMINATOR` and an include that
  cannot be opened stop the run with exit 3, like a failing statement. The design is section 26
  of [ux/cli.md](ux/cli.md).

```
$ eggdb sql hr.db --dialect oracle load.sql --define region=Europe
Loading Europe offices
INSERT 0 3
NOTICE:  line 2: SPOOL load.log never writes a file; redirect stdout instead (eggdb sql ... > load.log)
NOTICE:  5 SQL*Plus commands had no effect: SET 4, COLUMN 1 (eggdb sql runs the SQL only)
```

### `sql --kql`

`--kql` reads the text as a Kusto Query Language (KQL) pipeline and runs it as SQL against the
same tables. A pipeline starts with a table and passes it through `where` (or `filter`),
`project`, `extend`, `summarize ... by` (with `count`, `countif`, `sum`, `avg`, `min`, `max`,
`dcount` and `bin`), `order by` (or `sort by`), `take` (or `limit`), `top N by`, `count` and
`distinct`. Expressions take `==`, `!=`, `=~`, `contains`, `has`, `startswith`, `endswith`
(each with its `!` form), `in`, `between`, `ago()`, `now()`, `datetime()` and timespans such as
`5m` or `1d`. Anything else is refused with exit 2, naming what is not supported yet.

```
$ eggdb sql logs.db --kql -c "Requests | where Status >= 500 | summarize count() by bin(At, 1h) | order by At"
```

### `sql --sparql`

`--sparql` reads the text as SPARQL 1.1 and runs it on the file's RDF store, the collection `rdf0` that
`eggdb serve --sparql-listen` serves (D922). A query (`SELECT`, `ASK`, `CONSTRUCT`, `DESCRIBE`, after any `PREFIX`
and `BASE` lines) opens the file read-only and prints its results as SPARQL's tab-separated values, or as SPARQL
1.1 Query Results JSON with `--format json`; `CONSTRUCT` and `DESCRIBE` print N-Triples. An update (`INSERT
DATA`, `DELETE WHERE`, `CLEAR` and the rest) runs in one transaction and prints how many quads it inserted and
deleted. Relative IRIs resolve against `http://eggdb.local/`.

```
$ eggdb sql kb.db --sparql -c "PREFIX ex: <http://ex.org/> INSERT DATA { ex:ada ex:wrote ex:notes }"
$ eggdb sql kb.db --sparql -c "SELECT ?who WHERE { ?who <http://ex.org/wrote> ?what }"
```

### `sql --read-only`

`--read-only` opens the file read-only, beside other readers, as `get` and `scan` do: the
statements that read run as usual, and the first one that writes fails with SQLSTATE `25006`
(`ERROR:  cannot execute INSERT in a read-only transaction`), exit 3, and in JSON code
`read_only`. It is the CLI twin of MCP's `run_sql`. It cannot go with `--create`.

```
eggdb sql app.db --read-only -c "SELECT count(*) FROM users"
```

## Tables and plans: `eggdb table` and `eggdb explain`

The CLI twins of the MCP tools `list_tables`, `describe_table`, `sample_rows` and
`explain_query` (D144). Each opens the file read-only, so it runs beside other readers.

```
$ eggdb table list app.db
public.orders  table  5 columns
public.users   table  4 columns  the people who sign in
sales.totals   view   2 columns
2 tables, 1 view
$ eggdb table sample app.db users -n 2
 id | name
----+-------
  1 | Ada
  2 | Grace
(2 rows)

more rows follow: -n shows up to 1,000, eggdb sql shows them all
$ eggdb explain app.db -c "SELECT * FROM users WHERE id = 2"
              QUERY PLAN
--------------------------------------
 Index Scan using users_pkey on users
(1 row)

```

- `table list [--schema <name>]`: one line per table and view (tables first), with its kind,
  column count and comment; the count on stderr.
- `table show <table>`: the kind, row count (exact up to 10,000, otherwise `more than 10,000`),
  columns with types, `not null`, `auto increment`, defaults and comments, primary key, indexes
  and comment.
- `table sample <table> [-n <count>]`: the first rows as stored (10, up to 1,000), printed as
  `eggdb sql` prints a SELECT; a dim line on stderr says when more rows follow.
- `<table>` is a name or `schema.name`, matched as typed and then lower-cased. A table that is
  not there is exit 1, `table_not_found`, with `try: eggdb table list <file>`.
- `explain -c <sql> [--dialect …]`: one statement, without `EXPLAIN`, which it adds (`EXPLAIN
  QUERY PLAN` in SQLite's dialect, `EXPLAIN PLAN FOR` in Oracle's, which prints
  `DBMS_XPLAN.DISPLAY`'s lines and writes no `PLAN_TABLE`, and `SET SHOWPLAN_TEXT ON` before it
  in SQL Server's, which prints the `StmtText` tree); the plan prints as a table. A second
  statement is a usage error (D312). The full design is [ux/cli.md](ux/cli.md) section 24.
- `table list -n <count> [--after <cursor>]`: a page of tables and views; the next page's
  command goes to stderr, and in JSON a last line `{"truncated":true,"next_cursor":"t1.…"}`
  follows the records.

### Reading a table a page at a time: `eggdb row list`

`eggdb row list <file> <table>` prints the rows of one table in the order they are stored
(primary-key order; a table without a primary key in the order its rows were added), the CLI twin
of the MCP tool `row_list` (D145). The file is opened read-only.

```
$ eggdb row list app.db orders --limit 2
 id | customer | total | placed_at
----+----------+-------+------------------------
  1 | Ada      | 12.50 | 2026-03-01 09:14:07+00
  2 | Grace    |  8.00 | 2026-03-01 09:20:41+00
(2 rows)

more rows follow; next page: eggdb row list app.db orders --limit 2 --after r1.818549630180000002
$ eggdb row list app.db orders --limit 2 --json
{"id":1,"customer":"Ada","total":"12.50","placed_at":"2026-03-01 09:14:07+00"}
{"id":2,"customer":"Grace","total":"8.00","placed_at":"2026-03-01 09:20:41+00"}
{"truncated":true,"next_cursor":"r1.818549630180000002"}
```

- `-n, --limit <count>` is the page size, 1 or more. Without it, text shows a page of 100 rows
  and JSON streams every row, so `eggdb row list app.db orders > orders.jsonl` dumps a table.
- `--after <cursor>` starts just after the cursor the page before printed. A cursor names a
  position in the table, not a count, so pages neither repeat nor skip a row while other programs
  write between them: rows added before the cursor are not read, rows added after it are, and
  deleted rows do not appear. Each page reads one snapshot.
- In JSON each row is one object of column to value (integers and booleans as JSON, `NULL` as
  `null`, other values as PostgreSQL prints them), and when `--limit` cut the page a last line
  holds the cursor; with `--limit n`, a script reads at most `n` records and then that line.
- A view has no stored order: it is refused (`not_a_table`, exit 3) with `try: eggdb table
  sample <file> <view>`. A table that is not there is exit 1, `table_not_found`. A cursor that
  is not one, of `table list`, or of another table is a usage error (exit 2).

## Agent memory: `eggdb memory`

```
eggdb memory add <file> <agent> <text>
eggdb memory get <file> <agent> <text> [-n <count>]
eggdb memory delete <file> <agent> <id>
```

What an AI agent remembers, kept by `CREATE EXTENSION eggdb_ai` (D740): `add` remembers a text with its
embedding and prints its id, `get` prints the agent's memories that best match a text (reciprocal rank fusion
of embedding distance and full-text rank, 5 by default, at most 100), and `delete` forgets one memory by id.
Agents never see each other's memories. The same three are MCP tools of `eggdb mcp`: `memory_get` for every
agent, `memory_add` and `memory_delete` with `--allow-write` (D1005).

## RDF and SPARQL: `eggdb rdf`

```
eggdb rdf get <file> <sparql>
eggdb rdf run <file> <sparql>
```

The file's RDF graphs (the collection `rdf0`, the same store `eggdb serve --sparql-listen` serves and `eggdb sql
--sparql` reads): `get` runs one SPARQL 1.1 query (`SELECT`, `ASK`, `CONSTRUCT` or `DESCRIBE`) on a read-only open
and prints SPARQL results TSV, or the SPARQL 1.1 JSON results with `--json` (graphs as N-Triples); `run` runs one
update request in one write transaction and prints the quads it inserted and deleted. Relative IRIs resolve
against `http://eggdb.local/`. The same two are MCP tools of `eggdb mcp`: `rdf_get` for every agent, and `rdf_run`
with `--allow-write`, where an update that deletes (`DELETE`, `CLEAR`, `DROP`, `MOVE`) also needs `confirm: true`
(D1014).

## The property graph and Cypher: `eggdb graph`

```
eggdb graph get <file> <cypher>
eggdb graph run <file> <cypher>
```

The file's property graph (the collection `graph0`, the same graph `eggdb serve --bolt-listen` and
`--gremlin-listen` serve): `get` runs one Cypher query that only reads on a read-only open (a query that writes
is refused before it runs, `graph_error` with Neo4j's `AccessMode` status code); `run` runs one query that may
write in one write transaction, which changes nothing when it fails. Both print the rows tab-separated with the
columns' names first, or one JSON object `{"columns": [...], "rows": [[...]]}` with `--json`, nodes as
`{id, labels, properties}`, relationships as `{id, type, start, end, properties}` and paths as
`{nodes, relationships}`. The same two are MCP tools of `eggdb mcp`: `graph_get` for every agent, and `graph_run`
with `--allow-write`, where a query that deletes or removes (`DELETE`, `DETACH DELETE`, `REMOVE`, `DROP`) also
needs `confirm: true` (D1352).

## Documents: `eggdb document`

```
eggdb document get <file> <namespace> [<query>]
```

The file's document collections (the ones `eggdb serve --mongo-listen` serves to MongoDB drivers), read on a
read-only open. `<namespace>` is `database.collection`; `<query>` is Extended JSON: a filter object (every
document when left out) or an aggregation pipeline array whose stages only read (`$out` and `$merge` are refused,
`document_error`). It prints one document per line in relaxed Extended JSON, or one object `{"documents": [...]}`
with `--json`. The same command is the MCP tool `document_get` of `eggdb mcp`, for every agent (D1353).

## Search indices: `eggdb search`

```
eggdb search get <file> <index> [<body>]
```

Runs one search request body on one of the file's full-text indices (the ones `eggdb serve --es-listen` serves
to Elasticsearch and OpenSearch clients), on a read-only open, exactly as `POST /<index>/_search` answers it,
and prints the JSON response: `took`, `hits` with `_id`, `_score` and `_source`, the total and `aggregations`.
`<body>` is the query DSL as JSON (`query`, `size`, `from`, `sort`, `_source`, `aggs`, `highlight`, `knn`); left
out it is `{}`. A request the API refuses (a missing index, a malformed body) is `search_error` with its HTTP
status and reason. The same command is the MCP tool `search_get` of `eggdb mcp`, for every agent (D1354).

## RESP keys: `eggdb resp`

```
eggdb resp get <file> <command>
```

Runs one Redis-compatible command that reads on the keys `eggdb serve --resp-listen` serves (database 0), on a
read-only open, and prints `{"reply": ...}`: text as a string, bytes that are not UTF-8 as `{"hex": ...}`,
numbers as numbers, nil as `null`, arrays and sets as arrays, maps and pairs as arrays of `[key, value]`. The
command is written as `redis-cli` takes it: split on spaces, with `"double"` and `'single'` quotes keeping spaces.
A command that writes fails on the read-only open; one that blocks (`BLPOP` and the like), subscribes or changes
the connection (`SELECT`, `MULTI`, `CLIENT`) is refused; both are `resp_error`. The same command is the MCP tool
`resp_get` of `eggdb mcp`, offered where the key-value tools are (not under `--tables` or an agent role) (D1355).

## Text-to-SQL: `eggdb question`

```
eggdb question get <file> <endpoint> <model> <question> [--dialect <name>]
```

Asks `<model>` at `<endpoint>` (an OpenAI-compatible chat-completions base URL) for one read-only query that answers
`<question>` from the tables and columns the database shows, in `--dialect` (postgresql by default), through
`eggdb_ai.text_to_sql` (D779), and prints the answer: the SQL, whether it was checked (PostgreSQL answers are checked
with `EXPLAIN`) and any problem. It never runs the query. The endpoint must be allowed by `EGGDB_MODEL_ENDPOINTS`
(D777) and the database needs `CREATE EXTENSION eggdb_ai`. The same command is the MCP tool `question_get` of
`eggdb mcp`, for every agent; give the server a `--time-limit` long enough for the model to answer (D1356).

## SQLite files: `eggdb sqlite`

```
eggdb sqlite diff <file> <other> [--table <table>] [--summary]
eggdb sqlite show <file>
eggdb sqlite restore <file> [new]
eggdb sqlite copy <file> <copy>
```

The work of SQLite's own tools. `diff` prints the SQL that turns the first database into the second (`sqldiff`): rows
are matched by their primary key, or by `rowid` in a table without one, columns added at the end become `ALTER TABLE
… ADD COLUMN`, and a table whose columns differ in another way is made again. Both may be SQLite files or EggDB's.
`--summary` prints a line of counts for each table instead. When two rows swap a value of a `UNIQUE` column the
script needs that index dropped first, as `sqldiff`'s does.

`show` reports how every table and index of an SQLite file uses its pages (`sqlite3_analyzer`): entries, payload,
unused bytes, depth, fan-out and overflow, with the figures again as SQL at the end. `--json` gives an object.

`restore` (also `recover`) reads a damaged SQLite file page by page and brings back the rows it still holds, as SQL on
stdout or in a new SQLite file; the damaged file is only read. Rows of pages that no known table leads to go into
the table `lost_and_found` with the page they were found on. A file that lost its header is read too. Rows of
`WITHOUT ROWID` tables are kept in index pages, and are not brought back.

`copy` (also `rsync`) makes the second file the same as the first while programs use either, as `sqlite3_rsync` does:
it compares hashes of the pages and sends only those that differ, and the copy changes in one transaction. One of
the two may be `[user@]host:path`: `ssh` starts `eggdb` there (`EGGDB_SSH` names another program than `ssh`,
`EGGDB_REMOTE_PROGRAM` where `eggdb` is on that machine). `-` speaks the copy's protocol on stdin and stdout, which is
what runs at the other end. The protocol is EggDB's own, so both ends need `eggdb`.

```sh
eggdb sqlite diff old.db new.db > upgrade.sql
eggdb sqlite restore damaged.db rescued.db
eggdb sqlite copy app.db backup@vault:/srv/app.db
```

## `eggdb shell`

```
eggdb shell <file> [-c <text>]... [--keep-going] [--mode table|expanded|csv] [--dialect postgresql|mysql|sqlite|oracle|sqlserver] [--read-only] [--create]
```

One prompt for everything this page and [sql.md](sql.md) do with a file: the key-value
commands without their `eggdb <command> <file>` prefix, SQL in the PostgreSQL dialect (or
MySQL's, SQLite's, Oracle's or SQL Server's with `--dialect mysql`, `sqlite`, `oracle` or `sqlserver`; `.schema` then prints
that dialect's `CREATE TABLE`, and in Oracle's the open transaction is committed when the shell
ends, as SQL*Plus does; a PL/SQL block or `CREATE PROCEDURE` ends at a line holding `/`,
`EXEC p` runs a procedure, `SET SERVEROUTPUT ON|OFF` switches the `DBMS_OUTPUT` lines printed
before each result, on from the start), `DESC[RIBE] [owner.]name` lists a table's or view's
columns, `PRO[MPT] text` prints a line, and `SPO[OL] file [CRE|REP|APP]` copies what the shell
prints to a file (`.lst` added when the name has no extension) until `SPOOL OFF`,
`COL[UMN] name FOR[MAT] a20|9,999.99 HEA[DING] 'text' NUL[L] 'text' NOPRI[NT]|PRI[NT]|CLE[AR]`
shapes a column of the results (text cut to its width, numbers rounded and right-aligned,
`#` when they do not fit), `COLUMN [name]` lists the settings and `CL[EAR] COL[UMNS]` drops
them), and a few `.` commands. The file stays open for writing while the shell runs (`--read-only`: open
read-only), so other writers get the busy message meanwhile. The design is
[ux/cli.md](ux/cli.md), section 15.

```
$ eggdb shell app.db
EggDB 0.2.0: app.db, open read-write (2 tables)
Type .help for help. SQL ends with ; and .quit or Ctrl-D quits.
app=> put user:1 Ada
app=> get user:1
Ada
app=> select i.name, sum(s.quantity) as sold
app-> from items i join sales s on s.item_id = i.id
app-> group by i.name order by 2 desc;
 name  | sold
-------+------
 egg   |    7
 bread |    1
(2 rows)

app=> begin;
BEGIN
app=*> select 1/0;
ERROR:  division by zero
LINE 1: select 1/0;
               ^
SQLSTATE:  22012
app=!> rollback;
ROLLBACK
app=> .quit
```

**What a line is.** A line that starts with `.` is a shell command. A line whose first word is
`put`, `get`, `del`, `scan`, `ttl`, `expire`, `persist`, `incr`, `decr`, `cas`, `check`, `stats`
or `backup` (lower case) is that key-value command, with the
arguments and options it takes on the command line, split like a shell splits them (`"..."` and
`'...'` hold spaces); `@-` is refused, since stdin is the shell's own. Anything else is SQL,
which continues over lines until a `;` outside quotes, comments and `$$` bodies. `delete` starts
a SQL `DELETE`; the key-value command is `del`. `backup <copy>` copies the shell's own open
database, so it works while the shell holds the file for writing; inside a transaction block it
copies the last commit. `compact` is refused with the command to run after quitting. Shell and
key-value commands are recognised only at the start of a statement, not on its continuation
lines.

**The prompt** is the file's stem with psql's markers: `app=>` for a new statement, `app->` while
one continues, `app'>` and `app">` inside an unfinished string or quoted name, `app=*>` inside a
`BEGIN` block and `app=!>` in a failed one (every statement answers `25P02` until `ROLLBACK`).
`BEGIN` holds the database's write transaction across prompts until `COMMIT` or `ROLLBACK`; a
block still open when the shell ends is rolled back with a `WARNING:`. Inside a block, `put`,
`get`, `del`, `incr`, `decr`, `expire`, `persist`, `cas`, `scan` and `ttl` run in the block's
own transaction, so key-value writes and SQL are all-or-nothing together: `COMMIT` keeps both,
`ROLLBACK` (or a block left open at the end) drops both. Reads see what the block wrote: `get`
and `ttl` its values and times to live, `scan` the keys it put and not the ones it deleted, and
`cas` compares against the block's value. A time to live set in the block counts from the
moment the block's transaction began, takes effect at `COMMIT` and is gone after `ROLLBACK`
(D266, D283). Savepoints cover them too: `ROLLBACK TO SAVEPOINT` undoes the key-value writes
made after the savepoint together with the SQL ones, values, deletions, times to live and
collection entries alike, and keeps what came before it; `RELEASE SAVEPOINT` keeps them in the
block, and savepoints nest (D319). In a failed block they are refused until `ROLLBACK`, and after
a statement fails while a savepoint is set until `ROLLBACK TO SAVEPOINT` or `ROLLBACK`, in
PostgreSQL's dialect; in MySQL's, SQLite's, Oracle's and SQL Server's a failed statement undoes
only itself and they go on (D317); in a
`BEGIN READ ONLY` block the writes are refused while `get`, `scan` and `ttl` read the last
commit; `check`, `stats` and `backup` read the last commit.

```
app=> begin;
BEGIN
app=*> put stock:egg 11
app=*> insert into sales (item_id, quantity) values (1, 1);
INSERT 0 1
app=*> commit;
COMMIT
```

| Shell command | Does |
|---------------|------|
| `.tables` | the tables, one per line |
| `.schema [table]` | the `CREATE TABLE` statements, all or one |
| `.collection [name\|-]` | alone, the key spaces with `*` before the one in use; a name makes `put`, `get`, `del` and `scan` work in that collection, and `-` returns to the default key space (see "Collections") |
| `.mode [table\|expanded\|csv]` | how results print: psql's aligned table (the default; on a terminal a result wider than the window prints expanded), one record per block, or CSV with a header row; no argument shows the mode |
| `.timer [on\|off]` | `Time: 1.234 ms` on stderr after every statement and command |
| `.help` | the commands, keys and the history file |
| `.quit`, `.exit` | leave (so does `Ctrl-D` on an empty line) |
| `\copy t from 'file' [options]` | psql's `\copy`: load a file on this machine into a table, as `COPY t FROM STDIN [options]` (`from stdin` reads the lines that follow, up to `\.`) |
| `\copy {t \| (query)} to 'file' [options]` | unload into a file on this machine (replacing it), or `to stdout` |

**The `sqlite3` shell's commands.** Every dot command of the `sqlite3` shell works here too, and `.help .` lists
them; a name may be shortened while it stays clear (`.tab`, `.q`). In every dialect:

| Command | Does |
|---------|------|
| `.mode MODE [TABLE]` | results as `list`, `csv`, `tabs`, `ascii`, `column`, `table`, `box`, `markdown`, `line`, `json`, `insert`, `quote`, `html` or `tcl`, with `--wrap N`, `--wordwrap on`, `--quote` and `--escape ascii\|symbol\|off`; outside SQLite's dialect `table` and `csv` stay psql's |
| `.headers on\|off`, `.separator COL [ROW]`, `.nullvalue TEXT`, `.width N …` | how those modes print |
| `.output [FILE]`, `.once FILE`, `.excel`, `.www` | send the output, or the next result, to a file, a program (`\|cmd`), the spreadsheet or the browser |
| `.read FILE` | run the lines of a file, or of a program's output (`.read '\|cmd'`) |
| `.import FILE TABLE` | load a file into a table, made from the first line when it is new; `--csv`, `--ascii`, `--skip N`, `-v` |
| `.dump [PATTERN …]` | the database as SQL (`--data-only`, `--nosys`, `--preserve-rowids` in SQLite's dialect) |
| `.open [--new] [--readonly] FILE` | close this file and go on with another |
| `.bail`, `.echo`, `.stats`, `.trace FILE`, `.log FILE`, `.show`, `.print`, `.prompt`, `.cd`, `.shell`, `.exit CODE` | as in `sqlite3` |

With `--dialect sqlite` also `.backup`, `.save`, `.clone` and `.restore` (SQLite's format), `.schema PATTERN --indent`,
`.fullschema`, `.tables PATTERN`, `.indexes`, `.databases`, `.dbinfo`, `.dbtotxt`, `.dbconfig`, `.limit`, `.eqp on|full`,
`.expert` (indexes the next statement would use, tried on an empty copy of the schema), `.lint fkey-indexes`,
`.parameter set :name value`, `.changes`, `.sha3sum` (the hashes `sqlite3` prints), `.archive` (files in the table `sqlar`),
`.recover`, `.selftest`, `.testcase` and `.check`, `.timeout`, `.progress` and `.auth`. `.schema` and `.tables` then print
as `sqlite3` does. Not there: `.session` and `.load`, which programs reach through EggDB's `libsqlite3`
([c-api.md](c-api.md)), a second `.connection`, and `.backup --append`. Results print in psql's table until `.mode`,
`.headers`, `.separator` or `.nullvalue` asks for `sqlite3`'s own.

| Key | Does |
|-----|------|
| `←` `→`, `Home` `End`, `Ctrl-A` `Ctrl-E` | move by a character, to the start or the end |
| `Alt-B` `Alt-F`, `Ctrl-←` `Ctrl-→` | move by a word |
| `Backspace` `Delete`, `Ctrl-W`, `Ctrl-U` `Ctrl-K` | delete a character, the word before the cursor, to the start or the end |
| `Ctrl-Z` `Ctrl-Y` | undo and redo within the line |
| `Tab` | complete: commands at the start of a line, table names after `FROM`, `JOIN`, `INTO`, `UPDATE`, `TABLE` and `.schema`, the columns of the tables a statement names, SQL keywords and functions, and keys after `get`, `del` and `scan --prefix/--from/--to`; a second `Tab` lists the candidates |
| `↑` `↓`, `Ctrl-R` | the previous and next history entries, and a reverse search |
| `Ctrl-C` | clears the line and an unfinished statement |
| `Ctrl-D` | on an empty line, leaves |
| `Ctrl-L` | clears the screen |

**History** is kept in `$XDG_STATE_HOME/eggdb/history`, else `~/.local/state/eggdb/history`
(macOS too), or `%LOCALAPPDATA%\EggDB\history` on Windows: one entry per statement or command,
the newest 1,000, mode 0600 in a 0700 directory. Empty lines, lines starting with a space,
repeats of the previous entry and `.quit` are not kept. `EGGDB_HISTORY=<path>` moves the file and
`EGGDB_HISTORY=` (set and empty) turns it off.

**COPY.** `COPY t FROM STDIN;` reads its data from the lines that follow, up to a line `\.`
(at the prompt it says so and prompts with `>>`; `Ctrl-D` also ends the data and `Ctrl-C` fails
the copy), and `COPY ... TO STDOUT` prints the rows. When a `COPY` fails in a batch while it
reads its data, the rest of the data, up to `\.`, is skipped, so it never runs as SQL; a `COPY`
refused before its data starts (a missing table, say) leaves the lines to run as SQL, as psql
does. `\copy` reads and writes files with
the shell's own permissions; a file name may be quoted (`'my file.csv'`) and `program` is
refused.

**Batch use.** With `-c` (repeatable, run in order) or with stdin not a terminal, the shell runs
the text as if typed, without banner, prompt, colour or history, and prints results in `table`
mode whatever their width, so the output is stable for scripts. A last statement without `;`
runs at the end of each `-c` text and of stdin. It stops at the first failure with that
failure's exit code (1 for a missing key, 2 for a usage error such as an unknown `.` command, 3
for a SQL error, 4 damaged, 5 busy) unless `--keep-going`, which runs on and exits with the
first failure's code.

```sh
eggdb shell app.db -c "put user:2 Grace" -c "select count(*) from items;"
eggdb shell app.db < session.txt
eggdb shell app.db --mode csv -c "select * from items" > items.csv
```

## `eggdb serve`

```
eggdb serve <file|directory> [--listen <address>] [--mysql-listen <address>] [--tds-listen <address>] [--log-batches] [--user <name>] [--password-file <file> | -] [--database <name>] [--max-connections <count>] [--max-connection-memory <size>] [--memory-limit <size>] [--idle-timeout <seconds>] [--rate-limit <requests>] [--tcp-keepalive <seconds>] [--log-slow-statements <milliseconds>] [--statement-statistics <count>] [--tls-certificate <file> --tls-key <file> | --tls-self-signed] [--tls-min-version <1.2|1.3>] [--tls-client-ca <file>] [--auth-rules <file>] [--metrics-listen <address>] [--mcp-listen <address> --mcp-token-file <file> [--mcp-tables <names>]] [--resp-listen <address> [--resp-max-memory <size>] [--resp-eviction <policy>] [--resp-cluster]] [--memcached-listen <address> [--memcached-max-memory <size>]] [--zookeeper-listen <address>] [--etcd-listen <address>] [--connect-listen <address>] [--es-listen <address> [--es-users <file>] [--es-permission-field <path>]] [--mongo-listen <address> [--mongo-replica-set <name>]] [--bolt-listen <address>] [--gremlin-listen <address>] [--replication-listen <address> [--synchronous-replicas <n>]] [--replica-of <host:port> [--replica-of-ca <file>]] [--replication-peers <host:port,...> [--replication-advertise <host:port>] [--failover-after <seconds>]] [--standby-of <archive directory> [--apply-delay <seconds>]] [--cluster <id=host:port,...> --cluster-node <id> [--cluster-seed] [--cluster-ca <file>]] [--quorum <id=host:port,...> --quorum-node <id> [--quorum-replicas <n,r,w>] [--quorum-resolution <lww|siblings|counter|set>]] [--multi-primary <name=postgresql://...,...> --multi-primary-node <name>] [--moves-listen <address>] [--cdc-webhook <url>] [--otlp-endpoint <url>] [--kafka-listen <address>] [--amqp-listen <address>] [--mqtt-listen <address>] [--sqs-listen <address>] [--nats-listen <address> [--nats-nkey <user nkey>]... [--nats-remote <api prefix>=<address>]...] [--syslog-listen <address>] [--opcua-subscribe <opc.tcp URL>|<node>...]... [--sparkplug-subscribe <mqtt URL>[|group]]... [--modbus-poll <tcp URL>|<ranges>]... [--stomp-listen <address>] [--cql-listen <address>] [--s3-listen <address>] [--dynamodb-listen <address>] [--tenant-databases <open> [--tenant-api-listen <address>]] [--fleet-listen <address>] [--fleet-report <url> [--fleet-cluster <name>] [--fleet-class <class>]] [--couch-listen <address>] [--sync-listen <address>] [--observability-listen <address>] [--rest-listen <address> [--http3-listen <address>]] [--clickhouse-listen <address>] [--trino-listen <address>] [--flight-listen <address>] [--grpc-listen <address>] [--sparql-listen <address>] [--smtp-listen <address>] [--mail-domain <domain>] [--smtp-relay <host:port>] [--imap-listen <address>] [--jmap-listen <address>] [--dav-listen <address>] [--restore-from s3://bucket/prefix] [--page-store s3://bucket/prefix [--page-store-disk <size>]] [--edge-of s3://bucket/prefix [--edge-cache <size>]] [--region <name>] [--idle-exit <seconds>] [--cdc-queue <name>] [--cdc-topic <name>] [--read-only] [--create]
```

Serves the file over the PostgreSQL wire protocol v3, so psql, pgAdmin-style tools and every
PostgreSQL driver connect to it unchanged and run the SQL of `eggdb sql` ([sql.md](sql.md),
"Connecting with psql"). With `--mysql-listen` it also serves MySQL's client/server protocol,
so the `mysql` client and MySQL drivers connect and run MySQL's SQL on the same tables
([sql.md](sql.md), "Connecting with mysql", D106). With `--tds-listen` it also serves SQL
Server's TDS protocol, so Microsoft's `sqlcmd` (go-sqlcmd) connects and runs Transact-SQL
batches on the same tables ([sql.md](sql.md), "Connecting with sqlcmd", D122), and .NET and Java
apps run parameterized statements and transactions through Microsoft.Data.SqlClient and
mssql-jdbc ([sql.md](sql.md), ".NET and Java apps over TDS", D132). The design is [ux/cli.md](ux/cli.md), section 14.

```sh
export EGGDB_PASSWORD='choose-one'
eggdb serve --create app.db
# listening on 127.0.0.1:5432 (PostgreSQL protocol; loopback only without TLS: see --tls-certificate)
#   database     app (app.db, open for writing)
#   user         eggdb (SCRAM-SHA-256), up to 64 connections
#   connect      psql postgresql://eggdb@127.0.0.1:5432/app
#   stop         Ctrl-C
```

Given a directory, the server serves each `<name>.eggdb` file in it as the database `<name>`,
and the first in name order is the default database the other protocols use. While it runs,
a superuser (or a stored role with `CREATEDB`) runs `CREATE DATABASE shop`, which makes
`shop.eggdb` in the directory; clients then connect to `shop` by name over every protocol
(`psql -d shop`, the MySQL handshake's database, the TDS login's database), MySQL's `USE shop`
and `COM_INIT_DB` and T-SQL's `USE shop` move a connection there (SQL Server clients get the
database ENVCHANGE), and `\l`, `pg_database`, `SHOW DATABASES` and `sys.databases` list it at
once. `DROP DATABASE shop` closes and removes the file, and is refused with `55006` (SQL
Server's error 3702) while any connection uses the database, including the one dropping it;
the default database is never dropped. A name is 1 to 63 letters, digits, `_`, `-` or `$`
(`42602` otherwise). Serving a single file, or `--read-only`, creates and drops nothing
(`0A000`). Statements after a `USE` that changes the database in the same batch fail with
`0A000`: send them in the next batch (D270). A connection holding a temporary table (`#work`,
`CREATE TEMPORARY TABLE`) or a session-level lock (`pg_advisory_lock`, `sp_getapplock` with
`@LockOwner = 'Session'`) does not move: `USE` and `COM_INIT_DB` fail with `0A000` (SQL
Server's error 40508, MySQL's 1235) naming what it holds, because the switch would drop and
release them; drop and release them first, or open another connection (D294). This is a
compatibility gap: SQL Server and MySQL keep temporary tables and session locks across a
`USE`, so an application relying on that needs the change described in D294.

| Option | Meaning |
|--------|---------|
| `--listen <address>` | `host:port`, `[::1]:port`, `localhost:port` or a port alone (on `127.0.0.1`); port 0 takes any free port. Default `127.0.0.1:5432`. **Loopback addresses only without TLS**; any address with TLS (below) |
| `--mysql-listen <address>` | also serve MySQL's protocol there, the same forms as `--listen` (MySQL's port is 3306); same user, password and database, `caching_sha2_password` or `mysql_native_password`, and its own `--max-connections`. Like `--listen`, loopback only without TLS; with TLS the client may ask for it (`--ssl-mode=REQUIRED`) |
| `--tds-listen <address>` | also serve SQL Server's TDS 7.4 protocol there, the same forms as `--listen` (SQL Server's port is 1433); same user, password and database as a SQL login, and its own `--max-connections`. Without TLS, **no encryption** (connect with go-sqlcmd's default or `-N disable`, SqlClient's `Encrypt=false`, mssql-jdbc's `encrypt=false`); with TLS, encrypted as the client negotiates (`Encrypt=true`, `Encrypt=Strict` for TDS 8, or login-only from loopback). Loopback only without TLS, like `--listen` |
| `--log-batches` | log the first 200 characters of each TDS batch and RPC call (`sp_executesql` and the prepared-statement procedures) and each transaction manager request to stderr, to see what a client sends; never the login or its password. Off by default |
| `--user <name>` | the one user clients log in as, with SCRAM-SHA-256 (and MySQL's methods on `--mysql-listen`). Default `eggdb` |
| `--password-file <file>` | the password is the file's first line; `-` reads it from stdin. Without it, `EGGDB_PASSWORD`. Never on the command line. SCRAM prepares a password outside ASCII with SASLprep, as libpq does. Prefer the file: `EGGDB_PASSWORD` stays in the server's environment for as long as it runs, where the same user (and on some systems an administrator) can read it, for example through `/proc/<pid>/environ` on Linux |
| `--auth-rules <file>` | how users other than `--user` log in: per user, their stored password (SCRAM-SHA-256, the default), an LDAP simple bind, an OpenID Connect token, a Kerberos ticket over GSSAPI (`gss keytab=<file> [krb_realm=<realm>] [include_realm=1]`, the PostgreSQL protocol only, D1184), the password and an authenticator app's one-time code as `password:code` (`password+totp`, after `CREATE EXTENSION eggdb_mfa`, D1187), a one-time ticket from a SAML sign-in at the REST listener's `/auth/saml/login` (`saml idp_entity=... idp_sso=... idp_certificate=<pem> sp_entity=... acs=...`, D1188), a RADIUS server (`radius radiusservers=host radiussecrets=secret`), the operating system's name for the client (`peer` on the local socket, `ident` over the network), or never. The file may be a PostgreSQL `pg_hba.conf` instead ([below](#sign-in-rules-as-pg_hbaconf)); LDAP, RADIUS and tokens only over TLS or the local socket ([sql.md](sql.md#roles-and-privileges), D185) |
| `--user-maps <file>` | the maps that `map=` in the rules names, as PostgreSQL's `pg_ident.conf` writes them: which database users a certificate's, Kerberos', `peer` or `ident` name may sign in as |
| `--metrics-listen <address>` | serves Prometheus metrics at `http://<address>/metrics` (default port 9187) over our own HTTP/1.1: sessions open, statements, errors, commits and rollbacks, and per database the file size, free pages, cache pages, cache hits and misses and the log since the last checkpoint, and the syslog messages dropped (`eggdb_syslog_messages_dropped_total`: too long, badly framed, or refused by the `syslog` table). A database whose change archive ships to a bucket also has `eggdb_change_archive_shipped_commit_seconds` (when the newest commit known to be there was made), `eggdb_change_archive_shipping_age_seconds` (how long ago the bucket last held every commit), `eggdb_change_archive_shipping_failing` and `eggdb_change_archive_shipping_failures_total`. The metrics hold no data, but put the address where only your monitoring can reach it |
| `--mcp-listen <address>`, `--mcp-token-file <file>` | serves MCP over Streamable HTTP at `http://<address>/mcp` (default port 8765), read-only, to agents that send the file's token as a Bearer token; each line is `[role] token [time_limit=<seconds>] [calls_per_minute=<n>] [writes=confirmed|none] [keys=<prefixes>]` (a call time limit up to 300 s, default 5, and a quota answered 429 with `Retry-After` when spent, D491); loopback addresses only for now ([mcp.md](mcp.md), D189); `writes=confirmed` also offers that agent the write tools, each destructive statement confirmed by the agent's `confirm: true`, since an HTTP call cannot ask the user in the middle of a call (D522); `keys=session:,cart:` (comma-separated, `0x..` for hex) grants that agent the key tools on keys under those prefixes only, even when it acts as a role, and with `writes=confirmed` the key writes too, as `eggdb mcp --keys` does (D1359) |
| `--mcp-tables <names>` | limits every session of the MCP endpoint to these tables and views, with the names, column lists and filter of `eggdb mcp --tables`, and without the key-value tools; each name must exist when the server starts ([mcp.md](mcp.md), D328) |
| `--resp-listen <address>` | serves the RESP protocol (default port 6379) so `redis-cli` and Redis clients work on the file: strings, hashes, lists, sets and sorted sets with expiry, bitmaps (`SETBIT`, `GETBIT`, `BITCOUNT`, `BITPOS`, `BITOP`, `BITFIELD`), HyperLogLog (`PFADD`, `PFCOUNT`, `PFMERGE`, in the documented `HYLL` string format) and geo commands (`GEOADD`, `GEODIST`, `GEOHASH`, `GEOPOS`, `GEOSEARCH`, `GEOSEARCHSTORE`, `GEORADIUS` and `GEORADIUSBYMEMBER`), blocking pops that wait for a write (`BLPOP`, `BRPOP`, `BLMOVE`, `BRPOPLPUSH`, `BLMPOP`, `BZPOPMIN`, `BZPOPMAX`, `BZMPOP`, `XREAD BLOCK`, served first-come first-served) and their non-blocking forms (`LMOVE`, `RPOPLPUSH`, `LMPOP`, `ZPOPMIN`, `ZPOPMAX`, `ZMPOP`), `AUTH` with the server's password, RESP2 and RESP3; each RESP database is the collection `resp<n>`; loopback addresses only for now (D193, D330, D347); `AUTH <role> <password>` logs in as a stored role, which runs every command as a superuser or a member of `pg_write_all_data`, and only reads (`NOPERM` for a write) as a member of `pg_read_all_data` (D1364); `EGGDB.SQL <statements>` runs SQL (PostgreSQL's dialect) in a session of the connection's own, as its stored role or the server's user, answering a statement's tag, or an array of the column names then each row; while that session holds a `BEGIN` block, the connection's key-value commands run inside the block, so `SAVEPOINT`, `ROLLBACK TO SAVEPOINT`, `ROLLBACK` and `COMMIT` sent with `EGGDB.SQL` take its keys with the SQL changes (other connections see them only after `COMMIT`; blocking pops do not wait there, and an error in one of those commands fails the block as a failed statement does) |
| `--resp-max-memory <size>`, `--resp-eviction <policy>` | keeps the RESP keys' stored bytes under the size (as `maxmemory`), evicting by the policy after each write that crosses it: `allkeys-lru`, `allkeys-lfu`, `allkeys-random`, `volatile-lru`, `volatile-lfu`, `volatile-random`, `volatile-ttl`, or `noeviction` (the default), which refuses writes with `OOM` instead (D193) |
| `--resp-cluster` | answers as a Redis Cluster of one node holding all 16,384 slots, so cluster clients connect and never meet `MOVED`: `CLUSTER INFO`, `SLOTS`, `SHARDS`, `NODES`, `MYID`, `KEYSLOT`, `COUNTKEYSINSLOT` and `GETKEYSINSLOT` (D565). Without it `CLUSTER` answers `cluster support disabled`. `SSUBSCRIBE`, `SUNSUBSCRIBE` and `SPUBLISH` work either way |
| `--memcached-listen <address>` | serves memcached's text protocol and its basic meta commands (default port 11211) on the collection `memcached0`: `set`, `add`, `replace`, `append`, `prepend`, `cas`, `get`, `gets`, `gat`, `gats`, `delete`, `incr`, `decr`, `touch`, `flush_all`, `mg`, `ms`, `md`, `mn`; loopback only, as the protocol has no authentication (D194) |
| `--zookeeper-listen <address>` | serves Apache ZooKeeper's client protocol (default port 2181) on the server's database: sessions with timeouts, persistent, ephemeral and sequential znodes, `create`, `delete`, `exists`, `getData`, `setData`, `getChildren`, `getACL`, `setACL`, `sync`, `check`, `multi`, one-shot data and child watches (re-set after a reconnect); ACLs are kept but not enforced, so it listens only on loopback (D742) |
| `--etcd-listen <address>` | serves etcd's v3 gRPC API (default port 2379) on the server's database over EggDB's own HTTP/2 (D1052): `KV` (`Range` at the current or a past revision with limits, keys or counts only; `Put` and `DeleteRange` with previous values; `Txn` with comparisons of version, create and modify revisions, value and lease, nested transactions included; `Compact`), `Lease` (`LeaseGrant`, `LeaseRevoke`, `LeaseKeepAlive`, `LeaseTimeToLive`, `LeaseLeases`; keys go with their lease when it expires), `Watch` (the history from a start revision, then the stream ends: clients reconnect from the last revision they saw), `Maintenance/Status` and `Cluster/MemberList`. Authentication is not offered yet, so it listens only on loopback |
| `--connect-listen <address>` | serves Kafka Connect's REST API (default port 8083) and runs EggDB's own connectors against the server's Kafka topics (D1055): `GET /`, `GET /connector-plugins`, `PUT /connector-plugins/<plugin>/config/validate`, `GET` and `POST /connectors` (with `?expand=status` and `?expand=info`), `GET`, `PUT` and `DELETE /connectors/<name>` and its `/config`, `/status`, `/tasks`, `/offsets`, `/pause`, `/resume` and `/restart`. The connectors are a file source (each new line of a file to a topic), a file sink (each record of a topic appended to a file) and a topic copy, answering to the Apache file connectors' class names too; each resumes from its stored position after a restart. No authentication, so loopback only |
| `--memcached-max-memory <size>` | keeps the memcached items under the size (memcached's `-m`), counting each item's key, stored bytes and a 48-byte header, and evicts the least recently read or written items after each write that crosses it; `stats` reports `bytes`, `curr_items`, `limit_maxbytes` and `evictions` (D592) |
| `--es-listen <address>` | serves a REST API compatible with Elasticsearch and OpenSearch (default port 9200) on the collection `es0`, so their clients and `curl` can index and search: index create, get, delete and exists, document index, create, get, update (`doc` merged into nested objects or `script`, `upsert`, `doc_as_upsert`, `scripted_upsert`, `detect_noop` answering `noop`, `_source` returning the new document) and delete, `_bulk`, `_search` and `_count` with `match`, `multi_match`, `match_phrase`, `term`, `terms`, `range`, `exists`, `prefix`, `ids` and `bool` queries ranked by BM25, `size`, `from`, multi-field `sort` (`order`, `mode`, `missing`, `_score`, `_doc`) with `sort` values on each hit and `search_after`, `_source` filtering, `q=` and the `terms`, `avg`, `sum`, `min`, `max` and `value_count` aggregations, `_mget` (`docs` or `ids`, `_source` filtering), `_msearch` (NDJSON header and body pairs, each answer with its own `status`), and `_update_by_query` and `_delete_by_query` (`query` or `q=`, `max_docs`, `conflicts`, `scroll_size` documents per transaction, version conflicts counted against the snapshot the query read) with update scripts in a small Painless subset: assignments and `+=` style operators on `ctx._source` fields, `++` and `--`, `ctx.op` set to `noop` or `delete` (`create` or `noop` in a scripted upsert), `remove` and `add`, `params`, and arithmetic and string concatenation (D196, D331, D348); HTTP basic authentication as `--user` with the server's password; loopback only for now (D196) |
| `--es-users <file>` | adds users of the `--es-listen` API who may only read, one per line as `name:sha256-of-password:group,group` (lines starting with `#` skipped); such a user sees only the documents whose permission field names the user, one of the user's groups, or `*`, in searches, counts, aggregations, `_doc`, `_source`, `_mget`, scrolls and points in time, and is refused (`403`) anything that writes; the `--user` account sees every document (D56) |
| `--es-permission-field <path>` | the `_source` field (a dotted path such as `acl.readers`) holding the names allowed to read each document for `--es-users`; a string or an array of strings, `readers` by default; a document without it is hidden from those users (D56) |
| `--mongo-listen <address>` | serves the MongoDB wire protocol (default port 27017) so `mongosh` and MongoDB drivers work on the file: SCRAM-SHA-256 as `--user` with the server's password, as a user `createUser` made, or as a stored role with its own password (a superuser is `root`, a member of `pg_read_all_data` has `readAnyDatabase`, one of `pg_write_all_data` `readWriteAnyDatabase`), databases and collections (stored in the collection `mongo0`), `insert`, `find` with filters, sort, projection, skip, limit and cursors, `update` and `delete` with the query and update operators, `findAndModify`, `count`, `distinct`, `aggregate` (`$match`, `$project`, `$addFields`, `$unset`, `$sort`, `$skip`, `$limit`, `$count`, `$group`, `$unwind`, `$lookup`, `$replaceRoot`, `$sortByCount`), and recorded indexes; loopback only for now (D197) |
| `--mongo-replica-set <name>` | makes the MongoDB-compatible listener a one-member replica set named `<name>` (`hello` gives `setName`, `hosts` and `primary`), so drivers allow multi-document transactions, which stage their writes and apply them together at `commitTransaction` (D566). Without it the listener is a standalone server and refuses `startTransaction` |
| `--archive-changes <directory>` | keeps a continuous archive of every commit in `<directory>` (D1019): each commit's changed keys and their new values are appended and synced before the commit and confirmed after it, so `eggdb backup <file> <backup directory>` with the archive at `<backup directory>/changes` lets `eggdb restore --at <time>` reach any commit. Also taken by `sql`, `shell`, `put`, `del`, `incr`, `decr`, `cas`, `expire`, `persist` and `import`; commits made without it show as a gap no restore crosses. Given `s3://bucket[/prefix]`, the archive is written to `<file>.changes` beside the database and shipped to the bucket every second and once more on closing, under `<prefix>/changes/`, so `eggdb backup <file> s3://bucket/prefix` and `eggdb restore <new> s3://bucket/prefix --at <time>` reach any shipped commit with the first machine gone (#316). Each archive ships under a name of its own, and a restored database leaves its place in the history in `<file>.changes`, so it can ship to the same bucket and a later restore brings back both machines' commits; an earlier `<file>.changes` directory there is moved aside, not deleted. A restore that would leave commits out, because the archive starts after every copy, is refused: archive a new copy. Run only one server from a `.changes` directory, never from a copy of one. A shipment that fails is tried again every second; the server says so on stderr at most once a minute and when it recovers, and `--metrics-listen` shows how far the archive got |
| `--bolt-listen <address>` | serves the Bolt protocol (versions 5.0 and 4.4, default port 7687) so Neo4j drivers connected with `bolt://` run Cypher on the file's property graph (the collection `graph0`): `MATCH`, `OPTIONAL MATCH`, `CREATE`, `MERGE` with `ON CREATE SET` and `ON MATCH SET`, `SET`, `REMOVE`, `DELETE`, `FOREACH`, `UNWIND`, `WITH`, `RETURN` with aggregates, `UNION` and `UNION ALL`, named paths (`p = (a)-[*]->(b)` with `nodes(p)`, `relationships(p)` and `length(p)`, sent to drivers as Bolt paths), `shortestPath()` and `allShortestPaths()`, list comprehensions (`[x IN list WHERE pred \| expr]`) and pattern comprehensions (D333), label predicates (`WHERE n:A:B`, `n:A\|B`, `r:T\|U`, and `(n:A\|B)` in `MATCH`), `CALL { ... }` subqueries, `shortestPath()` as an expression and `MERGE`'s error for a null property value (D351), and `CALL ... YIELD` of the graph algorithms `eggdb.pageRank(iterations, damping)`, `eggdb.connectedComponents()`, `eggdb.labelPropagation(iterations)`, `eggdb.triangleCount()`, `eggdb.nodeSimilarity()` (Jaccard) and `eggdb.shortestPath(from, to, maxHops, directed)` (D248); basic authentication as `--user` with the server's password; each statement commits on its own, so an explicit transaction that wrote cannot be rolled back yet; loopback only for now (D206, D207) |
| `--gremlin-listen <address>` | serves Apache TinkerPop Gremlin clients (default port 8182) over the Gremlin Server WebSocket protocol with GraphSON 3.0 (`application/vnd.gremlin-v3.0+json`) and GraphBinary 1.0 (D1017), on the same property graph as `--bolt-listen`: string scripts (`op: eval`, with bindings) and bytecode (`op: bytecode`) for `V`, `E`, `addV`, `addE` with `from`/`to`, `property`, `has`, `hasLabel`, `hasId`, `hasNot`, `is` with the `P` and `TextP` predicates, `out`, `in`, `both` and their edge forms with `inV`, `outV`, `otherV`, `values`, `id`, `label`, `valueMap`, `elementMap`, `count`, `sum`, `mean`, `min`, `max`, `fold`, `unfold`, `limit`, `skip`, `range`, `dedup`, `order().by()`, `groupCount().by()`, `as`/`select().by()`, `path`, `constant`, `inject`, `drop`, and the branching steps `where`, `not`, `and`, `or`, `union`, `coalesce`, `optional` and `repeat` with `times`, `emit` or `until` (D1016); results in batches of 64 (`batchSize`); SASL `PLAIN` authentication as `--user` with the server's password; loopback only for now (D1011) |
| `--replication-listen <address>` | makes the served file a replication primary (default port 5444, D1024): each commit's key-value changes become a numbered batch, kept in memory (the last 100,000) and shipped to every replica that connects, which acknowledges what it applied; replicas authenticate as `--user` by an HMAC of a fresh challenge keyed with the password's SHA-256, so the password never crosses the wire; off this machine only over TLS (the server's `--tls-certificate`). One database file, not a directory; asynchronous unless `--synchronous-replicas <n>`, with which each commit waits until `n` replicas acknowledged it, up to the write timeout, after which the client is told the commit is durable on the primary but not yet on its replicas |
| `--replica-of <host:port>` | makes the served file a replica of the primary at that address (D1024): it applies every batch the primary ships, in order and in one transaction each, keeps its place in the file so a restart continues where it stopped, reconnects after a lost connection, and serves every client read-only. When the file does not exist yet, the replica first copies the primary's database over the same connection (a fresh online backup, checked by its SHA-256) and follows on from that commit; a replica restored from an archived copy of the primary follows on from the copy's commit too, catching up from the primary's change archive (`--archive-changes`) when the primary no longer keeps those batches in memory (D1025). It stops following when its history differs from the primary's or no batch it needs is kept anywhere; then copy it again. A primary on another machine is reached over TLS, verified with `--replica-of-ca <file>` |
| `--replication-peers <host:port,...>` | the replication listeners of the other servers of the group (D1026). With `--failover-after <seconds>`, a replica that hears nothing from its primary for that long asks its peers, and when a majority of the group answers, none of them still reaches the primary and the election picks it (the newest term, then the most applied), it becomes the primary of a new term and tells the peers to follow it at its `--replication-advertise` address; a primary that loses contact with a majority for that long fences itself, refusing writes, so two primaries never take writes at once. A replica also needs `--replication-listen` to answer its peers. `SWITCHOVER TO 'host:port'`, sent to the primary by a superuser, hands the role over without losing a commit: the primary stops taking writes, waits until that peer applied its last batch, promotes it in the next term and follows it |
| `--cluster <id=host:port,...>` `--cluster-node <id>` | runs this server as one voter of a Raft cluster (D1036 to D1038): every voter's id and the address it listens on for the cluster's own traffic, and this server's id among them. Each server keeps its term, vote and log in its database file, the leader lets clients write and proposes each commit's batch, a commit returns once a majority of the voters stored it, and followers apply committed batches and refuse writes with the leader's id. A leader is elected again when it is lost. Addresses off this machine need TLS (`--tls-certificate` and `--tls-key`, and `--cluster-ca <file>` to check the peers' certificates). `--cluster-seed` copies the leader's database into the file before it opens, for a new voter, for one that fell behind the log the cluster keeps, or for one whose last writes as leader were lost; the server says when it needs it |
| `--quorum <id=host:port,...>` `--quorum-node <id>` | runs this server as one node of a leaderless cluster (D225, D1097): every node's id and address, and this server's id among them. Any node takes reads and writes for any key, as Dynamo does. Each key lives on `n` nodes chosen by rendezvous hashing, a write returns once `w` of them (or nodes holding hints for those that are down) have it, and a read asks the homes until `r` answer and repairs the ones behind. `--quorum-replicas n,r,w` sets them (default up to 3 replicas with majorities), and `--quorum-resolution` sets how concurrent writes meet: `lww` (last writer wins, the default), `siblings` (both kept for the application), `counter` or `set` (merged as CRDTs). Every connection gives the server's password first; addresses off this machine need TLS, and `--cluster-ca <file>` checks the other nodes' certificates. The replica and its hints are kept in the database file's `eggdb.quorum` and `eggdb.quorum_hints` collections; hints are handed off every second and anti-entropy compares Merkle trees with each node every 30 seconds. Clients use `eggdb::cluster::quorum_net::QuorumClient`, or the frames in docs/quorum.md |
| `--multi-primary <name=postgresql://...,...>` `--multi-primary-node <name>` | lets this server and the named ones all take writes to the same SQL tables (D1098): each table enabled with `eggdb_mp.enable` logs its local changes with hybrid-clock stamps, and this server pulls the others' changes every second over the PostgreSQL protocol and applies them by the table's conflict rule, `lww`, `crdt` counters or an application `function`. Installs `eggdb_multi_primary` when it is missing. Goes without `--cluster`, `--replica-of` and `--standby-of`. See docs/multi-primary.md |
| `--page-store s3://bucket/prefix` | keeps the database's pages in object storage, with a local cache of them in the directory named after the server's file plus `.pages` (D1099): the file is cut into 1 MiB chunks stored as objects with a `manifest`; a page is fetched the first time it is read, so a new server starts at once without downloading the database, and every durable commit and checkpoint uploads the chunks it changed, the log's included, then the manifest. The bucket's settings come from `AWS_ENDPOINT_URL`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_REGION`. One server writes a page store at a time; with `--read-only`, any number of stateless compute nodes serve queries from it, each with its own cache, and move to the writer's newest manifest every two seconds when no query is reading (D1101). Goes without `--restore-from`, `--cluster` and `--replica-of` |
| `--region <name>` | this server's region, for the placement rules of `eggdb_placement` (D1105): a writable server records it, so rows whose residency leaves this region out are refused (or, arriving from another server through `--multi-primary`, dropped and logged in `eggdb_placement.transfers`), and an `--edge-of` server serves a copy without the tables and rows its region may not hold. Every server reads its `hot` and `warm` tables through once a minute so their pages stay in memory and on local disk. See docs/placement.md |
| `--edge-of s3://bucket/prefix` `--edge-cache <size>` | an edge server (D1104): serves, read-only, the newest copy `eggdb backup` archived into that bucket, kept in the edge cache (`EGGDB_EDGE_CACHE`, or `eggdb-edge` in the temporary directory) under its SHA-256 and checked before use. Every 30 seconds it reads the bucket's manifest; when a newer copy is listed it downloads it and moves to it once no query is reading the old one. `--edge-cache` caps the bytes the cached copies take: past it, the copies used longest ago are removed, never the one being served. Goes without `--page-store`, `--restore-from`, `--cluster` and `--replica-of` |
| `--page-store-disk <size>` | with `--page-store`, the most the local disk keeps of the store's chunks, such as `20g` (D1103): pages live in three tiers, the hot ones in the page cache in memory (`--cache`), the warm ones in chunk files on disk, and every chunk in object storage. Past the size, the chunks read longest ago leave the disk and are read from the bucket again when needed; chunks changed since the last sync stay until uploaded. No limit by default |
| `--idle-exit <seconds>` | stops the server once no PostgreSQL, MySQL or SQL Server connection has been open for that long, for serverless deployments that scale to zero (D1102): with `--restore-from s3://...` it first archives the database into that bucket (verified, as `eggdb backup` does), so the next start restores it; with `--page-store` the bucket already holds every commit. Under systemd socket activation (`LISTEN_FDS`), the server takes the PostgreSQL listener from the service manager, so the first connection starts it again; on Fly.io Machines, `auto_start_machines` and `auto_stop_machines` do the same. `scripts/cold-start.sh` times both kinds of cold start against their budgets |
| `MOVE SHARD <n> FROM 'host:port'` (SQL) | on a server that replicates (`--replication-listen`, `--replica-of` or `--cluster`), a superuser moves shard `n` of the shard map to this server (D1040): it copies the shard's keys page by page from the server at that address (its replication listener, or its `--cluster` address) while that server keeps serving, applies the changes made meanwhile from its replication batches until a round finds nothing new, publishes the map with this server as the owner and the epoch raised (refused if the map changed meanwhile), and applies the last changes made before the cut-over. The notice says how many keys and changes it took |
| `MOVE TENANT '<tenant>' FROM 'host:port'` (SQL) | moves one tenant's key range (`Database::tenant`, D1047) to this server the same way as `MOVE SHARD`: pages of the tenant's range, catch-up from the old home's batches, then the shard map (which must route by tenant) places the tenant on a new shard owned by this server, with the epoch raised |
| `--moves-listen <address>` and `MOVE DATABASE <name> FROM 'host:port'` (SQL) | for a server of a data directory (a database per tenant), lends its databases to other servers and takes theirs in (D1048): `MOVE DATABASE shop FROM 'db1:5445'`, run by a superuser on the receiving server, copies the database online from that server's move listener while it keeps taking writes, then freezes its writes there for as long as the changes since the copy take to compute and apply, serves the database here, and leaves the old copy fenced with a message naming this server. Off this machine the listener needs TLS. `eggdb_cluster::databases::plan_database_moves` plans which databases to move to even out the bytes per server |
| `SHARD TABLE <table> BY <column> ON '<source>', ...` (SQL) | declares a table whose rows are spread over shard servers, one `eggdb_foreign` source per shard in shard order (D1041); the table is declared with its columns on this coordinator too. A single-table `SELECT` on it then runs through the distributed planner: each shard runs the filter, the partial aggregates by group (`count`, `sum`, `min`, `max`, `avg`), the ordering and the limit, and the coordinator combines their answers and applies `HAVING`, `ORDER BY`, `LIMIT` and `OFFSET`; a filter fixing the shard column to a literal reads that shard alone. `SHOW SHARD FOR <table> KEY '<value>'` names the shard and source a row with that key belongs on, for loading; `UNSHARD TABLE <table>` forgets the declaration. Joins, subqueries, `DISTINCT`, window functions and set operations on a sharded table are refused with SQLSTATE `0A000` |
| `CREATE GLOBAL INDEX <name> ON <table> (<column>) ON '<source>', ...` (SQL) | a global index over a sharded table (D1043): its entries live on the index shards named here, placed by a hash of the indexed value, in each shard's `eggdb_global_index (index_name text, value text, shard_key text)`. A `SELECT` whose filter fixes the indexed column to a literal asks that value's index shard for the matching shard keys and reads only their shards. `SHOW SHARD FOR INDEX <name> VALUE '<value>'` names the index shard an entry goes on; `DROP GLOBAL INDEX <name>` forgets the index |
| `CREATE WORKLOAD QUEUE <name> (CONCURRENCY <n> [, TIMEOUT <milliseconds>])` (SQL) | an admission queue shared by every session of the server (D1050): a session that sets `eggdb.workload_queue` to its name runs each statement only while fewer than `n` of the queue's statements run, waiting in arrival order, and gives up with SQLSTATE `57014` after the timeout (60 s by default). `SHOW WORKLOAD QUEUES` shows each queue's places, running and waiting statements, admissions and timeouts; `DROP WORKLOAD QUEUE` removes one. A query on a sharded table reads all its shards at once, one thread each, and combines their answers here |
| `--standby-of <archive directory>` | makes the served file a standby fed by log shipping (D1027): it applies, in order, every commit of the primary's change archive (`--archive-changes`, D1019) that arrives in the directory, however it gets there (a shared or synced directory in another region), reading it again every second, and serves clients read-only. Start it from `eggdb restore <file> <backup directory>`, which records where the copy stands. With `--apply-delay <seconds>` (up to 30 days) each commit is applied only once it is that old, a delayed standby to recover from a mistake before it reaches it. It stops when the archive shows commits the primary made without archiving them |
| replica freshness | each session on a replica chooses how fresh its reads are (D1028): `SET eggdb.read_freshness` to `eventual` (the default), `bounded_staleness` (caught up with the primary as last heard, no more than `eggdb.max_staleness_ms` ago, 1000 by default), `read_your_writes` or `causal` (at least the token in `eggdb.read_after`, which `SHOW eggdb.replication_token` gives on the primary after a write, or on any replica after a read), or `linearizable` (everything the primary had committed when the statement began, asked of the primary). A statement waits up to `eggdb.freshness_timeout_ms` (5000) and otherwise fails with SQLSTATE 55000 naming what is missing; on a primary every read is fresh |
| `--cdc-webhook <url>` | posts every change captured by `eggdb_cdc` (below, D210) to the `http://` or `https://` URL (its certificate checked against `EGGDB_CDC_CA_FILE` or the system's roots, D869) as a Debezium-style JSON event, oldest first, once a second; an event leaves the outbox only when the URL answers 2xx, so each change arrives at least once and in commit order |
| `--cdc-capture engine` | captures changes without triggers (D1030): every commit's changes to SQL table rows, with each row's stored bytes before and after, are written as one capture record in the same commit, and the `--cdc-webhook`, `--cdc-topic` and `--cdc-queue` sinks receive them as Debezium-style events with full `before` and `after` rows (`c`, `u`, `d`), in commit order and at least once; tables need no `eggdb_cdc` trigger. Each row is described by its table as it was at that commit, so an `ALTER TABLE`, a rename or a `DROP TABLE` made before the delivery changes nothing about the earlier events, and the rows an `ALTER TABLE` only rewrites are no events. A refused event is tried again after 1, 2, 4 … up to 300 seconds, and after 10 refusals it moves to `eggdb_internal.capture_dead_letters` and the ones after it go on (#319). `triggers`, the default, keeps the `eggdb_cdc` extension's trigger capture |
| `--pg-replication` | serves PostgreSQL's logical replication protocol (D1031): a `replication=database` connection may run `IDENTIFY_SYSTEM`, `CREATE_REPLICATION_SLOT <name> [TEMPORARY] LOGICAL pgoutput [EXPORT_SNAPSHOT]` (the exported snapshot holds exactly the state at the slot's consistent point, for the initial copy), `DROP_REPLICATION_SLOT` and `START_REPLICATION SLOT <name> LOGICAL <lsn>`, which streams the committed row changes of the publications named in `publication_names` (made with `CREATE PUBLICATION ... FOR ALL TABLES`, `FOR TABLE ...` or `FOR TABLES IN SCHEMA ...`, D1245) as `pgoutput` messages (protocol versions 1 to 4, D1243; full old rows on updates and deletes; with `streaming 'on'` or `'parallel'`, from protocol 2 and 4, a transaction larger than 64 MB is sent in stream blocks of 4,096 changes before its stream commit; with `two_phase 'on'`, from protocol 3, a transaction committed by `COMMIT PREPARED` is sent with Begin Prepare, Prepare and Commit Prepared under its identifier, all at its commit, since its changes are captured then), so a PostgreSQL subscription, Debezium's PostgreSQL connector or another EggDB's `eggdb follow postgres://...` (across EggDB versions too) can follow this server. It turns on capture without triggers (`--cdc-capture engine`); a slot keeps the captured changes it has not confirmed |
| `--otlp-endpoint <url>` | sends the server's own metrics (the ones `--metrics-listen` shows) to an OpenTelemetry collector over OTLP/HTTP with JSON, `POST <url>/v1/metrics`, at start and then once a minute: counters as cumulative sums, the rest as gauges, each database's as a `database` attribute, under `service.name` `eggdb` (D567), with log lines and slow statements as logs and traces (D666) and protobuf when `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf` (D688). `https://` checks the collector's certificate against `OTEL_EXPORTER_OTLP_CERTIFICATE` (a PEM file) or the system's roots (D868) |
| `--cdc-queue <name>` | delivers every change captured by `eggdb_cdc` into the durable queue `<name>` (created when missing) as a Debezium-style JSON event, oldest first, once a second, at least once; AMQP, STOMP and SQS clients consume it (D217) |
| `--cdc-topic <name>` | delivers every change captured by `eggdb_cdc` into the Kafka topic `<name>` (created with one partition when missing) as one record per Debezium-style JSON event, oldest first, once a second, at least once; Kafka consumers read it from `--kafka-listen`, with or without a consumer group (D527) |
| `--kafka-listen <address>` | serves the Kafka protocol (default port 9092) so Kafka producers and consumers work on the file's topics (the collection `kafka0`): produce record batches, fetch from an offset, list earliest and latest offsets, and metadata, with topics created on first use with one partition; no consumer groups or transactions yet, so consumers assign partitions themselves; clients authenticate with SASL/PLAIN as `--user` with the server's password (`security.protocol=SASL_PLAINTEXT`, `sasl.mechanism=PLAIN`, D493), and topics can be created and deleted with the admin APIs (D492); loopback only, as PLAIN needs TLS beyond it (D213); consumer groups: FindCoordinator, JoinGroup, SyncGroup, Heartbeat, LeaveGroup, OffsetCommit and OffsetFetch, with committed offsets kept in the file (D525), and ListGroups, DescribeGroups and DeleteGroups for `kafka-consumer-groups.sh` (D545); idempotent producers (`enable.idempotence`, InitProducerId) have retried batches written once, with their sequence numbers checked per partition (D546), and transactional producers are refused Consumers of the new group protocol (KIP-848, `group.protocol=consumer`) send `ConsumerGroupHeartbeat` and get their partitions from the server's range assignor, a partition moving only once its old owner has let it go; Metadata answers up to version 12, with topic IDs (D1054) |
| `--amqp-listen <address>` | serves AMQP 0-9-1 (default port 5672) so RabbitMQ clients publish and consume on the file's durable queues (the collection `queue0`): PLAIN login as `--user` with the server's password, channels, the default, direct, fanout and topic exchanges, queue declare, bind, purge and delete, publish, pushed consumers with prefetch, `basic.get`, ack, nack, reject and publisher confirms; heartbeats: the server proposes 60 seconds in `connection.tune`, uses the client's `tune-ok` value (`0` turns them off), sends one every half interval and closes a connection it heard nothing from for two intervals; an unacknowledged message returns to its queue when its consumer goes away; exchanges and bindings are kept while the server runs; the same port serves AMQP 1.0 clients (Qpid Proton, Azure Service Bus and ActiveMQ Artemis client libraries, RabbitMQ 4's AMQP 1.0 clients): SASL PLAIN, links whose address is a queue name (or `/queues/<name>`) in both directions with credit-based flow, multi-frame messages, and the accepted, rejected, released and modified outcomes; message bodies cross as bytes; loopback only for now (D214, D217, D352) |
| `--mqtt-listen <address>` | serves MQTT 3.1.1 and the core of 5.0 (default port 1883): username and password as `--user` with the server's password, publish at QoS 0, 1 and 2, subscribe with `+` and `#` (delivered at most at QoS 1), retained messages kept in the file (the collection `mqtt0`), will messages and keep-alive; no persistent sessions yet; loopback only for now (D215); the same port also takes MQTT over WebSockets: a connection that starts with an HTTP `GET` upgrade is answered with the `mqtt` subprotocol and carries MQTT in binary frames (D517) |
| `--sqs-listen <address>` | serves an SQS-compatible endpoint over HTTP (default port 9324) in the AWS JSON 1.0 protocol that current AWS SDKs use: every request must carry an AWS Signature Version 4 made with the access key `--user` and the secret key the server's password, dated within 15 minutes of the server's clock; create, look up, list, purge and delete queues, send (with a delay), receive (up to 10, with a visibility timeout), delete and return messages, and queue attributes; queue URLs are `http://<address>/000000000000/<name>`; the queues are EggDB's durable queues (the collection `queue0`), the same ones `--amqp-listen` serves; standard queues only, no FIFO queues yet; loopback only for now (D216) |
| `--s3-listen <address>` | serves an S3-compatible endpoint over HTTP (default port 9000) with path-style URLs (`http://<address>/<bucket>/<key>`): every request signed with AWS Signature Version 4 (access key `--user`, secret key the server's password), in the `Authorization` header or as a presigned URL of up to seven days (Signature Version 2 presigned URLs too, as boto3 makes them by default); create, head, list and delete buckets; put (up to 64 MiB, with `Content-MD5` and `x-amz-content-sha256` checked), get with a byte range, head, copy and delete objects, delete many at once, `ListObjects` and `ListObjectsV2` with prefix, delimiter, `encoding-type=url` and continuation; multipart uploads of up to 10,000 parts; user metadata (`x-amz-meta-*`) and content types are kept; objects live in the file (the collection `objects0`) in 256 KiB pieces; no versioning, ACLs, policies, tagging, lifecycle rules or `aws-chunked` uploads yet; loopback only for now (D219) |
| `--dynamodb-listen <address>` | serves a DynamoDB-compatible endpoint over HTTP (default port 8000) in the JSON protocol AWS SDKs use, signed with AWS Signature Version 4 (access key `--user`, secret key the server's password): `CreateTable` with a partition key and an optional sort key (S, N or B), `DescribeTable`, `ListTables`, `DeleteTable`, `PutItem` (with `attribute_not_exists` conditions), `GetItem`, `UpdateItem` (`SET`, `REMOVE`), `DeleteItem`, `Query` with `=`, `<`, `<=`, `>`, `>=`, `BETWEEN` and `begins_with` on the sort key (parentheses around the conditions allowed, as boto3 writes them), either direction, and `Scan`, both with `Limit` and `ExclusiveStartKey`; items live in the file (the collection `dynamodb0`); no secondary indexes, filter expressions, batch or transaction calls yet; loopback only for now (D241) |
| `--tenant-databases <open>` | when serving a directory, keeps a database per tenant (per user, per customer) for millions of them (D58, D1113): each under `tenants/<aa>/<bb>/<name>.eggdb`, two levels from its name's SHA-256 so no directory grows too large, opened when a session first names it and closed again once more than `<open>` are open and it is among the least recently used no session holds. `CREATE DATABASE` makes a tenant there. Tenants are not listed with the directory's databases; the tenant API lists them a page at a time; with `--key-file` (or `--key-source`), each tenant database gets its own random key, kept in `tenants/tenant-keys.eggkeys` sealed with AES-256-GCM under a key derived from the server's key, and dropping a tenant forgets its key, so its file and every copy of it can no longer be read (crypto-shredding, D1366). A backup of `tenant-keys.eggkeys` from before the drop still holds the key, so the tenant is shredded for good once no such backup is left |
| `--numa` | when serving a directory on a machine with several NUMA nodes, gives each database a home node chosen from its name (the same across restarts and for tenant databases): its page cache lives in that node's memory, and the connection thread serving it runs on that node's CPUs, so every node's memory and processors do work and queries read local memory. The server's log lists each node with its databases. On a machine, or in a container, with fewer than two usable nodes it says so and places nothing; serving a single file with `--numa` is a usage error. Page-cache placement works on Linux and Android |
| `--tenant-api-listen <address>` | serves the tenant lifecycle API (default port 7800; HTTPS off this machine) with the server's password as `Authorization: Bearer`: `POST /tenants` `{"name":"acme","quota_bytes":1073741824}` creates a tenant's database and records it in `eggdb_tenants.registry` in the default database; `GET /tenants?after=&limit=` pages through them; `GET /tenants/<name>` shows its state, quota and size; `POST /tenants/<name>/suspend` and `/resume` refuse and serve it again; `PUT /tenants/<name>/quota`; `POST /tenants/<name>/export` writes a verified copy beside it; `DELETE /tenants/<name>` refuses it at once and removes its file after 7 days. Tenants over their quota are marked `over_quota` and still served |
| `--fleet-listen <address>` | makes this server the control plane of a fleet of EggDB servers (default port 7700; HTTPS off this machine), keeping the inventory in its own file (D58, D1112). Servers report every 30 seconds with `--fleet-report`. The API takes the server's password as `Authorization: Bearer`: `GET /fleet/inventory` lists every server with its version, cluster, region, hardware class and whether it is up; `POST /fleet/upgrades` `{"target":"0.6.0","fractions":[0.1,0.5],"soak_seconds":600}` plans an upgrade in waves (canaries first, one per hardware class and region, never two servers of one cluster in a wave); `GET /fleet/upgrades` shows the plan and its next step (run a wave, wait for a soak, finished, or halt and roll back the servers that failed); `POST /fleet/placements` `{"class":"x86_64-medium-nvme","replicas":3}` chooses up servers of a hardware class, spread over regions |
| `--fleet-report <url>` `[--fleet-cluster <name>] [--fleet-class <class>]` | sends this server's heartbeat to a fleet control plane every 30 seconds with the server's password: its host name, cluster (its own name unless given), `--region`, version, CPU architecture and count, memory and class (derived from the hardware unless given), and says on standard error when the control plane wants it on another version |
| `--couch-listen <address>` | serves a CouchDB-compatible HTTP API (default port 5984; HTTPS off this machine), enough for CouchDB's replication protocol, so CouchDB, PouchDB and other replicators sync with EggDB both ways (D48, D1109): databases (`PUT`, `GET`, `DELETE /{db}`, `_all_dbs`), documents with revisions and conflicts (`GET`, `PUT`, `DELETE`, `POST /{db}`, `open_revs`, `revs=true`), `_changes` (normal and longpoll, `style=all_docs`, `include_docs`, `doc_ids`), `_revs_diff`, `_bulk_docs` with `new_edits: false`, `_bulk_get`, `_all_docs`, `_local` checkpoints and `_ensure_full_commit`. Sign in with HTTP Basic as `--user` and the server's password. Conflicts pick the same winner as CouchDB (the deepest live revision, then the greater hash). Attachments are not supported yet |
| `--sync-listen <address>` | serves offline-first sync for applications' devices over HTTP (default port 7600; HTTPS off this machine, with the server's TLS settings) (D228, D1106): a device's embedded `eggdb_sync::Replica` posts the changes it logged offline to `POST /sync?received=<n>` with `Authorization: Bearer <session token>` and gets the server's newer changes back. A token is a session `eggdb_app_auth` issued, checked for signature, issuer, audience, expiry and sign-out. Each user syncs with a space of their own (the `sync<user id>` collection), so a user's devices share their rows and nobody sees another user's. Conflicts resolve by the newest hybrid-clock stamp per key |
| `--observability-listen <address>` | serves a metrics store over HTTP (default port 8086): InfluxDB line protocol at `/write` (v1, with `precision`) and `/api/v2/write` (v2, `Authorization: Token <password>`), Prometheus remote write at `/api/v1/write`, and the Prometheus query API (`/api/v1/query`, `query_range`, `labels`, `label/<name>/values`, `series`, `status/buildinfo`) for Grafana and other Prometheus clients; sign in with `--user` and the server's password (Basic, Token, or `u` and `p`); points land in SQL tables in the `metrics` schema, one per measurement (or metric) with `time`, a text column per tag and a typed column per field, so SQL reads them too; PromQL covers selectors with `=`, `!=`, `=~` and `!~` (with or without a metric name), `offset`, subqueries (`expr[range:step]`), `rate`, `irate`, `increase`, `delta`, the `*_over_time` functions, `histogram_quantile`, `label_replace`, `label_join`, `vector` and `scalar`, `sum`, `avg`, `min`, `max`, `count`, `group`, `stddev`, `stdvar`, `topk`, `bottomk`, `quantile` and `count_values` with `by` or `without`, arithmetic, comparisons with or without `bool`, `and`, `or` and `unless`, and vector matching with `on`, `ignoring`, `group_left` and `group_right`; each query may hold 50,000,000 samples and is held against `--max-connection-memory` (D334); a metric is a table with a `value` column or `<table>_<field>`; line protocol may be sent with `Content-Encoding: gzip` or `deflate` (D343); no LogQL, TraceQL or OTLP yet; loopback only for now (D220); InfluxDB 1.x's `/query` answers InfluxQL `SELECT` (fields, `*`, `mean`, `count`, `sum`, `min`, `max`, `median`, `percentile`, `spread`, `stddev`, `first`, `last`, `WHERE`, `GROUP BY time()` and tags, `ORDER BY time`, `LIMIT`, `OFFSET`) and `SHOW DATABASES`, `MEASUREMENTS`, `TAG KEYS`, `TAG VALUES`, `FIELD KEYS` and `RETENTION POLICIES` (D521) |
| `--rest-listen <address>` | serves a REST API generated from the tables of the `public` schema (default port 3000), in PostgREST's URL conventions: `GET /<table>?select=...&<column>=<op>.<value>&order=...&limit=...&offset=...` with the operators `eq`, `neq`, `gt`, `gte`, `lt`, `lte`, `like`, `ilike`, `is`, `in` and `not.`, `Prefer: count=exact` for a `Content-Range` total, `POST` an object or an array to insert, `PATCH` and `DELETE` with filters, `Prefer: return=representation` to get the rows back, and `GET /` listing the tables and columns; sign in with `--user` and the server's password over HTTP Basic; every request is SQL as that user, so roles and row security apply; loopback only for now (D235). The same listener serves OGC API - Features under `/ogc/` (D781): `GET /ogc`, `/ogc/conformance`, `/ogc/collections` (each table with a `geometry` or `geography` column, or one named `geom`, `geometry` or `the_geom`), `/ogc/collections/<table>` and `/ogc/collections/<table>/items?limit=&offset=&bbox=west,south,east,north` as GeoJSON features (the `id` column as each feature's id, `/items/<id>` for one) |
| `--http3-listen <address>` | serves the REST API of `--rest-listen` over HTTP/3 on this UDP address as well (default port 443): QUIC version 1 with TLS 1.3 from the server's certificate (`--tls-certificate` and `--tls-key`, or `--tls-self-signed`, which it needs), ALPN `h3`, and QPACK without a dynamic table (D1163) |
| `--clickhouse-listen <address>` | serves ClickHouse's HTTP interface (default port 8123, loopback only until it has TLS): `GET /ping`; a query in the `query` parameter of a `GET` (read-only statements) or in a `POST` body, signed in with `X-ClickHouse-User` and `X-ClickHouse-Key`, HTTP Basic or `user` and `password` parameters; results in the format of its `FORMAT` clause or `default_format` (`TabSeparated` and its `Raw`, `WithNames` and `WithNamesAndTypes` forms, `CSV`, `CSVWithNames`, `JSON`, `JSONCompact`, `JSONEachRow`, `JSONCompactEachRow`, `Values`, `Null`), and `INSERT ... FORMAT` reading TabSeparated, CSV, JSONEachRow or JSONCompactEachRow rows from the body. Queries are PostgreSQL-dialect SQL, with `SHOW TABLES`, `SHOW DATABASES`, `DESCRIBE TABLE` and `EXISTS TABLE` answered from the catalog (D510) |
| `--sparql-listen <address>` | serves the RDF store (D886) over the SPARQL 1.1 Protocol and Graph Store HTTP Protocol (default port 3030, loopback only until it has TLS), signed in with HTTP Basic as the server's user: `/sparql` takes a query by `GET` (`query` parameter) or `POST` (`application/sparql-query`, or a form with `query`), and an update by `POST` (`application/sparql-update`, or a form with `update`); `default-graph-uri` and `named-graph-uri` set the dataset; results are SPARQL JSON, XML, CSV or TSV by `Accept` or `format`, and graphs N-Triples. `/rdf-graphs?graph=<iri>` (or `?default`) reads a graph with `GET`, replaces it with `PUT`, adds to it with `POST` (Turtle, N-Triples, N-Quads or TriG) and clears it with `DELETE`. The quads live in the collection `rdf0`; `--read-only` refuses changes (D889) |
| `--smtp-listen <address>` | receives mail over SMTP (RFC 5321; default port 2525, loopback only until it has TLS) into the email store's `INBOX`, in the collection `mail0`: `EHLO`/`HELO`, `MAIL FROM`, `RCPT TO`, `DATA`, `RSET`, `NOOP`, `VRFY`, `QUIT`, with `SIZE` (25 MiB), `8BITMIME` and `PIPELINING`. It never relays; each message gets `Received`, `Delivered-To` and `Return-Path` fields. Not with `--read-only` (D892) |
| `--mail-domain <domain>` | the account's mail domain (`localhost` by default): its address is `<user>@<domain>`, the JMAP identity sends as it, and mail submitted over JMAP to this domain is delivered straight to the store (D1073) |
| `--smtp-relay <host:port>` | the SMTP server JMAP `EmailSubmission/set` relays mail for other domains through (`EHLO`, `MAIL FROM`, `RCPT TO`, `DATA`); without it, submissions to other domains are refused with `forbiddenToSend` (D1073) |
| `STARTTLS` on `--smtp-listen` and `--imap-listen` | with `--tls-certificate` and `--tls-key` (or `--tls-self-signed`), SMTP offers `STARTTLS` in its `EHLO` answer and IMAP offers it in its capabilities; IMAP then refuses `LOGIN` and `AUTHENTICATE` with `PRIVACYREQUIRED` until the connection is secured (D1075) |
| HTTPS on `--jmap-listen` | with `--tls-certificate` and `--tls-key` (or `--tls-self-signed`), the JMAP listener speaks HTTPS only: every connection is secured before its first request, and a plain-HTTP client gets no answer (D1076) |
| `--imap-listen <address>` | serves the email store over IMAP4rev1 (RFC 3501, with `UIDPLUS`, `MOVE` and `LITERAL+`; default port 1143, loopback only until it has TLS), signed in with `LOGIN` or `AUTHENTICATE PLAIN` as the server's user: mailboxes (`LIST`, `LSUB`, `CREATE`, `DELETE`, `RENAME`, `SUBSCRIBE`, `STATUS`), `APPEND`, `SELECT`/`EXAMINE`, `FETCH` (flags, envelopes, body structures, body sections with partial fetches), `STORE`, `SEARCH`, `EXPUNGE`, `COPY`, `MOVE` and their `UID` forms. Not with `--read-only` (D893) |
| `--jmap-listen <address>` | serves the email store over JMAP (RFC 8620 and RFC 8621; default port 8443, loopback only until it has TLS), signed in with HTTP Basic as the server's user: the session at `/.well-known/jmap`, the API at `/jmap/api` (`Core/echo`, `Mailbox/get`, `Mailbox/query`, `Mailbox/set`, `Email/query`, `Email/get`, `Email/set` for keywords, moves and destroys, `Thread/get`, with result references), and messages at `/jmap/download/a/<blobId>/<name>`. Not with `--read-only` (D894) |
| `--dav-listen <address>` | serves files, calendars and address books over WebDAV (RFC 4918), CalDAV (RFC 4791) and CardDAV (RFC 6352) (default port 5232, loopback only until it has TLS), signed in with HTTP Basic as the server's user, from the collection `dav0`: `OPTIONS`, `GET`, `HEAD`, `PUT` (with `If-Match`/`If-None-Match`), `DELETE`, `MKCOL` (also extended), `MKCALENDAR`, `COPY`, `MOVE`, `PROPFIND`, `PROPPATCH`, `LOCK`/`UNLOCK` (advisory), and `REPORT` (`calendar-query`, `calendar-multiget`, `addressbook-query`, `addressbook-multiget`, `sync-collection`). The user's principal is `/principals/<user>/`, with a `calendar` under `/calendars/<user>/` and `contacts` under `/addressbooks/<user>/`; `/.well-known/caldav` and `/.well-known/carddav` lead there. `--read-only` refuses changes (D895) |
| `--trino-listen <address>` | serves Trino's client REST protocol (default port 8080, loopback only until it has TLS): `POST /v1/statement` with the statement as the body and the server's user and password in HTTP Basic, results with Trino's type names and signatures in pages of 10,000 rows followed through `nextUri` (`DELETE` cancels), update counts, Trino's error objects, and `GET /v1/info`. Statements are PostgreSQL-dialect SQL (D511) |
| `--flight-listen <address>` | serves Arrow Flight SQL over gRPC and HTTP/2 (default port 32010, loopback only until it has TLS): `GetFlightInfo` and `DoGet` for statement queries, prepared statements and the catalog, table, schema and table type commands, `DoPut` for updates, `DoAction` to create and close prepared statements, results as Arrow record batches; sign in with HTTP basic authentication as `--user` with the server's password, or with the bearer token `Handshake` returns (D29, D1000) |
| `--grpc-listen <address>` | serves a gRPC API generated from the `--rest-listen` schema's tables over HTTP/2 (default port 50051): per table a service `eggdb.v1.<Table>Service` with `List` (server streaming, with `limit`, `offset`, `order_by` and equality `where`), `Get`, `Insert`, `Update` and `Delete`; the `.proto` file is at `GET /grpc/eggdb.proto` on the REST listener; sign in with the REST API's `authorization` metadata, basic or bearer (D1177) |
| `--restore-from s3://bucket/prefix` | when the database file does not exist, restores the newest copy `eggdb backup` archived into that bucket (checked against its SHA-256) and replays the changes shipped beside it (`--archive-changes s3://...`) before serving, so a new machine with an empty disk starts from the latest archive; with `eggdb backup <file> s3://...` run on a schedule, the bucket holds the state and any machine can serve it (D226) |
| `--nats-listen <address>` | serves the NATS client protocol (default port 4222): `CONNECT` with `user` as `--user` and `pass` as the server's password, publish with or without headers, subscribe with `*` and `>` wildcards and queue groups, request and reply, auto-unsubscribe after a number of messages, verbose mode and `echo`; core delivery is at most once, as core NATS does; JetStream's streams and durable pull and push consumers keep messages in the database and redeliver them until acknowledged (D722); loopback only for now (D216) |
| `--nats-nkey <user nkey>` | lets a NATS client sign in with that user NKey (a public key beginning with `U`) by signing the server's nonce, as `nats` clients do with an `.nk` seed file; repeat it for more keys (D617) |
| `--extension-listen <extension>=<address>` | serves the wire protocol of an installed extension that came as a WebAssembly module (default port 7400; loopback only without TLS): the module gets each client's bytes and answers from its sandbox, 30 seconds and its fuel at most per message, and runs SQL only as a user that signed in ([sql.md](sql.md) "Extensions in WebAssembly"); repeat it for more extensions |
| `--nats-remote <api prefix>=<address>` | names the NATS server, `host:port` or `user:password@host:port`, that holds the streams a JetStream mirror or source with `"external":{"api":"<api prefix>"}` copies; the server pulls their new messages each second through that server's own JetStream API and keeps its position per origin; repeat it for more servers (D1060) |
| `--syslog-listen <address>` | takes syslog messages over UDP and TCP on the same port (default port 514, which needs administrator rights on most systems; give another such as `127.0.0.1:5514`): RFC 5424 and the RFC 3164 format older senders write, one message per datagram or framed on TCP by octet counting or line ends (RFC 6587); each message becomes a row of the `syslog` table (`received_at`, `facility`, `severity`, `timestamp`, `hostname`, `app_name`, `procid`, `msgid`, `structured_data`, `message`, and `sender`, the sending address, D499), created at start, so SQL and every protocol read it; messages longer than 16 KiB are dropped over UDP; over TCP the connection is closed; a TCP connection that sends nothing for `--idle-timeout` is closed; a batch the `syslog` table refuses (a changed table, a revoked privilege) gets a log line and its messages are dropped while later batches still land; every dropped message is counted in the metric `eggdb_syslog_messages_dropped_total`; without TLS it listens on loopback only, as syslog has no authentication; with `--tls-certificate` and `--tls-key` (or `--tls-self-signed`) its TCP connections are syslog over TLS (RFC 5425, usually port 6514) and it may listen beyond loopback, taking UDP only on a loopback address (D783); a failed handshake closes the connection and counts as dropped; port 0 is refused, since senders need to know the port (D315) |
| `--opcua-subscribe <opc.tcp URL>\|<node>...` | connects to an OPC UA server (`opc.tcp://[user:password@]host:port[/path]`, port 4840 by default) over a secure channel with the `None` policy, signs a session in anonymously (or with the URL's user and password), subscribes to the Value of each node (`ns=2;s=Temperature`, `i=2258`, ...) every second, and stores each data change as a row of the `opcua_values` table (`received_at`, `endpoint`, `node_id`, `value` as the Variant's JSON, `status`, `source_time`, `server_time`), created at start; a lost connection is retried with a pause that doubles up to 30 seconds, and refused nodes and failures are logged; repeat it for more servers (D1071) |
| `--sparkplug-subscribe <mqtt URL>[\|group]` | subscribes to `spBv1.0/<group>/#` (every group with `+`, the default) on an MQTT broker (`mqtt://[user:password@]host[:port]`, EggDB's own `--mqtt-listen` or any other) and stores each Sparkplug B message's metrics as rows of `sparkplug_metrics` (`received_at`, `group_id`, `message_type`, `edge_node`, `device`, `metric`, `alias`, `metric_time`, `datatype`, `value`, `seq`), decoded by `sparkplug_decode`; birth certificates record aliases in `sparkplug_aliases`, so data messages that carry only aliases are stored with names; reconnects with a pause doubling up to 30 seconds; repeat it for more brokers (D1072) |
| `--modbus-poll <tcp URL>\|<ranges>` | polls a Modbus TCP device (`tcp://host[:port]`, port 502 by default) with `\|unit=<id>`, ranges such as `\|holding=0+10`, `\|input=100+4`, `\|coils=0+16` and `\|discrete=0+8`, and `\|every=<milliseconds>` (1000 by default), storing every bit and register read as a row of `modbus_values` (`received_at`, `device`, `unit`, `kind`, `address`, `value`); exceptions and lost connections are logged and retried; repeat it for more devices (D1072) |
| `--stomp-listen <address>` | serves STOMP 1.2, 1.1 and 1.0 (default port 61613): `CONNECT` or `STOMP` with `login` as `--user` and `passcode` as the server's password, `SEND`, `SUBSCRIBE` with `ack:auto`, `client` (cumulative) or `client-individual` and an optional `prefetch-count`, `ACK`, `NACK`, transactions (`BEGIN`, `COMMIT`, `ABORT`; a commit's queue messages are stored all or none), receipts and `DISCONNECT`; `/queue/<name>` destinations are the durable queues `--amqp-listen` and `--sqs-listen` serve, `/topic/<name>` destinations go to every current subscriber; heart-beats: `CONNECTED` offers `heart-beat:10000,10000`, the server sends a heart-beat every max(10000, the client's second value) milliseconds when the client asks for them, and drops a client that sends nothing for twice max(the client's first value, 10000) milliseconds when it promised them (`0` turns either direction off); loopback only for now (D217, D352) |
| `--cql-listen <address>` | serves Cassandra's CQL native protocol v4 (default port 9042) for Cassandra drivers: the password authenticator with `--user` and the server's password or a stored role and its own, `CREATE`, `ALTER` and `DROP ROLE` (and `USER`), `GRANT` and `REVOKE` of roles and of `SELECT`, `MODIFY`, `CREATE` and `ALL` on a table, a keyspace or all keyspaces, `LIST ROLES` and `LIST ALL PERMISSIONS` (the same roles and privileges SQL has), `QUERY`, `PREPARE`, `EXECUTE` and `BATCH`, and the `system.local`, `system.peers` and `system_schema` tables drivers read; a keyspace is a SQL schema and a CQL table is a SQL table of the same name, so SQL reads and writes the same rows; `CREATE`/`DROP KEYSPACE`, `CREATE`/`DROP TABLE` (with partition and clustering keys and `CLUSTERING ORDER`), `TRUNCATE`, `INSERT` and `UPDATE` as upserts (counters with `c = c + n`), `INSERT ... IF NOT EXISTS`, `DELETE` of rows or columns, `SELECT` with `WHERE`, `IN`, `ORDER BY`, `LIMIT` and `count(*)`, and batches as one transaction; scalar types only (no collections, user-defined types, TTL, `USING TIMESTAMP` or other lightweight transactions yet), every result in one page; loopback only for now (D218) |
| `--database <name>` | the name clients connect to; default the file name without its extension (`app.db` is `app`). Any other name gets `3D000` |
| `--max-connections <count>` | connections served at once; default 64. A connection has a thread while it works, and a PostgreSQL connection that has been quiet for a second outside a transaction gives it back and waits in one event loop with the others, so thousands of idle ones cost memory but no threads. The next one gets `53300 sorry, too many clients already`. At most 16 of them may still be logging in at once, and each has 5 seconds to finish its login. When all 16 are taken, a new connection takes the slot of the oldest that has waited a second or more, and that one is dropped, so idle sockets from another program cannot lock real logins out; only when every one is younger is the new connection refused with `53300` (MySQL 1040, SQL Server 17809). A peer on another machine (over TLS) holds at most 8 of the 16, an IPv6 peer counted by its `/64`. The same limits hold on `--mysql-listen` and `--tds-listen`. A PostgreSQL connection keeps at most 4,096 prepared statements, 4,096 portals and 1 GiB of their text and bound parameters; one more is refused with `54000` and the connection goes on. Messages over 64 KiB, prepared statements, portals and the rows a suspended portal still holds share one memory budget across every listener, `--max-connection-memory` (D254, D284) |
| `--max-connection-memory <size>` | the memory the connections of every listener may hold together, such as `512m` or `8g`; default `4g` (all of memory on 32-bit machines), at least `1m`. It counts what a connection holds beyond its small buffers: requests and messages over 64 KiB, PostgreSQL prepared statements and portals and the rows a suspended portal (`Execute` with a row limit) has not sent yet, MongoDB cursors' remaining documents, RESP, CQL and memcached replies over 64 KiB, every RESP pub/sub message queued for a subscriber that has not read it yet, HTTP request and response bodies over 64 KiB (a chunked upload counted as its chunks arrive; a streamed response holds one 16 KiB chunk plus the rows it is sending), and the messages, unfinished message bodies and deliveries of the Kafka, NATS, STOMP, MQTT, AMQP and Bolt listeners. Past it, PostgreSQL answers `53200 out of memory` (MySQL 1041, SQL Server 701), RESP `-OOM`, MongoDB `ExceededMemoryLimit` (146), CQL `Overloaded` (`0x1001`), memcached `SERVER_ERROR out of memory`, Elasticsearch `429 circuit_breaking_exception`, S3 `503 SlowDown`, DynamoDB `ThrottlingException`, the other HTTP listeners `503` with `Retry-After`, NATS `-ERR 'Server Memory Budget Exceeded'`, STOMP an `ERROR` frame, MQTT 5 `DISCONNECT` `0x97`, AMQP 0-9-1 `506 RESOURCE_ERROR`, AMQP 1.0 `amqp:resource-limit-exceeded` and Bolt `Neo.TransientError.General.MemoryPoolOutOfMemoryError`; Kafka closes the connection. A message too large for what is left ends its connection (memcached skips the value and goes on, an HTTP request gets its refusal), a refused reply or result leaves the connection open (a Bolt `PULL` fails until `RESET`), a STOMP or AMQP consumer is sent the queued messages that fit and the rest wait in their queue unleased and not marked redelivered (one that cannot fit even with nothing else held ends its connection), and a pub/sub message is not queued for a subscriber the budget has no room for (D284, D307) |
| `--memory-limit <size>` | a fixed-memory mode for small machines and containers with a hard memory limit, such as `256m`; at least `16m` (D41, D1086). One size is split: half for the page cache (unless `--cache` says otherwise), an eighth for read transactions' snapshots and a quarter for `--max-connection-memory` (unless given), the rest for statements and the catalog. `--cache` or `--max-connection-memory` at or above the limit is refused. The `eggdb` binary, which uses EggDB's own allocator by default (D1117), also never takes more than the limit from the system. The shares keep normal work well inside it (a write transaction past the page cache fails with `CacheFull`, a connection past its share gets the refusals above, an old snapshot expires with `SnapshotTooOld`), and the allocator is the backstop: an allocation that would still go past the limit stops the process with an out-of-memory error, as Rust does for any failed allocation, instead of letting the operating system's out-of-memory killer pick a process. A build with `--no-default-features` keeps the system allocator, so there the limit bounds the cache, snapshots and connections but not every allocation, and `serve` says so on standard error |
| `--idle-timeout <seconds>` | close a logged-in connection that sends nothing for that long; default 3600 (one hour), `0` never closes it. PostgreSQL clients get `FATAL 57P05 terminating connection due to idle-session timeout`, MySQL clients error 4031, and a TDS connection is closed; the log gets a line. The same value holds on every SQL listener (D254) and on TCP syslog connections (D352) |
| `--rate-limit <requests>` | how many requests a second each client address may send to the HTTP listeners (REST, MCP, S3, DynamoDB, SQS, Elasticsearch, observability and metrics), with bursts of twice that; a request over it is answered `429 Too Many Requests` with `Retry-After` before it reaches the API. Off unless given (D460) |
| `--tcp-keepalive <seconds>` | turns TCP keep-alives on for the connections of every listener (`--listen`, `--mysql-listen`, `--tds-listen` and every other `--*-listen`): after that many seconds without hearing from a client, the operating system probes it every third of that time and drops the connection after three unanswered probes, as Redis's `tcp-keepalive` does, so a client whose machine or network vanished without closing its connection frees its slot and memory; default 300, `0` turns them off, at most 32767. macOS copies keep-alives, the interval and the count to the connections a listener accepts but not the idle time, so there the first probe waits the system's `net.inet.tcp.keepidle` (2 hours by default); NetBSD copies only keep-alives and none of the timing, so there accepted connections use the system's `net.inet.tcp.keepidle`, `keepintvl` and `keepcnt`. On OpenBSD only keep-alives are turned on and the system's timing applies; a system that refuses them gets a line on stderr and the server still starts (D336) |
| `--log-slow-statements <milliseconds>` | log every statement that runs at least that long, on any protocol, to stderr as one line after the UTC time: `slow statement duration_ms=12.345 database=app user=eggdb protocol=postgresql rows=1 query="SELECT * FROM t WHERE id = $1"`; the text has each literal replaced by `$1`, `$2`, ..., so values and passwords never reach the log. `0` logs every statement; off by default. The `log_min_duration_statement` setting still logs a PostgreSQL session's own slow simple queries in full (D286) |
| `--statement-statistics <count>` | how many statement shapes `pg_stat_statements` keeps calls, times and rows for, across every database served; default 5000, as PostgreSQL's `pg_stat_statements.max`, and `0` keeps none. A full table drops its least-called twentieth to take a new statement and counts it in `pg_stat_statements_info.dealloc` (D286) |
| `--socket-dir <directory>` | also accept PostgreSQL connections on a Unix socket in that directory, named `.s.PGSQL.<port>` after `--listen`'s port, so `psql -h <directory> -p <port>` connects; the socket is readable and writable by its owner only, a stale socket file is replaced, and it is removed at stop. On Windows (10 version 1803 or later) it is an `AF_UNIX` socket file whose access list lets only the user running the server in, the stand-in for mode 0600; libpq 14 and later reach it with `psql -h C:\path\to\directory -p <port>`; older Windows gets exit 2 (D267) |
| `--mysql-socket <file>` | also accept MySQL connections on that Unix socket (`mysql --socket=<file>`); needs `--mysql-listen`. On Windows (10 version 1803 or later) it is an owner-only `AF_UNIX` socket file; the mysql client there reads `--socket` as a named pipe, so only drivers that open `AF_UNIX` paths reach it (D267) |
| `--mysql-pipe <name>` | Windows only: also accept MySQL connections on the named pipe `\\.\pipe\<name>`, which the mysql client opens with `mysql --protocol=PIPE --socket=<name>` (`MySQL` when no name is given there); needs `--mysql-listen` and cannot be combined with `--mysql-socket`. Only the user running the server may connect and remote clients are refused; a pipe name another server already holds gets exit 3 (D941) |
| `--tds-pipe <name>` | Windows only: also accept SQL Server connections on the named pipe `\\.\pipe\<name>`; `sql\query` is the name SQL Server's clients open for a local default instance (`sqlcmd -S np:\\.\pipe\sql\query`). Needs `--tds-listen`. Only the user running the server may connect, remote clients are refused, and the pipe is never offered TLS: a client that requires encryption is told it is not available (D942) |
| `--tls-certificate <file>` | PEM certificate chain, the server's first, for TLS on every listener; needs `--tls-key`. A listener without TLS of its own (RESP, the REST APIs, MongoDB, MQTT, NATS and the others) on an address other machines reach ends TLS in front of the protocol server and passes it the connection over loopback; the server still counts each such client by its own address, for connection and rate limits, `CLIENT LIST` and audit records |
| `--tls-client-ca <file>` | PEM certificates of the authorities whose client certificates the TLS listeners ask for and verify (TLS 1.3), so `cert` rules in `--auth-rules` can sign clients in by certificate; a client without one still connects for the other methods. Takes the place of `EGGDB_TLS_CLIENT_CA`, which is still read when the option is absent (D803, D978) |
| `--tls-key <file>` | PEM private key for `--tls-certificate`: PKCS#8, SEC 1 or PKCS#1, P-256 or RSA; read once at start, never on the command line |
| `--tls-self-signed` | make a P-256 certificate at start, in memory, for the listen hosts and `localhost`; a new one each start. Its SHA-256 fingerprint is printed so clients can pin it |
| `--tls-min-version <1.2\|1.3>` | the oldest TLS version accepted; default 1.2 (older JDBC and .NET drivers still need it) |
| `--read-only` | open the file read-only: writes fail with `25006`, and it works beside other readers |
| `--create` | create the file if it is missing |

**HTTP connections (D325).** Every HTTP listener (`--rest-listen`, `--es-listen`, `--s3-listen`,
`--dynamodb-listen`, `--sqs-listen`, `--observability-listen`, `--metrics-listen` and
`--mcp-listen`) speaks HTTP/1.1 as RFC 9112 describes it: a connection stays open for the next
request (HTTP/1.0 clients that send `Connection: keep-alive` too) until the client sends
`Connection: close`, 5 seconds pass without a request, or it has made 100 requests, whose answer
says `Connection: close`; once twelve of a listener's sixteen connections are open, each answer
closes its connection, so idle clients cannot keep new ones out. Requests sent one after another
without waiting (pipelined) are answered in order. Request bodies come with `Content-Length` or
`Transfer-Encoding: chunked` (chunk extensions are ignored and trailers dropped); a request with
both, with two lengths, with a coding other than `chunked`, or with any line framed in a way
another server could read differently is refused with `400` (`501` for a coding EggDB does not
decode, such as `gzip, chunked`) and its connection closed, so no request can be smuggled behind
another. A body past the listener's limit, chunked or not, gets `413`. An HTTP/1.1 request
without exactly one `Host` header gets `400` (HTTP/1.0 may leave it out). The REST API sends the
rows of a `GET` with `Transfer-Encoding: chunked` as it writes them out.

**Compressed request bodies (D343).** `--es-listen`, `--rest-listen` and `--observability-listen`
(except Prometheus remote write, which is snappy by its protocol) decode a body sent with
`Content-Encoding: gzip` (or `x-gzip`, several members too), `deflate` (zlib, or raw DEFLATE) or
several of them stacked, such as `deflate, gzip`, before answering it. The decoded body counts
against the listener's body limit, so a small upload that expands past it (a zip bomb) gets
`413` as soon as it does, and against `--max-connection-memory`, which holds room for it before it is decoded and
whose refusal it gets when the server's connections hold too much already (a body that would
pass the body limit anyway still gets `413`). A body that does not decode or fails its checksum
gets `400`, and another coding (such as `br`) gets `415` with `Accept-Encoding: gzip, deflate`.
`--s3-listen` stores bodies as they are sent.

**TLS, and loopback without it (D161).** Without TLS, `serve` listens only on `127.0.0.1`, `::1`
or another loopback address, so only programs on this machine can connect and no password or
query crosses a network in the clear; any other address exits 2 with `eggdb: cannot listen on
0.0.0.0:5432: it is not a loopback address. … Pass --tls-certificate <file> --tls-key <file>,
or --tls-self-signed`, and clients that ask for TLS are told no. With TLS (EggDB's own TLS 1.3
and 1.2, D23) every listener may use any address, and connections from other machines must use
TLS: PostgreSQL clients with `sslmode=require` or stronger (`SSLRequest` and PostgreSQL 17's
direct TLS with ALPN `postgresql`; SCRAM-SHA-256-PLUS binds the login to the TLS connection),
MySQL clients with `--ssl-mode=REQUIRED` or stronger, and SQL Server clients with `Encrypt=true`
or `Encrypt=Strict`. Programs on this machine may still connect without TLS. With certificate
files the report shows the chain, its names and expiry, and the certificate's fingerprint, and
the `connect` line uses `sslmode=verify-full`:

```sh
eggdb serve app.db --password-file pw.txt --listen 0.0.0.0:5432 --tls-certificate cert.pem --tls-key key.pem
# listening on 0.0.0.0:5432 (PostgreSQL protocol; TLS 1.2 or newer, required from other machines)
#   database     app (app.db, open for writing)
#   user         eggdb (SCRAM-SHA-256), up to 64 connections
#   tls          cert.pem (chain of 2, P-256, expires 2027-03-01) with key.pem, for db.example.com
#   fingerprint  SHA256 A1:B2:…:F0 (the server certificate)
#   connect      psql "postgresql://eggdb@db.example.com:5432/app?sslmode=verify-full"
#   stop         Ctrl-C
```

With `--tls-self-signed` the `tls` line says `self-signed P-256 for <hosts> and localhost, made at
this start (new one each start)`, the connect line uses `sslmode=require`, and the fingerprint is
the one to pin. The JSON line gains `"tls"`, `"loopback_only"` and, with TLS,
`"tls_certificate"` (`"self-signed"` or the file), `"tls_key"`, `"tls_fingerprint_sha256"` (64
lowercase hex digits), `"tls_names"`, `"tls_not_after"` and `"tls_min_version"`.

**Output.** On a terminal, the report above; in a pipe, one JSON line,
`{"listening":"127.0.0.1:5432","host":"127.0.0.1","port":5432,"file":"app.db","database":"app","user":"eggdb","max_connections":64,"read_only":false}`,
so a script reads the port with `jq .port`; with `--mysql-listen` the line also has
`"mysql_listening"` and `"mysql_port"`, and the report a `mysql` line; with `--tds-listen`,
`"tds_listening"` and `"tds_port"`, and an `sqlcmd` line. While it runs, stderr is a log of failures, one per
line: `2026-10-27 09:14:07 UTC  127.0.0.1:53422  password authentication failed for user "bob"`.
Ctrl-C or `SIGTERM` finishes the running statements, ends idle connections with `57P01`, rolls
back open transactions, prints `stopped` (`{"stopped":true,"connections_closed":N}` in JSON) and
exits 0; a second Ctrl-C ends it at once.

**Errors.** No password: exit 2, `serve needs a password for user eggdb: set EGGDB_PASSWORD, or
pass --password-file …`. A port in use: exit 3 with a `try:` line naming the next port. The file
busy (another program has it open for writing): exit 5. While `serve` runs, the file is open for
writing, so `eggdb put`, `sql` and the read-only commands exit 5 meanwhile.

## `eggdb restore`

`eggdb restore` brings a PostgreSQL database over by restoring the dump PostgreSQL already makes
(D13, D118): `pg_dump`'s plain SQL, or the plain SQL that `pg_restore -f dump.sql <archive>`
writes from a custom, directory or tar archive. [migrate.md](migrate.md) is the guide.

A file in SQLite's format given as the dump (`eggdb restore --create app.db app.sqlite`) is
read as `eggdb sql` reads one, with its tables, rows, indexes, views and triggers and the committed
pages in its `-wal` file, and written into the EggDB file; statements EggDB refuses are listed as
skipped (D568).

```sh
pg_dump app > app.sql
eggdb restore --create app.db app.sql
pg_dump app | eggdb restore --create app.db
pg_restore -f dump.sql app.dump && eggdb restore --create app.db dump.sql
eggdb restore app.db app.sql --dry-run
eggdb restore app.db app.sql --keep-going --report restore.json
```

- The dump is read line by line, never whole, and its statements run one at a time, each in its
  own transaction as `psql -f` runs them; a table's `COPY` data loads in one transaction, so it
  must fit in the page cache, which grows with the dump (as for `import --csv`; `--cache` sets
  it).
- `--create` makes a missing file: the restore builds it as `<file>.restoring` and renames it into
  place only when it succeeded, so a failed or interrupted restore leaves no `<file>` (a
  `<file>.restoring` left by a crash is refused; remove it and restore again). Without
  `--create` the file must exist and the restore goes into it; an error then leaves the statements
  before it committed.
- psql's meta-commands in the dump are handled as psql would for what `pg_dump` writes:
  `\connect` is noted (one database per file), `\restrict` and `\unrestrict` must carry the same
  key (`pg_dump` 17.6 and later); every other meta-command is listed and never run.
- Every object EggDB can make is made: materialized views, policies, rules, aggregates, operators,
  collations, publications, subscriptions, foreign data and the rest as well as tables. What it cannot make
  (routines in C, extensions it does not
  have, an object built on one of those or on a role that is not there) is skipped and listed with
  its line in the dump and why; `SET` parameters EggDB does not have and storage settings such as
  `REPLICA IDENTITY` are ignored. A statement that fails only because it uses a skipped object is a
  consequence, listed too. None of these change the exit code.
- `--roles` also runs what a dump says about access: `CREATE`, `ALTER` and `DROP ROLE`, `GRANT`,
  `REVOKE`, and `OWNER TO` for tables, views, sequences and tablespaces. Without it they are
  ignored and counted, everything belongs to the superuser who restores, and a policy for a named
  role is skipped, which leaves its table closed to other roles, never open.
- An error in a supported statement (a `COPY` row breaking a constraint, bad syntax, an
  `INSERT` that fails) stops the restore: stderr gets the error with its detail and the dump's
  line, and the exit code is 3. `--keep-going` lists every error and runs on, then exits 3.
- The report comes at the end in every outcome: counts of what was created and loaded (rows per
  table), and every skipped object, consequence, ignored kind and error. It is text on a
  terminal and one JSON object in a pipe or with `--format json`; `--report <path>` writes it to
  a file (JSON for a `.json` path) and leaves only the verdict line on stdout.
- `--dry-run` runs the real restore on a scratch copy and throws the copy away (D145): the file's
  last commit is copied to `<file>.restoring` as `eggdb backup` copies it (the file is opened
  read-only), or with `--create` the restore builds `<file>.restoring` as usual, and the copy is
  removed instead of renamed. The report is exactly what a real run would report, with its first
  line and verdict in the conditional (`ok: every table and row of the dump would be in
  app.db.`) and `"dry_run":true` in JSON; the exit code is a real run's. The file and its
  sequences do not change. The copy takes the file's size in disk space and time.
- A custom-format archive (it starts with `PGDMP`), a directory or tar archive, or a dump
  compressed with gzip, zstd or lz4 is not read: the command exits 2 before any file is touched
  and prints the exact `pg_restore -f dump.sql <archive>` or decompress command to run first.
- `--dialect sqlserver` (or `mssql`, `tsql`) restores an SSMS Generate Scripts or sqlpackage
  script instead, UTF-16 or UTF-8, batch by batch; its report adds **known differences**, what is
  restored but not as SQL Server had it, and lists sqlcmd's commands as client commands. A SQL
  Server backup (`TAPE`), a BACPAC or other zip, or a binary file is refused by its content with
  the route to a script; a UTF-16 file without `--dialect sqlserver` is refused with that advice
  ([migrate.md](migrate.md)).
- `--dialect oracle` restores a SQL*Plus-style script (SQL Developer or SQLcl exports, `impdp
  ... SQLFILE=` output, installers such as Oracle's sample schemas): statements end at `;` or a
  `/` line, PL/SQL units at a `/` line; `DEFINE`, `&name` substitution, `@`, `@@` and `START`
  (regular files only), `CONNECT` (the schema, never a login) and `EXIT` act, other SQL*Plus
  commands are listed as client commands; users become schemas, PL/SQL runs (procedures,
  functions, packages and triggers are created and anonymous blocks run; a unit that does not
  compile, a block with a substitution variable that has no value and a block calling an
  Oracle-supplied package EggDB does not have are skipped and listed), and a constraint
  disabled and enabled again is dropped and re-added. `--define name=value` (repeat
  it) gives a substitution variable. A Data Pump `.dmp`, `exp` or RMAN file is refused by its
  content with the `impdp ... SQLFILE=` route ([migrate.md](migrate.md#oracle), D127).

```
restored app.sql into app.db (1,204 statements, 2.3 s)
  schemas         2
  tables          14, 1,204,311 rows
  views           3
  sequences       9
  indexes         21
  constraints     17
  comments        4
  skipped         2 (function 1, table 1)
  consequences    1
  ignored         61 (OWNER TO 38, GRANT 20, SET 3)
rows per table
  public.orders  1,180,002
  public.users      12,480
…
ok: every table and row of the dump is in app.db; 2 objects skipped and 1 consequence, listed above.
```

## `eggdb follow`

```
eggdb follow <file> <source-url> [--create] [--schema <list>] [--publication <name>] [--password-file <path>] [--poll <seconds>] [--changes cdc|change-tracking] [--reconnect-for <seconds>] [--until caught-up]
```

Copies a running PostgreSQL or SQL Server database into the file and keeps the file in step with
it until it is stopped, so applications can move to EggDB with no downtime
([migrate.md](migrate.md), D162). The source is `postgres://user@host[:port]/database` with
libpq's `sslmode` and `sslrootcert`, or `sqlserver://user@host[:port]/database` with
`encrypt=yes|strict|no` and `trustServerCertificate` or `sslrootcert`, or
`mongodb://user@host[:port][,more hosts][/database]` with `tls`, `tlsCAFile`, `tlsInsecure` and
`authSource`, or `mysql://user@host[:port]`. The password comes from `PGPASSWORD`, `SQLCMDPASSWORD`,
`MYSQL_PWD` or `MONGODB_PASSWORD`, or
from `--password-file`; one written in the URL is refused, because process listings show it.

A MongoDB source must be a replica set or a sharded cluster, since only those have change
streams. The command opens a change stream on the whole cluster, copies every collection (with
its indexes) of every database but `admin`, `config` and `local` (or only the databases
`--schema` lists) into the file's MongoDB-compatible store, then applies the stream's inserts,
updates, replaces, deletes, drops and renames from the position taken before the copy; each
document is written as the source holds it (`fullDocument: updateLookup`), so changes made during
the copy end up applied once. Each batch of changes and the stream's resume token are written in
one transaction, as the document `mongodb` of `eggdb_follow.state` in that store, and running the
command again resumes from it.

A MySQL source needs `log_bin` on, `binlog_format=ROW` and `binlog_row_image=FULL`, and a primary
key on every followed table; the user needs `REPLICATION SLAVE`, `REPLICATION CLIENT` and `SELECT`.
The command notes the binary log position, copies every table of every database but the system
ones (or the databases `--schema` lists) with its `SHOW CREATE TABLE` definition, then reads the
binary log from that position as a replica would and applies each transaction's row changes as
`REPLACE` and `DELETE` statements by primary key, with the position, in one transaction. A
schema change on a followed database stops the follow (exit 3) and names it.

| Option | Meaning |
|--------|---------|
| `--create` | create the file if it is missing; it must not already hold the source's tables |
| `--schema <list>` | the schemas to copy, comma-separated; default every non-system schema |
| `--publication <name>` | PostgreSQL: use this publication; default `eggdb_follow`, created `FOR ALL TABLES` and dropped when the follow finishes with `--until caught-up` |
| `--password-file <path>` | the source's password is the file's first line |
| `--poll <seconds>` | SQL Server: how often to ask CDC or change tracking for changes; default 5 |
| `--changes cdc\|change-tracking` | SQL Server: read every table through CDC or through change tracking; default CDC for each table with a capture instance of all its columns, change tracking for the rest |
| `--reconnect-for <seconds>` | how long to keep retrying a lost connection to the source, with waits of 1, 2, 4 … up to 60 seconds; default 300, 0 stops at the first loss |
| `--until caught-up` | stop by itself once every change committed so far is in the file |

Before anything is copied it checks every precondition, and it names every table that fails one:
- `wal_level=logical`, and the right to create a replication slot and, unless `--publication` is
  given, a publication;
- a primary key or `REPLICA IDENTITY FULL` on every table;
- with SQL Server, CDC or change tracking on the database, and a capture instance of all its
  columns or change tracking on every table; a table read through CDC needs a primary key.

Progress goes to stderr on a terminal, as fixed lines (connected, publication, slot, schema, one
line per copied table) and then a `following` line with the lag. In a pipe each step is one JSON
line on stdout, with an `event` of `connected`, `slot`, `schema`, `table_copied`, `copied`,
`resumed`, `schema_changed`, `reconnecting`, `reconnected` or `stopped`.

The file keeps the follow's position in `eggdb_follow.state`, written in the same transaction as
the changes. Running the command again on a file that has one (without `--create`) resumes from
it without copying, and refuses a different source (PostgreSQL's system identifier and database,
SQL Server's server and database). With PostgreSQL, columns added, dropped, renamed or retyped on
the source are changed in the file as well; with SQL Server, a change to a followed table's
columns stops the follow (exit 3) and names it.

Ctrl-C or `SIGTERM` finishes the transaction being applied, copies the sequence values, saves
the position and prints a summary ending `ok: … holds every source transaction committed up to
<position>`. It then exits 0. The replication slot and the publication are kept so the same
command resumes; `--until caught-up` drops both when it finishes. If the connection to the
source stays lost for longer than `--reconnect-for`, the file is consistent at the last applied
position and the command exits 3; running it again resumes. The design is
[ux/cli.md](ux/cli.md), section 30, and decision D263.

## `eggdb mcp`

`eggdb mcp <file>` serves the file to an AI agent over the Model Context Protocol on stdin and
stdout (D11, D119, D121); [mcp.md](mcp.md) is the guide. The agent's client starts it:

```sh
claude mcp add mydb -- eggdb mcp /path/to/app.db
claude mcp add mydb -- eggdb mcp /path/to/app.db --allow-write
claude mcp add mydb -- eggdb mcp /path/to/app.db --tables users,orders
claude mcp add mydb -- eggdb mcp /path/to/app.db --time-limit 30
```

- **Read-only unless `--allow-write`.** Each call opens the file read-only and closes it after,
  so the storage refuses any write; between calls the file is free for your own writers. While a
  call runs (at most `--time-limit` seconds, 5 by default, 1 to 300), a program that wants to
  write the file is refused.
- **`--allow-write`** adds `write_sql`: one statement per call that may change the file, in a
  transaction of its own, the file opened read-write for that call only. Destructive statements
  (`DROP`, `TRUNCATE`, dropping a column, constraint or primary key, a column's type change, a
  `DELETE` or `UPDATE` whose `WHERE` does not pin every column of a primary or unique key to
  values, `REPLACE` and upserts, a `MERGE` that updates or deletes) run only after the user
  confirms them: through the client's question when it can ask, otherwise through the agent's
  `confirm: true`. `run_sql` stays read-only. Without `--tables` it also adds `put` (store a key,
  with `ttl` and `collection` as `eggdb put` takes them) and `del` (delete a key, after the same
  confirmation every time) (D328).
- **`--tables <names>`** shows the agent only those tables and views (comma-separated, `name` or
  `schema.name`, `public.` and `dbo.` for the default schema, matched exactly as stored; repeat
  it to add more). Every other table, view and sequence is missing for the agent's SQL in every
  dialect and catalog, a listed view that reads an unlisted table fails as missing, and
  the key-value tools are withdrawn (`limited_to_tables` if called). A sequence comes with the
  table that owns it. Every name must exist when the server starts (exit 1, `table_not_found`,
  with the stored name when only the case differs; with `--allow-write` a name not there yet is
  allowed, for the agent to create) (D156). With `--allow-write` the agent changes only those
  tables: creating, renaming to or changing anything else (a table, view, sequence, schema, type,
  routine or role) is refused with `42501`, a trigger or routine that reaches an unlisted table
  fails as missing, and a listed table that a foreign key or an unlisted view ties to an unlisted
  table cannot change where the change could reach it (a table an unlisted one references
  still takes inserts and changes to other columns); the banner lists those ties (D257, D281).
  A name may carry the only columns to show, `--tables 'orders(id,total)'`: the list must hold
  the primary key, the other columns are unknown to the agent everywhere (`42703`), and that
  table cannot be changed; a list the server cannot serve stops it (exit 1,
  `column_not_found`) (D281).
- **`--keys <prefixes>`** (comma-separated, `0x..` for hex; repeat it to add more) lets the key tools
  (`kv_get`, `kv_scan`, and with `--allow-write` `put`, `del`, `incr`, `cas`, `expire`, `persist`) reach only
  keys of the default key space that start with one of the prefixes, and does so even with `--tables`; any other
  key, a `collection`, and `resp_get` are refused with `outside_key_prefixes` (D1358).
- **`--call-gap <ms>`** (default 100, 0 to 10000, 0 for none): after each call the next one that
  opens the file waits that long, so your own writers get the file between an agent's calls.
- **Tools:** `list_tables`, `describe_table`, `run_sql` (one statement, in `postgresql`, `mysql`,
  `sqlite` or `oracle`), `explain_query`, `sample_rows`, `kv_get`, `kv_scan` (not under
  `--tables`), `row_list`, `write_sql`, `put`, `del`, `incr`, `cas`, `expire` and `persist` (with
  `--allow-write`; the key tools not under `--tables`), `stats` and `check` (as `eggdb stats` and
  `eggdb check --format json` print them) and `backup` (with `--allow-write`: a new file beside
  the database file; the three not under `--tables` or an agent role, D1351), `graph_get` and
  `graph_run` (Cypher on the property graph, `graph_run` with `--allow-write`, D1352), `document_get`
  (a filter or a reading pipeline on a document collection, D1353), `search_get` (one search
  request body on a full-text index, D1354), `resp_get` (one Redis-compatible command that reads,
  not under `--tables`, D1355), `question_get` (text-to-SQL through an allowed model endpoint,
  D1356), and the resource
  `eggdb://schema`.
- **Every call is recorded** in `<file>.mcp-audit.jsonl` before its result is sent; if that file
  cannot be written, `eggdb mcp` does not start.
- stdout carries only protocol messages; one line on stderr says what is served (a short
  report when stderr is a terminal). Closing stdin stops it with exit 0. It exits 3 at start for
  a missing file (it never creates one) or an unwritable audit file, and 3 when a statement it
  cannot stop runs a second past the time limit, after recording it.

## `eggdb audit`

`eggdb audit <file>` lists the calls AI agents made through `eggdb mcp`, from
`<file>.mcp-audit.jsonl`, oldest first, without opening the database:

```
$ eggdb audit app.db -n 3
2026-10-28 09:14:07.123      12 ms  list_tables     ok                    2  {}
2026-10-28 09:14:15.402     18 ms  run_sql         ok                 100+  SELECT id, name FROM users ORDER BY id
2026-10-28 09:14:21.007      1 ms  run_sql         read_only             -  UPDATE users SET name = 'Ada L.' WHERE id = 7
last 3 of 41 calls, 2 errors, by claude-code 2.1.0 (the name the client gave)
```

- One line per record: the time (UTC), the duration, the tool, `ok` or the error code (with the
  SQLSTATE for `sql_error`), the rows returned (`100+` when cut, `-` for an error) and the
  arguments (the SQL as sent, on one line). Lines are cut at 120 columns; control characters in
  logged text are shown escaped (`\u001b`). Server starts and time-limit exits are lines too. A
  confirmed write shows `ok, user confirmed` or `ok, agent confirmed`; a write whose server
  stopped before it finished shows `unknown`, and the summary counts it; a warning is a line of
  its own under its call.
- `-n <count>` (`--limit`) shows the newest lines; the summary on stderr counts every call.
- `--format json` prints the records, re-encoded as ASCII JSON, one object per line, with the client's
  name and version, the protocol version, the SQLSTATE and the result's size.
- No audit file: `no MCP calls yet` on stderr, exit 0. A line that is not a record is reported
  and skipped.

## Sign-in rules as `pg_hba.conf`

`--auth-rules` reads PostgreSQL's own rule file unchanged, for every protocol:

```
# TYPE    DATABASE   USER        ADDRESS        METHOD
local     all        postgres                   peer map=admins
hostssl   shop       +staff      10.0.0.0/8     scram-sha-256
host      all        /^app_      10.1.0.0/16    radius radiusservers="r1,r2" radiussecrets="s3cret"
hostssl   all        all         0.0.0.0/0      cert clientcert=verify-full map=certs
```

- The first line that fits the connection, the database, the user and the address decides. When none does, the client
  is refused, as in PostgreSQL; a file in EggDB's own form (`user method name=value ...`) falls back to the stored password.
- Databases and users take lists, quoted names, `all`, `sameuser`, `samerole`, `+role`, `/pattern` and `@file`; addresses take
  a range, an address with a mask, a machine's name, `all` and `samehost`. `include`, `include_if_exists`, `include_dir` and a
  backslash at a line's end work too.
- Methods: `scram-sha-256` (and `md5`, which asks for the same), `password`, `trust`, `reject`, `peer`, `ident`, `ldap`, `radius`,
  `cert`, `gss` (with `keytab=<file>`), and EggDB's `jwt`, `oauth`, `saml`, `apikey` and `password+totp`. `sspi`, `pam`, `bsd`,
  `samenet` and names of whole domains are refused when the file is read. `ldaptls` and `ldaps` need `ca=<file>`.
- `--user-maps` reads `pg_ident.conf`: `map name-from-outside database-user`, with `/pattern` and `\1`, `all` and `+role`.
- `SELECT * FROM pg_hba_file_rules` and `pg_ident_file_mappings` show what was read, without secrets.
- A RADIUS answer counts only with a valid Message-Authenticator (RFC 3579), so set the server to send one.

## Where the database key comes from: `--key-source`

An encrypted database (D187) opens with its 32-byte key. `--key-file <file>` reads 64 hexadecimal
digits from a file; `--key-source <source>` reads the same key from somewhere else (D1196), as
64 hexadecimal digits or the base64 of 32 bytes:

| Source | Reads the key from |
|--------|--------------------|
| `file:<path>` | a file, as `--key-file` |
| `env:<NAME>` | an environment variable |
| `command:<command line>` | what a program prints (run by `sh -c`, or `cmd /C` on Windows), such as an HSM vendor's tool, or any secret manager's CLI |
| `vault:<URL>#<field>` | a field of a HashiCorp Vault key-value secret (`https://vault:8200/v1/secret/data/eggdb#key`), with the token in `VAULT_TOKEN` and an optional `VAULT_NAMESPACE` |
| `vault-transit:<URL>@<file>` | Vault's Transit engine, which decrypts the wrapped key in the file (`vault:v1:...`) at its decrypt URL (`https://vault:8200/v1/transit/decrypt/eggdb`), so the key never rests unwrapped |
| `aws-kms:<region>@<file>` | AWS KMS, which decrypts the base64 ciphertext blob in the file (`aws kms encrypt ... --output text --query CiphertextBlob`), signed with `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and an optional `AWS_SESSION_TOKEN`; `AWS_ENDPOINT_URL_KMS` points it elsewhere |
| `azure-keyvault:<vault>/<secret>` | an Azure Key Vault secret, with the token in `AZURE_ACCESS_TOKEN` or else from the machine's managed identity |
| `gcp-secret:projects/<p>/secrets/<s>/versions/<v>` | a Google Cloud Secret Manager secret version |
| `gcp-kms:<key name>@<file>` | Google Cloud KMS, which decrypts the base64 ciphertext in the file with the named key; both Google sources take the token in `GOOGLE_OAUTH_ACCESS_TOKEN` or else from the machine's service account |
| `pkcs11:<URI>` | a PKCS#11 token (an HSM, a smart card, SoftHSM), named by an RFC 7512 URI: `pkcs11:token=prod;object=eggdb?module-path=/usr/lib/softhsm/libsofthsm2.so&pin-source=file:/etc/eggdb/pin`. The key is derived on the token (NIST SP 800-108 in counter mode) from a secret that never leaves it, an AES key or a generic secret allowed to sign; without `pin-source` the PIN comes from `EGGDB_PKCS11_PIN`. Adding `&x-eggdb-context=2` derives another key from the same secret, to rotate to |

`https://` sources check the server's certificate against `SSL_CERT_FILE` or the system's roots.
Vault, Vault Transit and `AWS_ENDPOINT_URL_KMS` must be `https://` URLs, unless they name this machine
(`127.0.0.1`, `::1` or `localhost`, such as a local Vault agent): over `http://` the token and the key would
cross the network in clear.

Every encrypted file is encrypted with a random page key of its own, which its header holds encrypted
with the key above. So the key can change in no time, without writing the pages again:
`eggdb compact app.db --key-file old.key --new-key-file new.key --key-only`. Someone who copied the
file and knew the old key can still open that copy; to renew the page key too, leave out `--key-only`.
Each page ends in a 16-byte tag, so a page that was changed, moved or put there by someone without the
key is refused as damaged instead of being read. A file an earlier release encrypted keeps opening, and
its next compaction or key change writes it in this form.

`--key-store <file>` names where the key is kept when there may be none yet: SQL's encryption statements
([sql.md](sql.md#encrypting-the-databases-file)) turn encryption on for a plain file and put a new random key
there, readable by its owner only, and change it there later. With `--key-file`, and with the sources `file:`,
`vault-transit:`, `aws-kms:` and `gcp-kms:`, they change the key in that file, encrypted by the key service where one
is named (AWS needs the KMS key's id in `EGGDB_KMS_KEY_ID`). A new key is written beside the old one as
`<file>.next` before the database takes it, so a crash at any moment leaves a key that opens the file. When a
directory of databases is served, `--key-store <directory>` keeps one key per database, as `<directory>/<name>.key`.

To encrypt a file that holds plain data, or to renew every page's encryption, compact it under the new key:
`eggdb compact app.db --new-key-file new.key` (with `--key-file old.key` for a file already
encrypted). The rewritten file, built beside the old one and renamed over it in one step, holds
every page under the new key; programs reading the file keep reading the old one until they open
it again, now with the new key (D1365). `--new-key-source` takes the new key from any source above,
and `--remove-encryption` writes the file without encryption. The old file's blocks on the disk are free,
not erased. A program that has the database open does the same with `Database::change_key`,
`encrypt_in_place` and `decrypt_in_place`, while it goes on serving.

## Exit codes and errors

| Code | Meaning |
|------|---------|
| 0 | done; `check` found no damage |
| 1 | not found: `get` or `del` of a key that is not there; `table show` or `table sample` of a table that is not there |
| 2 | usage: unknown command or option, missing argument, bad hex, an unreadable `@file`, export file or SQL script |
| 3 | database error: no such file, not an EggDB file, written by a newer EggDB, permission denied, I/O failure, key or value too large, disk full; an export that is not valid, or a key already there (`import`); an output file that exists (`export`, `backup`); a SQL statement that failed (`sql`) |
| 4 | damaged: `check` found damage, or any command read a damaged page |
| 5 | busy: another program has the file open |

Ctrl-C stops the command the way the operating system stops any program: shells report 130.
A `put` either committed or did not. A stopped `scan` can leave its last line cut off, since
output goes out in blocks of 64 KiB and more, so a script that reads a stopped scan should drop a
final line without a newline. Writing to a
closed pipe (`eggdb scan app.db | head`, or `eggdb export app.db | head`) ends the command
quietly with exit 0.

Errors go to stderr as `eggdb: <what happened>: <why>. <what to do>`, never as a Rust debug dump,
and add a `try:` line when the fix is a command:

```
eggdb: cannot open app.db: no such file. Create it with `eggdb create app.db`, or pass --create to put, sql or serve.
  try: eggdb create app.db
eggdb: unknown option '--reverse' for eggdb get
  usage: eggdb get <file> <key> [-C <name>]
  try: eggdb help get
```

When the command line asks for JSON (`--json`, `--format json`), an error is one JSON line on
stderr instead, for scripts and agents: a `code`, its `category` (shared with EggOS: `usage`,
`not_found`, `exists`, `busy`, `refused`, `too_large`, `damaged`, `failed` and the rest), the
same `message`, the `usage` line for a usage error, and the `try:` command as `fix_command`. A
pipe alone keeps the text form. The exit code is the same.

```
{"error":{"code":"not_found","category":"not_found","message":"cannot open app.db: no such file. Create it with `eggdb create app.db`, or pass --create to put, sql or serve.","fix_command":"eggdb create app.db"}}
{"error":{"code":"invalid_arguments","category":"usage","message":"unknown option '--reverse' for eggdb get","usage":"eggdb get <file> <key> [-C <name>]","fix_command":"eggdb help get"}}
```

`eggdb sql --json` reports a failed statement the same way, with the `sqlstate`, `detail`, `hint`
and `position` MCP gives. Every code, its category and its exit are listed in
[ux/command-model.md](ux/command-model.md).

`eggdb help --json` prints every command and the MCP tools as one JSON object: each command's
options, operands, output per format, default formats, most it can do (`read`, `change`,
`destroy`), errors with their exit codes and examples, and each tool's arguments, its CLI twin,
grant and annotations; `eggdb help <command> --json` prints one command, `eggdb help table
--json` one line per verb of the noun, and `eggdb help table list --json` that verb alone.
`other_commands` is an empty array: every command is in the registry.

## Colour

Colour appears only when the stream is a terminal, `NO_COLOR` is unset or empty, and `TERM` is
not `dumb`; on Windows, also only when the console accepts virtual-terminal sequences.
`--color always|never|auto` overrides it. Keys are bold, counts and stamps dim, `ok:` green,
`damaged:` and `eggdb:` red, leaked pages yellow. Values and hex are never coloured, so copying
them stays clean.
