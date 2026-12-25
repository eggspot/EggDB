# Moving a database to EggDB

Moving to EggDB means restoring the backup or dump your database already makes (D13). Nothing of
the old database runs, is wrapped or is copied live (D110): the dump is read, and what it
describes is created in an EggDB file that every dialect and protocol then reads.

| From | How | Status |
|------|-----|--------|
| PostgreSQL | `pg_dump` plain SQL, restored by `eggdb restore` or `psql -f` against `eggdb serve` | this page |
| PostgreSQL CSV, any table | `eggdb import --csv` ([cli.md](cli.md)) | available |
| SQL Server | SSMS Generate Scripts, `sqlpackage /Action:Script`, restored by `eggdb restore --dialect sqlserver` or `sqlcmd -i` against `eggdb serve` | this page |
| Oracle | SQL Developer and SQLcl exports, `impdp ... SQLFILE=` for the DDL and SQLcl CSV for the rows, installers such as Oracle's sample schemas, restored by `eggdb restore --dialect oracle` | this page |

## PostgreSQL

### 1. Export with PostgreSQL's own tools

Take a dump in plain SQL form:

```sh
pg_dump --dbname=app > app.sql
```

`--inserts` and `--column-inserts` (rows as `INSERT` statements instead of `COPY` data) work too,
as do `--schema-only`, `--data-only`, `--table` and `--schema`. Dumps from PostgreSQL 16, 17 and
18 are tested, including the `\restrict` lines that `pg_dump` 17.6 and later write.

If the backup you have is an archive (`pg_dump -Fc`, `-Fd` or `-Ft`), turn it into plain SQL with
`pg_restore`, which needs no server for this:

```sh
pg_restore -f app.sql app.dump
```

EggDB never reads the archive formats themselves: they have no public specification (D13).
`eggdb restore` recognises them and prints this exact command instead of guessing. A dump
compressed with `pg_dump -Z` is refused the same way, with the command that decompresses it
(`gzip -dc app.sql.gz | eggdb restore --create app.db`).

A dump in another encoding than UTF-8 is read in the one its `SET client_encoding` line names:
`pg_dump` writes that line, and writes the database's encoding unless `--encoding` says otherwise.

### 2. Restore into EggDB

```sh
eggdb restore --create app.db app.sql
```

or from a pipe, without a file in between:

```sh
pg_dump --dbname=app | eggdb restore --create app.db
```

`--create` builds the new file as `app.db.restoring` and renames it to `app.db` only when the
whole restore succeeded, so a failed or interrupted restore leaves nothing behind. Without
`--create` the restore goes into an existing file, and an error leaves the statements before it
in place. Each statement runs in its own transaction, as `psql -f` runs it; a table's `COPY` data
loads in one transaction, which must fit in the page cache: the cache grows with the dump up to
1 GiB, and `--cache 4g` gives a very large table more.

The same dump also restores through the PostgreSQL protocol:

```sh
eggdb serve --create app.db --password-file pw.txt &
psql "host=127.0.0.1 user=eggdb dbname=app" -f app.sql
```

psql runs the statements one by one and prints an error for each object EggDB cannot create yet,
then goes on, as it does against PostgreSQL; `eggdb restore` lists the same objects in its report
instead. When a table cannot be created (one with a column of a skipped type), psql
reads its `COPY` data as SQL and may lose the statements after it, as it would against
PostgreSQL: restore such a dump with `eggdb restore`, which skips that data, or take it with
`pg_dump --inserts` for `psql -f`.

### 3. Read the report

`eggdb restore` ends with a report: on a terminal as text, in a pipe (or with `--format json`) as
one JSON object, and with `--report restore.json` in a file while stdout keeps only the verdict.

```
restored app.sql into app.db (1,204 statements, 2.3 s)
  schemas         2
  tables          14, 1,204,311 rows
  views           3
  sequences       9
  indexes         21
  constraints     17
  comments        4
  skipped         2 (function 1, extension 1)
  consequences    1
  ignored         61 (OWNER TO 38, GRANT 20, SET 3)
rows per table
  public.orders  1,180,002
  public.users      12,480
skipped (EggDB does not have them)
  line 19     extension postgres_fdw                    extension "postgres_fdw" is not supported
  line 23     function public.slugify(text)             EggDB has no such language: it runs SQL, PL/pgSQL, …
consequences (fail only because of a skipped object)
  line 2,240  CREATE VIEW public.slugs AS …             uses function public.slugify(text)
ignored
  OWNER TO    38 statements (--roles restores roles, owners and grants)
  GRANT       20 statements
  SET         3 statements: default_toast_compression (not EggDB parameters)
ok: every table and row of the dump is in app.db; 2 objects skipped and 1 consequence, listed above.
```

- **Created**: schemas, tables and their rows, views, sequences (identity columns included),
  indexes, constraints (primary keys, unique, check and foreign keys with their actions,
  `DEFERRABLE INITIALLY DEFERRED` and `NOT VALID` ones kept as such), enum, composite and range
  types, domains with their checks and defaults, array columns, comments, functions and
  procedures in `sql` and `plpgsql` (D158), triggers, which then run as on PostgreSQL,
  partitioned tables and their partitions, tables that inherit from others, materialized views (filled by the dump's `REFRESH`),
  rules, row security policies, event triggers, aggregates, operators and their classes, casts,
  conversions, collations, text search dictionaries and configurations, publications, subscriptions
  (not connected until you enable them, as `pg_dump` writes them), foreign
  servers and tables, extended statistics and the extensions EggDB has.
- **Skipped**: what EggDB cannot create yet, each with its line in the dump (`sed -n '23p'
  app.sql` shows it) and the reason: functions and procedures in other languages (C, Python,
  Perl), base and shell types (`CREATE TYPE name` and
  `CREATE TYPE ... (INPUT = ...)`),
  extensions EggDB does not have, and any other object built on something that is
  not there, such as an aggregate over a C function or a policy for a role that was not restored.
- **Consequences**: statements that failed only because they use a skipped object, such as a view
  over a skipped function or the identity of a skipped table (a table whose `CREATE TABLE` failed
  this way has its rows counted as not restored).
- **Ignored**: roles, `GRANT`, `REVOKE` and `OWNER TO`, unless `--roles` asks for them,
  `ALTER DEFAULT PRIVILEGES`, `SET` of parameters EggDB does not have, storage settings with no
  meaning in EggDB (`REPLICA IDENTITY`, `SET STATISTICS`, `CLUSTER ON`), and psql meta-commands:
  `\connect` (one database per file) and anything else, which is never run.
- **Transaction control** in the dump (`BEGIN`, `COMMIT`, and also `ROLLBACK` and `ABORT`) is
  ignored: each statement commits on its own. Use `--create` for all or nothing.
- **A cut dump** is an error, never a success: one that ends inside a `COPY`'s data before its
  `\.` line, inside a quoted string or comment, or after a `\restrict` with no `\unrestrict`.
- **Errors** stop the restore: a `COPY` row that breaks a constraint, bad syntax in a statement
  EggDB supports, a failed `INSERT`. The message names the dump's line, the data line for a
  `COPY`, with PostgreSQL's wording, detail and SQLSTATE; the exit code is 3. `--keep-going` runs
  on past every error, lists them all and exits 3 at the end.

Skipped objects and consequences do not change the exit code: the verdict line says whether every
table and row of the dump is in the file, or how many of them are.

### 4. Browse it with psql

`eggdb serve` the restored file and point psql at it: `\d`, `\dt`, `\di`, `\dv`, `\ds`, `\dn`,
`\d table`, `\l` and `\du` show the restored tables, indexes, constraints, defaults, views and
sequences as PostgreSQL shows them (`--database` names the database `\l` lists):

```sh
EGGDB_PASSWORD=choose-one eggdb serve shop.db --database shop
PGPASSWORD=choose-one psql -h 127.0.0.1 -U eggdb shop -c '\d customers'
```

Every index shows as `btree`, a unique index as a `UNIQUE` constraint, and `\d+` is not there
yet; [sql.md](sql.md#the-postgresql-catalog) has the details.

### Limits

- Functions and procedures in languages other than `sql` and `plpgsql`, and constraint and event
  triggers, are not created (D110, D158): a database whose rules live in them keeps its data,
  without them.
- One database per file: a `pg_dumpall` script restores, its globals going to the report
  (`CREATE ROLE` and `CREATE DATABASE` skipped, `ALTER ROLE` and `ALTER DATABASE` ignored,
  `\connect` listed as a meta-command), and the tables of all its databases land in the one file;
  restore each database's `pg_dump` into its own file to keep them apart.
- `pg_dump --clean` (with or without `--if-exists`) restores, into a new file or over an earlier
  restore of the same dump: its `DROP` statements and `ALTER TABLE ... DROP CONSTRAINT` run, one
  naming an object that is not there is ignored as "nothing to drop", and `DROP SCHEMA public`,
  `DROP EXTENSION plpgsql`, `DROP DATABASE` and `DROP ROLE` are ignored.
- Large objects (`lo_*`) are not restored.

### Moving with no downtime: `eggdb follow`

Instead of a dump, `eggdb follow` copies a running PostgreSQL 10 or newer (with
`wal_level=logical`) and keeps the copy in step with it. It creates a logical replication slot,
copies the schema and every table from the slot's snapshot, then applies each transaction
PostgreSQL commits, until you stop it. From PostgreSQL 14 it reads `pgoutput`'s protocol 2: a
large transaction is streamed while it runs and kept (in memory up to 64 MiB, then in a
`<file>.follow-<xid>.spool` file next to the database file) until it commits, and dropped, with
any rolled-back savepoint, when it aborts; tuples come in binary when every followed column's type
is one follow reads in binary (the built-in scalar, network and geometric types, arrays, ranges
and multiranges of them, and the source's enums and domains), and in text otherwise. From
PostgreSQL 15 it asks for two-phase messages: a transaction prepared with `PREPARE TRANSACTION`
is kept in the file's follow state until its `COMMIT PREPARED` applies it or its
`ROLLBACK PREPARED` drops it; from PostgreSQL 16 large transactions stream in the parallel form
(protocol 4). A table renamed or moved to another schema on the source is renamed or moved in
the file; a table dropped and created again under the same name is replaced and copied again
from its own snapshot:

```sh
PGPASSWORD=... eggdb follow --create app.db 'postgres://ada@db.example.com/app?sslmode=verify-full&sslrootcert=ca.pem'
# … point applications at `eggdb serve app.db` when the lag is zero, then Ctrl-C the follow
```

Every table needs a primary key or `REPLICA IDENTITY FULL`, and the user needs `REPLICATION`
and a publication: an existing one with `--publication <name>`, or `eggdb_follow`, which the
follow creates `FOR ALL TABLES`. Sequence values are copied again at the stop, because logical
replication does not carry them. `--until caught-up` stops by itself once the copy has every
change committed so far, and then drops the slot and the publication it created.

**Pausing, lost connections and schema changes.** The file keeps the follow's position (in the
table `eggdb_follow.state`), saved in the same transaction as each applied source transaction.
- Ctrl-C keeps the slot: running the same command again (without `--create`) resumes from the
  saved position instead of copying again. A file is only resumed from the database it was
  copied from (PostgreSQL's system identifier and database name). Until you resume, the slot
  holds the source's WAL; `SELECT pg_drop_replication_slot('<slot>')` gives up on it.
- A lost connection is retried with growing waits (1, 2, 4 … up to 60 seconds) for
  `--reconnect-for <seconds>` (default 300; 0 stops at once), each attempt shown as a
  `reconnecting` event; replication restarts from the last applied position.
- Columns added, dropped, renamed or retyped on the source are changed in the file too, from the
  `Relation` messages PostgreSQL sends before the table's next change (a `schema_changed` event
  each). An added column takes its type and default from the source's catalog. A table moved to
  another schema during a follow stops it with a clear message.
- A table the source creates during the follow (with a `FOR ALL TABLES` publication), or adds to
  the publication, is created in the file and copied from a snapshot of its own, as PostgreSQL's
  own subscribers do when they refresh a publication (a `table_added` event): its changes the
  copy already holds are skipped, and its foreign keys are added once the follow has reached the
  copy's position.

Details are in [cli.md](cli.md) under `eggdb follow`, and the design is decisions D162, D263
and D296.

## SQL Server

### 1. Export with SQL Server's own tools

In SQL Server Management Studio, right-click the database, then **Tasks, Generate Scripts**:
script the entire database, and under **Advanced** set **Types of data to script** to *Schema and
data* and **Script Indexes** to *True*; leave **Check for object existence** at *False*. Save to
one file, as Unicode (SSMS's default, UTF-16 with a byte-order mark) or UTF-8.

`sqlpackage /Action:Script` writes a schema-only script with sqlcmd's `:setvar` lines; take the
data from Generate Scripts with *Data only* and restore it after the schema. `bcp` files load
with `eggdb import --dialect sqlserver --csv` (bcp's character format, `bcp ... out -c`), and
`bcp in` and `SqlBulkCopy` load over TDS (see "Bulk loads with bcp and SqlBulkCopy" in sql.md).

EggDB never reads `.bak` or `.trn` backups, BACPAC or DACPAC packages, or `.mdf`, `.ndf` and
`.ldf` files: they have no public specification (D13). `eggdb restore` recognises them by their
content and says what to do: restore the backup (or import the BACPAC with `sqlpackage
/Action:Import`, or attach the files) into a SQL Server you run, then Generate Scripts there.

### 2. Restore into EggDB

```sh
eggdb restore --dialect sqlserver --create shop.db shop.sql
```

`--dialect mssql` and `--dialect tsql` mean the same. The script runs batch by batch (`GO` ends a
batch, `GO 3` repeats it), each statement in its own transaction, through EggDB's Transact-SQL
dialect: `[dbo]` is EggDB's `public` schema, and names are kept in lower case, as `sqlcmd` users
of EggDB see them (D122). sqlcmd's `:setvar` variables are replaced in the lines after the
script's first sqlcmd command; `:r`, `!!` and every other sqlcmd command are listed and never
run. `--create`, `--keep-going`, `--report` and the exit codes work as for a PostgreSQL dump.

An SSMS script also restores through the TDS protocol, with Microsoft's go-sqlcmd:

```sh
eggdb serve --create shop.db --password-file pw.txt --tds-listen 127.0.0.1:1433 &
SQLCMDPASSWORD=secret sqlcmd -S 127.0.0.1,1433 -U eggdb -d shop -N disable -x -i shop.sql
```

go-sqlcmd reads the UTF-16 file by its byte-order mark; `-x` keeps a `$(...)` inside the data as
written. Statements EggDB does not run print an error and sqlcmd goes on (without `-b`); the
report of `eggdb restore` lists the same objects instead. A sqlpackage script restores only
through `eggdb restore`: its own `:on error exit` stops sqlcmd at the first refused batch.

### 3. Read the report

The report is the PostgreSQL one with one more list, **known differences**: what is in the file
but not as SQL Server had it. For each, the script line, the object and the difference:

```
known differences (restored, but not as the source had it)
  line 88   sales.Orders.PlacedAt   values are stored in UTC; their offsets are lost
  line 140  dbo.Products.Margin     computed column not kept
  line 377  FK_OrderLines_Products  not created: existing rows violate it (...)
```

Triggers are created and enabled or disabled as the script says (DDL triggers `ON DATABASE` are
skipped), and stored procedures and functions (`CREATE` and `ALTER PROCEDURE` and `FUNCTION`)
are created and run as on SQL Server (D159); `EXEC` of a user procedure in the script runs it.
Skipped objects (CLR procedures and functions, routines whose body EggDB cannot compile yet,
synonyms, users and roles, batch logic other than existence guards) are listed with their line; `USE`, `CREATE DATABASE`, `ALTER DATABASE`,
`GRANT`, `PRINT`, alias types, extended properties other than `MS_Description` and the like are
counted as ignored; sqlcmd's commands are listed as client commands. Sequences are counted with
the other objects created, and `MS_Description` properties with the comments.

### Limits

- **Never read:** `.bak`, `.trn`, BACPAC, DACPAC, `.mdf`, `.ndf`, `.ldf` (above).
- **Not run:** CLR procedures and functions (`AS EXTERNAL NAME`), procedures and functions whose
  body uses what EggDB does not have yet (sql.md "Transact-SQL procedures and functions"), DDL
  triggers, synonyms and table types; users, logins, roles
  and permissions; rules and bound defaults; Service Broker; full-text, XML, spatial and
  columnstore indexes, and XML schema collections; Transact-SQL batch logic (`IF`, `WHILE`,
  `DECLARE`, `BEGIN ... END`) other than SSMS's *Check for object existence* guards, which run
  (`IF [NOT] EXISTS (...)` or `IF OBJECT_ID(...) IS [NOT] NULL` around one statement, and
  `EXEC sp_executesql N'CREATE VIEW ...'`, counted as the statement they guard; item 47);
  `MERGE`, `DBCC`, `BULK INSERT` and other statements EggDB does not have, which are skipped and
  listed.
- **Kept as SQL Server had them:** `IDENTITY(seed, increment)` with any seed and increment, and
  any `DEFAULT` expression, kept as written and run as Transact-SQL (D147); sequences
  (`CREATE SEQUENCE`, used by `NEXT VALUE FOR` in defaults and queries); `MS_Description`
  extended properties on schemas, tables, views, columns, indexes and constraints, kept as
  comments and shown in `sys.extended_properties` (D148); `SET XACT_ABORT ON`.
- **Kept with their base type:** columns of an alias type (`CREATE TYPE [dbo].[Phone] FROM
  [nvarchar](20) NOT NULL`) take the base type, and its `NOT NULL` when the column says neither;
  each alias type is listed as a known difference (D148).
- **Not kept, and listed as known differences:** computed and `rowversion` columns; a `DEFAULT`
  EggDB cannot keep (one that names a column or holds a subquery, which SQL Server refuses too);
  `xml` columns, kept as `nvarchar(max)` (values as text, no XML methods or schema collections);
  `IDENTITY` on `numeric(p, 0)` with p up to 18, kept as a `bigint` identity column; `IDENTITY`
  on a heap, on a column that is not the first column of the primary key or on a wider `numeric`,
  not kept (the column and its values are, and the table's `SET IDENTITY_INSERT` lines are
  ignored; new rows must give the value); `INCLUDE` columns, a non-unique index's filter and
  `DESC`;
  `datetimeoffset` offsets (values are kept in UTC); non-binary collations (text compares by code
  point); constraints the restored rows violate (not created; one added `WITH NOCHECK` is created and
  stays untrusted, and one turned off with `NOCHECK CONSTRAINT` stays off); an index whose name another table's index already has (EggDB's
  index names are unique per schema, not per table: not created); `SET ANSI_NULLS`,
  `QUOTED_IDENTIFIER` or `ANSI_PADDING OFF`.
- **Not kept, without a note:** default-constraint names; extended properties other than
  `MS_Description`; filegroups and partitioning (`ON [PRIMARY]`, `ON ps(col)`).
- **Tables skipped, with their rows counted:** columns of `sql_variant`, `hierarchyid` or the
  spatial types; tables with `IGNORE_DUP_KEY = ON`, FILESTREAM, sparse, masked, Always
  Encrypted, memory-optimized, temporal or system-versioned columns.
- **Scripts:** UTF-8, or UTF-16 of either byte order with its byte-order mark; three-part names;
  a batch of any size: one over 4 MiB without `GO` is cut at each `;` and before each line that
  starts `INSERT`, `UPDATE` or `DELETE`, outside `BEGIN ... END` and `CASE`, and one statement
  over 4 MiB runs whole only when it is an `INSERT`, `UPDATE` or `DELETE` (any other must be cut
  with `;` or `GO`); `GO 2` and more only after a batch under 1 MiB; a syntax error in one part of
  a batch does not stop the batch's earlier parts, as SQL Server's compile-first would; a cut
  falling between `WITH ... AS (...)` and the statement it starts breaks that statement.
- Behaviour of restored `CHECK`s and views used from another dialect follows that dialect's
  conversions and error numbers (D124).

### Moving with no downtime: `eggdb follow`

`eggdb follow` also copies a running SQL Server database whose change data capture (CDC) or change
tracking is on. It copies the tables, then asks for the changes every `--poll` seconds (default
5), until you stop it:

```sh
SQLCMDPASSWORD=... eggdb follow --create shop.db 'sqlserver://sa@sql.example.com/Shop?encrypt=strict&sslrootcert=ca.pem'
```

Each table is read the way the source records its changes:
- **CDC** when the database has CDC on (`sys.databases.is_cdc_enabled`) and the table has a
  capture instance of all its columns (`cdc.change_tables`). EggDB reads
  `cdc.fn_cdc_get_all_changes_<capture_instance>` for the LSN range from the last one it applied
  (`sys.fn_cdc_increment_lsn`) to `sys.fn_cdc_get_max_lsn()`. A delete removes the row by its
  primary key, an insert or an update's new image replaces it, and an update's old image removes
  the old key, so a changed primary key moves too. When the instance supports net changes with
  the primary key as its row identifier, EggDB reads `cdc.fn_cdc_get_net_changes_<capture_instance>`
  instead (one final row per changed row), once every change the copy could have seen has been
  applied.
- **Change tracking** otherwise, when the database and the table have it on: `CHANGETABLE(CHANGES
  ...)` from the last version applied.
- **CDC of some columns** when the table's only capture instance leaves out columns
  (`@captured_column_list`) and the table has no change tracking: only the captured columns are
  copied and followed, and the `copied` line names the rest. The instance must capture the
  primary key.

`--changes cdc` or `--changes change-tracking` reads every table one way, and names every table
that lacks it before anything is copied. To turn CDC on (it needs SQL Server Agent running, for
the capture job; in the Linux container set `MSSQL_AGENT_ENABLED=true`):

```sql
EXEC sys.sp_cdc_enable_db;
EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'orders', @role_name = NULL;
```

Change tracking needs `ALTER DATABASE ... SET CHANGE_TRACKING = ON` and `ENABLE CHANGE_TRACKING`
on every table instead.

The changes of one poll are applied together, so the copy is consistent at each poll's position
(the change tracking version and the CDC LSN, shown in the summary and in the `stopped` event's
`change_version` and `lsn`), not at each source transaction. CDC sees a change once the capture
job has read it from the log, a few seconds after the commit. Each table's position is saved in
the file with the changes, so after Ctrl-C (or a crash) the same command resumes without copying
again, as long as the server and database are the same. A connection lost between polls is
retried for `--reconnect-for` seconds, like PostgreSQL's, and so is one lost in the middle of a
poll: the poll is read again from the last applied position, so no change is lost or applied
twice. If a table read through change tracking changes its columns on the source, the follow
stops with exit 3 and names the change: make the same change to the table in the file, then
resume. A table read through CDC keeps following: a column dropped on the source is dropped from
the file, and a column added is named (a capture instance keeps the columns it was created with).
To follow the new column, create a second capture instance, as Microsoft describes for column
changes; the follow reads the old instance up to the first change of the new one, switches,
adds the column and fills it from the source, and prints `switched`. Drop the old instance only
after that:

```sql
EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'orders', @role_name = NULL,
  @capture_instance = N'dbo_orders_2';
```

Once `eggdb follow` prints `switched … to dbo_orders_2`, the old instance can go:

```sql
EXEC sys.sp_cdc_disable_table @source_schema = N'dbo', @source_name = N'orders', @capture_instance = N'dbo_orders';
```
 If CDC's cleanup job (or the change retention) removes changes the
follow has not applied yet, it stops with exit 3 and says so; follow again into a new file to
copy the database afresh, and keep the retention longer than any pause in the follow. A CDC table needs a
primary key, and its capture instance must capture it; a table without one can follow through a capture
instance created with `@index_name` on a unique index and `@supports_net_changes = 1`, which then keys its
changes (as a `UNIQUE` constraint in the file) and gives net changes.

A column whose type changes on the source is altered in the file (`retyped column`), for change tracking and
CDC tables alike. A CDC table dropped and created again between two polls is copied again once its new capture
instance has started (`replaced`), and a lost connection during the first copy is retried for
`--reconnect-for` seconds, starting that table's copy again.

## Oracle

### 1. Export with Oracle's own tools

SQL*Plus, SQLcl and SQL Developer cannot connect to EggDB (EggDB has no Oracle wire protocol,
D10), so a schema moves as a script that `eggdb restore --dialect oracle` reads.

- **SQL Developer:** Tools, **Database Export**: DDL and data, data in *insert* format, one file,
  encoding UTF-8, *Include Drop Statements* off. Set the NLS date and timestamp formats first
  (Preferences, Database, NLS: `YYYY-MM-DD HH24:MI:SS` and `YYYY-MM-DD HH24:MI:SS.FF6`), so no
  time of day or century is lost.
- **SQLcl:** `ddl` for the schema, then `set sqlformat insert` with `spool` for the rows; or
  `UNLOAD` per table for CSV, after `ALTER SESSION SET NLS_DATE_FORMAT = 'YYYY-MM-DD HH24:MI:SS'`
  and the timestamp format.
- **A Data Pump `.dmp` file:** EggDB never reads it (no public specification, D13). Write its DDL
  with `impdp` and take the rows from the database it came from:

  ```sh
  impdp system DIRECTORY=dp DUMPFILE=hr.dmp SCHEMAS=hr SQLFILE=hr_tables.sql EXCLUDE=REF_CONSTRAINT,STATISTICS
  impdp system DIRECTORY=dp DUMPFILE=hr.dmp SCHEMAS=hr SQLFILE=hr_refs.sql INCLUDE=REF_CONSTRAINT
  ```

  `impdp` writes the file in the database's character set: convert it to UTF-8 if that is not
  AL32UTF8 (`iconv -f CP1252 -t UTF-8 hr_tables.sql > hr_tables_utf8.sql`). The rows come as CSV
  from SQLcl's `UNLOAD` (`REGIONS_DATA_TABLE.csv` and so on), or from SQL*Plus with
  `SET MARKUP CSV ON QUOTE ON`, `SET FEEDBACK OFF`, `SET TERMOUT OFF` and `SPOOL`.
- **An RMAN backup or a legacy `exp` file:** restore it into an Oracle database first, then use
  one of the routes above. `eggdb restore` recognises these binary files by their content and
  prints the `impdp` route.

### 2. Restore into EggDB

```sh
eggdb restore --dialect oracle --create hr.db hr_export.sql
```

For the Data Pump route, restore the tables, load each CSV (in any order), then add the foreign
keys:

```sh
eggdb restore --dialect oracle --create hr.db hr_tables.sql
eggdb import --dialect oracle hr.db --csv EMPLOYEES_DATA_TABLE.csv --table hr.employees --header
eggdb restore --dialect oracle hr.db hr_refs.sql
```

Installers such as Oracle's HR sample schema (`hr_install.sql`) restore as they are, following
their `@@` includes: `eggdb restore --dialect oracle --create hr.db hr_install.sql`.

The script is read as SQL*Plus reads it. A statement ends at `;` (outside strings, `q'[...]'`
quotes, quoted names and comments) or at a line holding only `/`; a PL/SQL unit (`CREATE
PROCEDURE`, `PACKAGE`, `TRIGGER`, `TYPE`, `DECLARE`, `BEGIN`) ends only at a `/` line, and a line
holding only `.` ends a statement without running it. Each statement runs in its own transaction;
an anonymous block of `INSERT`, `UPDATE`, `DELETE`, `MERGE` and `COMMIT` statements (HR loads its
rows that way) runs as one transaction, all or nothing. In the CSV route, an empty field is NULL
and dates are read by Oracle's NLS format (`DD-MON-RR`), then as ISO 8601.

SQL*Plus commands:

- `DEFINE`, `UNDEFINE`, `SET DEFINE`, `SET ESCAPE` and `SET CONCAT` work, and `&name`, `&&name`
  and `&name.` are replaced as SQL*Plus replaces them. `ACCEPT` never prompts: its variable takes
  its `DEFAULT`, or stays undefined. `--define name=value` defines a variable from the command
  line. An undefined variable is an error only in a statement that runs, a user or schema name or
  an included file's name.
- `@file`, `@@file` and `START file` include another script, with `.sql` added when the name has
  no extension: `@@` from the including script's folder, `@` from the working directory, regular
  files only, at most 20 deep and 10,000 in one restore, never a URL.
- `CONNECT user` puts the objects after it in schema `user` (no login is made, and the password is
  never stored or shown); `EXIT` and `QUIT` end the restore.
- `SET SQLTERMINATOR`, `SET BLOCKTERMINATOR`, `SET SQLPREFIX` and `SET SQLBLANKLINES OFF` change
  how a script is read and are refused. `WHENEVER` is listed: `--keep-going` decides.
- Every other command (`SET`, `PROMPT`, `SPOOL`, `COLUMN`, `HOST`, ...) is listed and never run.

Users become schemas: `CREATE USER hr`, `CONNECT hr`, `ALTER SESSION SET CURRENT_SCHEMA = hr` and
`CREATE TABLE hr.t` make schema `hr` when it is missing. Query it in Oracle SQL after `ALTER
SESSION SET CURRENT_SCHEMA = HR`, or in PostgreSQL SQL as `hr.employees`.

### 3. Read the report

The report is the SQL Server one, in Oracle's words. PL/SQL runs: procedures, functions,
packages and their bodies and triggers are created (HR's `hr_code.sql` makes `SECURE_DML`,
`ADD_JOB_HISTORY` and their two triggers), `ALTER TRIGGER ... ENABLE|DISABLE` and `ALTER TABLE ...
ENABLE|DISABLE ALL TRIGGERS` take effect, `DROP PROCEDURE` and the like drop, and anonymous blocks
run. **Skipped** lists a unit that does not compile (with Oracle's `ORA-06550`/`PLS-` message:
Oracle keeps it invalid, EggDB does not create it), a block that uses a substitution variable
with no value (HR's installer checks its prompted password and tablespace that way; `--define`
gives them values), a block that calls an Oracle-supplied package EggDB does not have
(`DBMS_LOGREP_IMP` in Data Pump's files; `DBMS_OUTPUT` is there), object types, Java, synonyms,
database links, materialized views and the like, each with its script and line. **Ignored**
counts `GRANT`, users (*schema created, login not*), `COMMIT`, queries, storage settings
(`ALTER INDEX ... NOPARALLEL` and the like), PL/SQL settings (`ALTER PROCEDURE ... COMPILE`:
EggDB compiles a unit when it is created) and the `ALTER SESSION` parameters EggDB does not have
(`EVENTS`). SQL*Plus commands are listed as client commands; a script included with `@@` shows
as `hr_populate.sql line 61`.

A constraint disabled with `ALTER TABLE ... DISABLE CONSTRAINT` is dropped and added again by the
matching `ENABLE` (HR loads its departments that way), checking the rows then unless it says
`NOVALIDATE`. A constraint written
`DISABLE` in `CREATE TABLE` or `ALTER TABLE ... ADD (...)`, at the table level or inside a column
(`qty NUMBER CONSTRAINT qty_ck CHECK (qty > 0) DISABLE`), is remembered the same way and added at
its `ENABLE`. A check or foreign key still disabled at the end of the script is created disabled.

Identity columns are kept with their kind: `GENERATED ALWAYS AS IDENTITY` refuses values given
after the restore (`ORA-32795`), while the restore itself loads the values the export holds.
`START WITH` and `INCREMENT BY` are kept; `CACHE`, `ORDER`, `KEEP`, `SCALE` and the default
`MINVALUE`/`MAXVALUE` that SQL Developer writes have no effect. New rows take the next value after
the largest one restored, where Oracle continues its sequence. A `PRIMARY KEY` or `UNIQUE`
constraint added with `USING INDEX other_name` takes that index over when it is on the same
columns (`user_indexes` then shows the constraint's name), and keeps it beside its own when the
index has more columns. Known differences:

```
known differences (restored, but not as the source had it)
  line 13   emp              kept enforced: EggDB doesn't disable keys
  end       c.c_uk           disabled in the source: not created here, so not enforced
```

### Limits

- **Never read:** Data Pump `.dmp` and legacy `exp` files, RMAN backups (above).
- **Not run:** PL/SQL units that do not compile, blocks with substitution variables that have
  no value or calls to Oracle-supplied packages EggDB does not have (above); object types,
  synonyms, database links, materialized views, directories, tablespaces, roles,
  profiles and the other objects EggDB does not have; logins, passwords and grants; queries in
  scripts.
- **Not kept:** storage clauses, `ORGANIZATION INDEX`, LOB storage and other physical properties
  (accepted with no effect); the name of a separate index taken over by a primary key or a
  unique constraint, by name or by `USING INDEX` (its name becomes the constraint's); collations
  other than binary; where an identity's sequence had got to (new rows continue after the
  largest value).
- **Not kept, and listed as known differences:** keys written `DISABLE` (not
  created) or disabled later (enforced); identity columns EggDB cannot
  keep (a `MAXVALUE` or `MINVALUE` inside the column's range, `CYCLE`, or an identity that is not
  the first column of the primary key: the column and its values are kept, the identity is not);
  virtual columns (left out);
  partitioning (one unpartitioned table); `ROLLBACK` (the statements before it were committed).
- **SQL*Plus behaviour:** `/` after a statement ended by `;` does not run it again; blank lines
  never end a statement (SQL*Plus's `SQLBLANKLINES ON`); a `/` line inside a string or a block
  comment is part of it; `WHENEVER` is decided by `--keep-going`; `ACCEPT` never prompts;
  `SQLPATH` is not searched; scripts from URLs are never fetched. The same reading runs scripts
  in `eggdb sql --dialect oracle` (docs/cli.md), not in `eggdb shell`.
- **Scripts:** UTF-8 or UTF-16LE with its byte-order mark; other encodings are refused with an
  `iconv` example. An anonymous block is one transaction, so one larger than the page cache fails
  at its commit.
- **Taking over an index:** a primary key or unique constraint takes over an index of the same
  name, or the one its `USING INDEX` names, when it is on the same columns; `USING INDEX` naming a
  missing index is `ORA-01418`, and one whose leading columns are not the constraint's is
  `ORA-14196`.

## From MySQL and MariaDB: a `mysqldump` file

`eggdb restore --dialect mysql --create app.eggdb shop.sql` restores what `mysqldump shop >
shop.sql` writes (D198). The file is read as the `mysql` client reads it: statements end at `;`
or at the delimiter a `DELIMITER` line sets (as dumps of triggers and routines do), outside
strings, backquoted names and comments, and the `/*!NNNNN ... */` comments run as MySQL runs
them. Tables, rows (`INSERT` and `REPLACE`), indexes, views, triggers and the session settings
the dump makes run in EggDB's MySQL dialect; `LOCK TABLES`, `ALTER TABLE ... DISABLE KEYS`,
`CREATE DATABASE` and `USE` (one database per file), `GRANT`, and the replication settings of
a GTID dump (`SET @@GLOBAL.GTID_PURGED`, `SQL_LOG_BIN`) are counted as ignored. `--dialect
mariadb` reads the same format. The report lists tables, rows per table and anything left out.

A dump is read in the character set its `SET NAMES` line names, so `--default-character-set=latin1`
works too. Take one with binary columns with `--hex-blob`, or in the default `utf8mb4`: raw binary
strings between text of another character set are refused.

Dump with `--skip-extended-insert` only if you need a failing row to name itself; the default
multi-row `INSERT` is faster to restore. `mysqldump` writes tables in name order, and EggDB does
not yet defer a foreign key to a table created later the way `FOREIGN_KEY_CHECKS=0` lets MySQL:
such a table is reported as failed; restore with `--keep-going` and add the constraint
afterwards with `ALTER TABLE ... ADD CONSTRAINT`.

## From Redis: an append-only file

`eggdb restore app.eggdb appendonly.aof` replays a Redis append-only file (a file of RESP
commands, its name ending in `.aof`) into the RESP databases of the file (D193): each `SELECT`
switches databases, each `MULTI`/`EXEC` block runs as one transaction, and the report counts the
commands and the ones that failed. Serve the result with `eggdb serve app.eggdb --resp-listen`.
For Redis 7's multi-part AOF, point it at the directory: `eggdb restore app.eggdb
appendonlydir/` reads the manifest (`appendonly.aof.manifest`, or give the manifest file itself)
and replays the base file, then the incremental files in `seq` order, as one client, so a
`SELECT` in one file holds in the next; history files (`type h`) are skipped. A manifest whose
names are paths rather than file names in its directory, whose `seq` is not a number, or that
lists a file the directory does not have is refused before anything is written. RDB snapshots
are not read: Redis does not publish a specification of the RDB format, so a base file (or a
single `.aof`) that starts with an RDB preamble is refused; set `aof-use-rdb-preamble no` and run
`BGREWRITEAOF` in the old server to get files to restore.

## From MongoDB: a `mongodump` directory

`eggdb restore app.eggdb dump/` restores what `mongodump --out dump/` writes (D197): a
directory per database holding, per collection, a `.bson` file of its documents and a
`.metadata.json` file of its indexes. Point it at the whole dump, at one database's directory,
or at one collection's `.bson` file (its database is the directory it sits in). Each collection
is created, its documents inserted in batches (a document whose `_id` is already there is
counted as failed, as `mongorestore` reports a duplicate key), and its index definitions
recorded. The `admin`, `config` and `local` databases and `system.*` collections are left out.
The report counts databases, collections, documents, failures and indexes. Serve the result
with `eggdb serve app.eggdb --mongo-listen` and point `mongosh` or your driver at it.

Not read yet: `mongodump --gzip` output (run `gunzip -r dump/` first), `--archive` files (dump
to a directory instead), and unique indexes other than `_id`, which are reported as left out.

## From SQLite: the database file itself

An SQLite file needs no export. Either keep using it in place, or move it into an EggDB file:

- `eggdb sql app.sqlite --dialect sqlite -c "..."` (and `eggdb shell app.sqlite`, or `Database::open`
  in a program) open the file itself: every commit is written into it as SQLite writes it, in
  rollback journal or WAL mode, so SQLite programs keep using the file at the same time. A program
  makes a new file in SQLite's format with `Options::sqlite_file(true)`.
- `eggdb restore --create app.eggdb app.sqlite` writes its tables, rows, indexes, views and
  triggers, and the committed pages of its `-wal` file, into a new EggDB file, and lists anything
  EggDB refused (D568). Serve it with `eggdb serve app.eggdb`; applications that link SQLite can
  link EggDB's `libsqlite3` replacement instead (D790) and keep their code.

`VACUUM INTO 'copy.sqlite'` in an EggDB session writes an SQLite file back out, for programs that
only read SQLite (D631).

## Sample data and a first tour

[tutorial.md](tutorial.md) walks through a first session on the sample bookshop in
[samples/bookshop.sql](samples/bookshop.sql): the same data read through SQL in two dialects,
the key-value commands, full-text search and serving it to `psql`.
