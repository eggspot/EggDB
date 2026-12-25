use super::*;

const SERVE_FIELDS: &[FieldDefinition] = &[
    field("file", FieldType::Text),
    field("database", FieldType::Text),
    field("user", FieldType::Text),
    field("host", FieldType::Text),
    field("port", FieldType::Integer),
    field("listening", FieldType::Text),
    field("mysql_listening", FieldType::Text),
    field("mysql_port", FieldType::Integer),
    field("tds_listening", FieldType::Text),
    field("tds_port", FieldType::Integer),
    field("read_only", FieldType::Boolean),
    field("max_connections", FieldType::Integer),
    field("tls", FieldType::Boolean),
    field("loopback_only", FieldType::Boolean),
    field("socket", FieldType::Text),
    field("mysql_socket", FieldType::Text),
    field("tls_certificate", FieldType::Text),
    field("tls_key", FieldType::Text),
    field("tls_fingerprint_sha256", FieldType::Text),
    field("tls_names", FieldType::Array),
    field("tls_not_after", FieldType::Time),
    field("tls_min_version", FieldType::Text),
    field("stopped", FieldType::Boolean),
    field("connections_closed", FieldType::Integer),
];

const AUDIT_FIELDS: &[FieldDefinition] = &[
    field("event", FieldType::Text),
    field("time", FieldType::Time),
    field("call_id", FieldType::Integer),
    field("client", FieldType::Object),
    field("tool", FieldType::Text),
    field("arguments", FieldType::Object),
    field("outcome", FieldType::Text),
    field("rows", FieldType::Integer),
    field("truncated", FieldType::Boolean),
    field("duration_ms", FieldType::Integer),
];

const VERSION_FIELDS: &[FieldDefinition] = &[field("version", FieldType::Text)];

const SERVE_ERRORS: &[CommandError] = &[
    OPENING_ERRORS[0],
    OPENING_ERRORS[1],
    OPENING_ERRORS[2],
    OPENING_ERRORS[3],
    OPENING_ERRORS[4],
    OPENING_ERRORS[5],
    OPENING_ERRORS[6],
    OPENING_ERRORS[7],
    OPENING_ERRORS[8],
    command_error("already_exists", 3),
];

const SHELL_ERRORS: &[CommandError] = &[
    OPENING_ERRORS[0],
    OPENING_ERRORS[1],
    OPENING_ERRORS[2],
    OPENING_ERRORS[3],
    OPENING_ERRORS[4],
    OPENING_ERRORS[5],
    OPENING_ERRORS[6],
    OPENING_ERRORS[7],
    OPENING_ERRORS[8],
    command_error("sql_error", 3),
    command_error("collection_not_found", 1),
];

const AUDIT_ERRORS: &[CommandError] = &[
    command_error("invalid_arguments", 2),
    command_error("not_found", 3),
    command_error("permission_denied", 3),
    command_error("database_failed", 3),
    command_error("output_failed", 3),
];

const HELP_ERRORS: &[CommandError] = &[
    command_error("invalid_arguments", 2),
    command_error("output_failed", 3),
];

pub(super) const UI: CommandDefinition = CommandDefinition {
    words: &["ui"],
    aliases: &[],
    synopsis: "<file>",
    summary: "browse and edit keys full screen in the terminal",
    description: "Opens the file full screen in a terminal to browse keys and values and to add, edit and delete them, each change confirmed and committed. It needs a terminal and has no JSON form.",
    usage: "eggdb ui <file> [--read-only] [--mono] [--ascii] [--cache <bytes>]",
    help: "\
Opens the file full screen: the keys in order on the left, the selected value on the right as
text, JSON or hex. Up/Down or j/k move, PgUp/PgDn page, Home/End jump, / filters by prefix,
v changes the view, Tab switches pane. e edits a value, a adds a key, d deletes one; each change
asks for a confirmation and is one commit, on disk before the screen redraws. c checks every
page, m shows the last message in full, ? shows every key, q quits. Needs a terminal on both
stdin and stdout; in a script use eggdb get, put, del and scan.

Options:
  --read-only   open read-only: no changes, and it works beside another reader
  --mono        no colours (also with --color never, or when NO_COLOR is set)
  --ascii       ASCII only, no box lines or arrows; with --mono, no styles at all
  --cache       page cache size; one edit's pages must fit in it (default 16m)

Examples:
  eggdb ui app.db
  eggdb ui app.db --read-only
  eggdb ui app.db --mono --ascii
",
    options: &[
        flag(
            "read-only",
            "open read-only: no changes, and it works beside another reader",
        ),
        flag(
            "mono",
            "no colours (also with --color never, or when NO_COLOR is set)",
        ),
        flag(
            "ascii",
            "ASCII only, no box lines or arrows; with --mono, no styles at all",
        ),
    ],
    operands: &[FILE],
    outputs: &[],
    max_effect: Effect::Destroy,
    errors: READING_ERRORS,
    examples: &[
        "eggdb ui app.db",
        "eggdb ui app.db --read-only",
        "eggdb ui app.db --mono --ascii",
    ],
    surfaces: "it is itself the terminal front-end; the GUI client (D15) brings the desktop one",
};

pub(super) const GUI: CommandDefinition = CommandDefinition {
    words: &["gui"],
    aliases: &[],
    synopsis: "<file>",
    summary: "open the file in the desktop client",
    description: "Opens the file in EggDB's desktop client, the eggdb-gui program installed beside eggdb, and waits until its window closes. It needs a desktop and has no JSON form.",
    usage: "eggdb gui <file> [--read-only]",
    help: "\
Opens the file in EggDB's desktop client (eggdb-gui, installed beside eggdb): its tables in the
object tree and an empty query tab, as opening it from the client's connect screen does. The
command waits until the window closes. Run eggdb-gui alone for the connect screen.

Options:
  --read-only   open the file read-only

Examples:
  eggdb gui app.db
  eggdb gui app.db --read-only
",
    options: &[flag("read-only", "open the file read-only")],
    operands: &[FILE],
    outputs: &[],
    max_effect: Effect::Destroy,
    errors: READING_ERRORS,
    examples: &["eggdb gui app.db", "eggdb gui app.db --read-only"],
    surfaces: "it starts the desktop client (D15), whose own screens do the work",
};

pub(super) const SERVE: CommandDefinition = CommandDefinition {
    words: &["serve"],
    aliases: &[],
    synopsis: "<file>",
    summary: "serve the file to PostgreSQL, MySQL and SQL Server clients; see --listen",
    description: "Serves the file to PostgreSQL clients, and with options to MySQL and SQL Server (TDS) clients, until stopped: on this machine's loopback address without TLS, and on any address with TLS, which other machines must then use; clients log in with a password and may run any statement. The first line says where it listens.",
    usage: "eggdb serve <file> [--listen <address>] [--mysql-listen <address>] [--tds-listen <address>] [--log-batches] [--user <name>] [--password-file <file> | -] [--database <name>] [--max-connections <count>] [--max-connection-memory <size>] [--idle-timeout <seconds>] [--tcp-keepalive <seconds>] [--log-slow-statements <milliseconds>] [--statement-statistics <count>] [--socket-dir <directory>] [--mysql-socket <file>] [--tls-certificate <file> --tls-key <file> | --tls-self-signed] [--tls-min-version <1.2|1.3>] [--fips] [--read-only] [--create]",
    help: "\
Serves the file to PostgreSQL clients: psql and PostgreSQL drivers connect to it unchanged and
run the SQL of eggdb sql. Clients log in as one user with a password (SCRAM-SHA-256), which
comes from EGGDB_PASSWORD or --password-file, never from the command line. Without TLS it
listens only on this machine; with TLS (two PEM files or --tls-self-signed) it may listen on any
address, and other machines must connect over TLS. The first line printed says
where it listens; in a pipe it is one JSON line, so a script can read the port. While it runs
the file is open for writing, so other eggdb commands on it exit 5. Ctrl-C or SIGTERM finishes
the running statements, rolls back open transactions and stops with exit 0.

      --listen <address>          host:port, [::1]:port, or a port alone on 127.0.0.1; port 0
                                  takes any free port (default 127.0.0.1:5432)
      --mysql-listen <address>    also serve MySQL's protocol there, to the mysql client and
                                  MySQL drivers (MySQL's SQL; port 3306 is MySQL's)
      --tds-listen <address>      also serve SQL Server's TDS protocol there, to sqlcmd
                                  (go-sqlcmd), Microsoft.Data.SqlClient and mssql-jdbc;
                                  encrypted with TLS, otherwise connect with sqlcmd's default,
                                  -N disable or Encrypt=false (Transact-SQL; port 1433 is SQL
                                  Server's)
      --log-batches               log the first 200 characters of each TDS batch and RPC
                                  call, to see what a client sends (never the login or its
                                  password)
      --user <name>               the user clients log in as (default eggdb)
      --password-file <file>      the password is the file's first line; - reads stdin
      --database <name>           the name clients connect to (default: the file name
                                  without its extension, so app.db is app)
      --max-connections <count>   connections open at once, one thread each (default 64)
      --max-connection-memory <size>
                                  memory every listener's connections may hold together for
                                  requests, prepared statements, portals and results
                                  (default 4g; at least 1m)
      --idle-timeout <seconds>    close a logged-in connection that sends nothing for that
                                  long (default 3600; 0 never closes it)
      --tcp-keepalive <seconds>   probe a client heard from for none of that long, every third
                                  of it, and drop it after three unanswered probes, so a
                                  client whose machine or network vanished is noticed (default
                                  300; 0 turns TCP keep-alives off)
      --log-slow-statements <milliseconds>
                                  log every statement that runs at least that long, on any
                                  protocol, as one line with its time, database, user,
                                  protocol, rows and text with each literal as $1, $2, ...
                                  (0 logs every statement; off by default)
      --statement-statistics <count>
                                  how many statement shapes pg_stat_statements keeps calls,
                                  times and rows for (default 5000; 0 keeps none)
      --socket-dir <directory>    also accept PostgreSQL connections on a Unix socket there,
                                  .s.PGSQL.<port> (psql -h <directory>); Windows 10 1803+
      --mysql-socket <file>       also accept MySQL connections on that Unix socket
                                  (mysql --socket=<file>); needs --mysql-listen
      --tls-certificate <file>    PEM certificate chain, server's first; with --tls-key, clients
                                  on other machines may connect (over TLS; loopback may skip it)
      --tls-key <file>            PEM private key for --tls-certificate: PKCS#8, SEC1 or PKCS#1,
                                  P-256 or RSA; never on the command line, read once at start
      --tls-self-signed           make a P-256 certificate at start, in memory, for the listen
                                  host and localhost; its fingerprint is printed so clients pin it
      --tls-min-version <1.2|1.3> the oldest TLS version accepted (default 1.2)
      --fips                      FIPS-approved algorithms only: TLS suites and groups, and MySQL
                                  logins by caching_sha2_password (also EGGDB_FIPS=1)
      --read-only                 no writes, and it works beside other readers
      --create                    create the database file if it is missing

Examples:
  eggdb serve app.db --password-file ~/.eggdb-password
  EGGDB_PASSWORD=secret eggdb serve app.db --listen 127.0.0.1:5433
  eggdb serve --create new.db --password-file - < password.txt
  psql postgresql://eggdb@127.0.0.1:5432/app
  eggdb serve app.db --password-file pw.txt --mysql-listen 127.0.0.1:3306
  eggdb serve app.db --password-file pw.txt --tds-listen 127.0.0.1:1433
  SQLCMDPASSWORD=secret sqlcmd -S 127.0.0.1,1433 -U eggdb -d app -Q \"SELECT @@VERSION\"
  eggdb serve app.db --password-file pw.txt --listen 0.0.0.0:5432 --tls-certificate cert.pem --tls-key key.pem
  eggdb serve app.db --password-file pw.txt --listen 0.0.0.0:5432 --tls-self-signed
",
    options: &[
        OptionDefinition {
            default: Some("127.0.0.1:5432"),
            ..valued(
                "listen",
                "address",
                "host:port, [::1]:port, or a port alone on 127.0.0.1; port 0 takes any free port",
            )
        },
        valued(
            "mysql-listen",
            "address",
            "also serve MySQL's protocol there",
        ),
        valued(
            "tds-listen",
            "address",
            "also serve SQL Server's TDS protocol there, encrypted with TLS when it is set up",
        ),
        flag(
            "log-batches",
            "log the first 200 characters of each TDS batch and RPC call",
        ),
        OptionDefinition {
            default: Some("eggdb"),
            ..valued("user", "name", "the user clients log in as")
        },
        valued(
            "password-file",
            "file",
            "the password is the file's first line; - reads stdin",
        ),
        valued(
            "database",
            "name",
            "the name clients connect to (default: the file name without its extension)",
        ),
        OptionDefinition {
            default: Some("64"),
            ..valued(
                "max-connections",
                "count",
                "connections open at once, one thread each",
            )
        },
        OptionDefinition {
            default: Some("4g"),
            ..valued(
                "max-connection-memory",
                "size",
                "memory every listener's connections may hold together for requests, prepared statements, portals and results; at least 1m",
            )
        },
        OptionDefinition {
            default: Some("3600"),
            ..valued(
                "idle-timeout",
                "seconds",
                "close a logged-in connection that sends nothing for that long; 0 never closes it",
            )
        },
        OptionDefinition {
            default: Some("300"),
            ..valued(
                "tcp-keepalive",
                "seconds",
                "probe a silent client with TCP keep-alives after that long, every third of it, and drop it after three unanswered probes; 0 turns them off",
            )
        },
        valued(
            "log-slow-statements",
            "milliseconds",
            "log every statement that runs at least that long, with its literals as $1, $2, ...; 0 logs every statement",
        ),
        OptionDefinition {
            default: Some("5000"),
            ..valued(
                "statement-statistics",
                "count",
                "how many statement shapes pg_stat_statements keeps statistics for; 0 keeps none",
            )
        },
        valued(
            "socket-dir",
            "directory",
            "also accept PostgreSQL connections on a Unix socket in that directory",
        ),
        valued(
            "mysql-socket",
            "file",
            "also accept MySQL connections on that Unix socket; needs --mysql-listen",
        ),
        valued(
            "tls-certificate",
            "file",
            "PEM certificate chain, server's first; with --tls-key, other machines may connect over TLS",
        ),
        valued(
            "tls-key",
            "file",
            "PEM private key for --tls-certificate: PKCS#8, SEC1 or PKCS#1, P-256 or RSA",
        ),
        flag(
            "tls-self-signed",
            "make a P-256 certificate at start, in memory, for the listen host and localhost",
        ),
        OptionDefinition {
            default: Some("1.2"),
            ..valued("tls-min-version", "1.2|1.3", "the oldest TLS version accepted")
        },
        flag(
            "fips",
            "FIPS-approved algorithms only: TLS suites and groups, and MySQL logins by caching_sha2_password",
        ),
        flag(
            "read-only",
            "no writes, and it works beside other readers",
        ),
        flag("create", "create the database file if it is missing"),
    ],
    operands: &[FILE],
    outputs: &[
        OutputDefinition {
            format: Format::Text,
            kind: OutputKind::Records(SERVE_FIELDS),
        },
        OutputDefinition {
            format: Format::Json,
            kind: OutputKind::Records(SERVE_FIELDS),
        },
    ],
    max_effect: Effect::Destroy,
    errors: SERVE_ERRORS,
    examples: &[
        "eggdb serve app.db --password-file ~/.eggdb-password",
        "EGGDB_PASSWORD=secret eggdb serve app.db --listen 127.0.0.1:5433",
        "eggdb serve --create new.db --password-file - < password.txt",
        "eggdb serve app.db --password-file pw.txt --mysql-listen 127.0.0.1:3306",
        "eggdb serve app.db --password-file pw.txt --tds-listen 127.0.0.1:1433",
    ],
    surfaces: "none: a server for other programs' clients (psql, drivers, GUI tools)",
};

pub(super) const SHELL: CommandDefinition = CommandDefinition {
    words: &["shell"],
    aliases: &[],
    synopsis: "<file>",
    summary: "an interactive prompt for key-value commands and SQL; see -c",
    description: "An interactive prompt on one database file for the key-value commands and SQL, or a batch with -c or stdin; any statement runs. It prints text and has no JSON form.",
    usage: "eggdb shell <file> [-c <text>]... [--keep-going] [--mode table|expanded|csv] [--dialect postgresql|mysql|sqlite|oracle|sqlserver] [--read-only] [--create]",
    help: "\
An interactive prompt on one database file: the key-value commands without their 'eggdb
<command> <file>' prefix (put, get, del, scan, check, stats), SQL in the PostgreSQL dialect
(or MySQL's, SQLite's, Oracle's or SQL Server's, with --dialect mysql, sqlite, oracle or
sqlserver) until a semicolon,
.help, .tables, .schema, .collection, .mode, .timer, .quit, the sqlite3 shell's other dot commands
(.read, .import, .output, .dump, .open and more; .help . lists them), and psql's \\copy, which reads and writes files
on this machine. COPY ... FROM STDIN reads the lines after it up to a line \\. as its data.
Tab completes, Up/Down and Ctrl-R recall the history, which is kept in
$XDG_STATE_HOME/eggdb/history (EGGDB_HISTORY=<path> moves it; set empty, turns it off).
BEGIN holds a transaction across prompts until COMMIT or ROLLBACK. With -c, or with stdin not
a terminal, it runs the text as a batch: plain output, no prompt, and it stops at the first
failure unless --keep-going.

  -c, --command <text>   a line to run, repeatable; runs in order, then exits
      --keep-going       run on after a failure, exiting with the first failure's code
      --mode <mode>      table (default), expanded or csv
      --dialect <name>   SQL in postgresql (default), mysql, sqlite, oracle or sqlserver
      --read-only        open the file read-only
      --create           create the database file if it is missing

Examples:
  eggdb shell app.db
  eggdb shell app.db -c \"put user:1 Ada\" -c \"select count(*) from users;\"
  eggdb shell app.db < session.txt
",
    options: &[
        OptionDefinition {
            short: Some('c'),
            long: "command",
            value: Some("text"),
            repeatable: true,
            default: None,
            help: "a line to run, repeatable; runs in order, then exits",
        },
        flag(
            "keep-going",
            "run on after a failure, exiting with the first failure's code",
        ),
        OptionDefinition {
            default: Some("table"),
            ..valued("mode", "mode", "table (default), expanded or csv")
        },
        OptionDefinition {
            default: Some("postgresql"),
            ..valued(
                "dialect",
                "name",
                "SQL in postgresql (default), mysql, sqlite, oracle or sqlserver",
            )
        },
        flag("read-only", "open the file read-only"),
        flag("create", "create the database file if it is missing"),
    ],
    operands: &[FILE],
    outputs: &[],
    max_effect: Effect::Destroy,
    errors: SHELL_ERRORS,
    examples: &[
        "eggdb shell app.db",
        "eggdb shell app.db -c \"put user:1 Ada\" -c \"select count(*) from users;\"",
        "eggdb shell app.db < session.txt",
    ],
    surfaces: "it is itself the prompt; the GUI client (D15) brings a query editor",
};

pub(super) const MCP: CommandDefinition = CommandDefinition {
    words: &["mcp"],
    aliases: &[],
    synopsis: "<file>",
    summary: "serve the file to an AI agent over MCP; read-only unless --allow-write",
    description: "Serves the file to an AI agent's client over the Model Context Protocol on stdin and stdout, read-only unless --allow-write, every call recorded in an audit file. stdout carries the protocol only.",
    usage: "eggdb mcp <file> [--allow-write] [--tables <names>]... [--time-limit <seconds>] [--call-gap <ms>]",
    help: "\
Serves the file to an AI agent over the Model Context Protocol (MCP) on stdin and stdout. The
agent's client (Claude Code, for one) starts eggdb mcp itself and talks JSON-RPC to it, so there
is nothing to type here. The agent gets tools to list and describe tables, run and explain SQL,
sample rows and read keys. Without --allow-write every call is read-only and a write is refused
with an error the agent can read. With it the agent also gets write_sql, one statement per call
that may change the file, run in its own transaction; the file is opened read-write for that call
only. A statement that destroys data (DROP, TRUNCATE, a DELETE or UPDATE whose WHERE does not
pin every column of a primary or unique key to values, REPLACE and upserts, a MERGE that updates
or deletes, dropping a column, constraint or primary key, changing a column's type) runs only
after you confirm it: in a client that can ask you, a dialog; in one that cannot, the agent
must pass confirm: true, so set that client to ask you before write_sql runs. Each read call
opens the file read-only for at most the time limit and closes it again, so other readers run
beside it; while a call runs, a program that wants to write the file waits for it (eggdb
commands up to --busy-timeout, 5 s by default), and while another program has the file open for
writing a call fails and the agent is told to try again.
A write_sql call holds the file alone while its statement runs (the time limit bounds it),
commits and closes the file, and never while you are asked.
With --tables only the tables and views named exist for the agent, in every dialect and catalog:
every other table, view and sequence, and the keys outside SQL (kv_get and kv_scan are not
offered), are not there, and a query that names one fails as it would for a missing table. Names
are comma-separated, name or schema.name (public. and dbo. mean the default schema), matched
exactly as stored; repeat --tables to add more. A sequence comes with the table that owns it, or
is named itself. Every name must be a table, view or sequence of the file when the server starts,
or it does not start; with --allow-write a name not there yet is one the agent may create. With
--allow-write and --tables the agent changes only the tables named: creating, changing or dropping
anything else (a table, view, sequence, schema, type, routine or role) is refused, and so is a
change that could reach a table not named through a foreign key or a view (a named table that
one not named references still takes inserts and changes to other columns); the server lists
those ties when it starts. A name may list the only columns the agent sees, as orders(id,total)
with its primary key: the other columns do not exist for the agent, and it cannot change that
table. After each call the server waits --call-gap milliseconds before the
next call opens the file, so your own programs, which wait for a call that holds the file
(--busy-timeout), get their turn between an agent's calls; 0 turns the gap off.
Every call is appended to <file>.mcp-audit.jsonl next to the file (readable by its owner only),
which eggdb audit shows; if that file cannot be written the server does not start. A statement
still running a second past its time limit cannot be stopped, so the server records it and exits
for the client to restart it, never once a write has begun to commit. Closing stdin stops the
server with exit 0.
stdout carries the protocol only; every message goes to stderr.

      --allow-write            add write_sql: one statement per call that may change the file
      --tables <names>         only these tables and views exist for the agent, and with
                               --allow-write only these change: comma-separated, name or
                               schema.name, or name(a,b) for only some columns; repeat it for
                               more
      --time-limit <seconds>   the longest one call may run, 1 to 300 (default 5)
      --call-gap <ms>          the pause after each call before the next, so other programs can write;
                               milliseconds, 0 to 10000 (default 100)

Examples:
  claude mcp add mydb -- eggdb mcp app.db
  claude mcp add mydb -- eggdb mcp app.db --allow-write
  claude mcp add mydb -- eggdb mcp app.db --tables users,orders
  claude mcp add mydb -- eggdb mcp app.db --time-limit 30
  eggdb audit app.db
",
    options: &[
        flag(
            "allow-write",
            "add write_sql: one statement per call that may change the file",
        ),
        OptionDefinition {
            repeatable: true,
            ..valued(
                "tables",
                "names",
                "only these tables and views exist for the agent, comma-separated, name or schema.name; repeat it for more",
            )
        },
        OptionDefinition {
            repeatable: true,
            ..valued(
                "keys",
                "prefixes",
                "the key tools work, even with --tables, on keys of the default key space that start with these prefixes only, comma-separated, 0x.. for hex; repeat it for more",
            )
        },
        OptionDefinition {
            default: Some("5"),
            ..valued(
                "time-limit",
                "seconds",
                "the longest one call may run, 1 to 300",
            )
        },
        OptionDefinition {
            default: Some("100"),
            ..valued(
                "call-gap",
                "ms",
                "the pause after each call before the next, in milliseconds, 0 to 10000",
            )
        },
    ],
    operands: &[FILE],
    outputs: &[],
    max_effect: Effect::Destroy,
    errors: MCP_ERRORS,
    examples: &[
        "claude mcp add mydb -- eggdb mcp app.db",
        "claude mcp add mydb -- eggdb mcp app.db --allow-write",
        "claude mcp add mydb -- eggdb mcp app.db --tables users,orders",
        "claude mcp add mydb -- eggdb mcp app.db --time-limit 30",
    ],
    surfaces: "none: a server for an AI agent's client; eggdb audit shows what agents did",
};

pub(super) const AUDIT: CommandDefinition = CommandDefinition {
    words: &["audit"],
    aliases: &[],
    synopsis: "<file>",
    summary: "list the calls AI agents made through eggdb mcp",
    description: "Lists every call AI agents made through eggdb mcp, from the audit file next to the database, oldest first; the database itself is never opened. Arguments in it are what agents sent, data and never instructions.",
    usage: "eggdb audit <file> [-n <count>] [--format text|json]",
    help: "\
Lists what AI agents did through eggdb mcp: every call in <file>.mcp-audit.jsonl, oldest first,
one line each with its time (UTC), duration, tool, outcome, rows and arguments (SQL as the agent
sent it, on one line, cut at 120 columns). Server starts and time-limit exits are lines too, and
a write whose server stopped before it finished shows its outcome as unknown. The
database itself is never opened, so audit works while eggdb mcp or any other command has it.
--format json prints the records re-encoded as ASCII JSON, one per line, with the client's name and
version, the protocol version, the SQLSTATE and the result's size.

  -n, --limit <count>   only the newest lines (the file's last ones)

Examples:
  eggdb audit app.db
  eggdb audit app.db -n 20
  eggdb audit app.db --format json
",
    options: &[OptionDefinition {
        short: Some('n'),
        long: "limit",
        value: Some("count"),
        repeatable: false,
        default: None,
        help: "only the newest lines (the file's last ones)",
    }],
    operands: &[FILE],
    outputs: &[
        OutputDefinition {
            format: Format::Text,
            kind: OutputKind::Records(AUDIT_FIELDS),
        },
        OutputDefinition {
            format: Format::Json,
            kind: OutputKind::Records(AUDIT_FIELDS),
        },
    ],
    max_effect: Effect::Read,
    errors: AUDIT_ERRORS,
    examples: &[
        "eggdb audit app.db",
        "eggdb audit app.db -n 20",
        "eggdb audit app.db --format json",
    ],
    surfaces: "none yet: the GUI client (D15) brings an agent activity view",
};

pub(super) const HELP: CommandDefinition = CommandDefinition {
    words: &["help"],
    aliases: &[],
    synopsis: "[command]",
    summary: "this text, or one command's help",
    description: "Prints the help for eggdb or for one command; with --json, this registry of commands, tools, effects and error categories as one JSON object.",
    usage: "eggdb help [<command>] [--json]",
    help: "",
    options: &[],
    operands: &[OperandDefinition {
        name: "command",
        kind: OperandType::Text,
        count: Count::Optional,
        standard_stream: false,
    }],
    outputs: &[
        OutputDefinition {
            format: Format::Text,
            kind: OutputKind::Content,
        },
        OutputDefinition {
            format: Format::Json,
            kind: OutputKind::Object(&[]),
        },
    ],
    max_effect: Effect::Read,
    errors: HELP_ERRORS,
    examples: &["eggdb help", "eggdb help scan", "eggdb help --json"],
    surfaces: "eggdb ui: ? shows every key; the GUI client (D15) brings its own help",
};

pub(super) const VERSION: CommandDefinition = CommandDefinition {
    words: &["version"],
    aliases: &[],
    synopsis: "",
    summary: "print the version",
    description: "Prints the version of this eggdb.",
    usage: "eggdb version [--json]",
    help: "",
    options: &[],
    operands: &[],
    outputs: &[
        OutputDefinition {
            format: Format::Text,
            kind: OutputKind::Content,
        },
        OutputDefinition {
            format: Format::Json,
            kind: OutputKind::Object(VERSION_FIELDS),
        },
    ],
    max_effect: Effect::Read,
    errors: HELP_ERRORS,
    examples: &["eggdb version", "eggdb version --json"],
    surfaces: "none yet: the GUI client (D15) shows it in its About box",
};

const FOLLOW_FIELDS: &[FieldDefinition] = &[
    field("event", FieldType::Text),
    field("source", FieldType::Text),
    field("server", FieldType::Text),
    field("tls", FieldType::Text),
    field("file", FieldType::Text),
    field("created", FieldType::Boolean),
    field("name", FieldType::Text),
    field("snapshot_lsn", FieldType::Text),
    field("schemas", FieldType::Array),
    field("tables", FieldType::Integer),
    field("sequences", FieldType::Integer),
    field("table", FieldType::Text),
    field("rows", FieldType::Integer),
    field("elapsed_ms", FieldType::Integer),
    field("lag_bytes", FieldType::Integer),
    field("transactions", FieldType::Integer),
    field("inserts", FieldType::Integer),
    field("updates", FieldType::Integer),
    field("deletes", FieldType::Integer),
    field("truncates", FieldType::Integer),
    field("lsn", FieldType::Text),
    field("change_version", FieldType::Integer),
    field("polls", FieldType::Integer),
    field("reason", FieldType::Text),
    field("ok", FieldType::Boolean),
    field("verdict", FieldType::Text),
];

const FOLLOW_ERRORS: &[CommandError] = &[
    OPENING_ERRORS[0],
    OPENING_ERRORS[1],
    OPENING_ERRORS[2],
    OPENING_ERRORS[3],
    OPENING_ERRORS[4],
    OPENING_ERRORS[5],
    OPENING_ERRORS[6],
    OPENING_ERRORS[7],
    OPENING_ERRORS[8],
    command_error("already_exists", 3),
    command_error("source_failed", 3),
];

pub(super) const FOLLOW: CommandDefinition = CommandDefinition {
    words: &["follow"],
    aliases: &[],
    synopsis: "<file> <source-url>",
    summary: "copy a running PostgreSQL or SQL Server database into the file and keep it in step",
    description: "Copies a running PostgreSQL database (logical replication) or SQL Server database (change tracking or CDC) into the file, then applies every change the source commits, one source transaction as one transaction here, until stopped or caught up, so applications can switch over with no downtime.",
    usage: "eggdb follow <file> <source-url> [--create] [--schema <list>] [--publication <name>] [--password-file <path>] [--poll <seconds>] [--changes cdc|change-tracking] [--reconnect-for <seconds>] [--until caught-up]",
    help: "\
Copies a running database into the file and keeps the file in step with it. From PostgreSQL
(wal_level=logical) it creates a replication slot, copies the schema and every table's rows
from the slot's snapshot, then applies the logical stream: inserts, updates, deletes,
truncates and column changes, each source transaction as one transaction here. From SQL Server
it copies the tables, then polls CDC or change tracking. The file keeps the follow's position,
saved with every change applied, so running the same command again resumes without copying; a
lost connection is retried for --reconnect-for seconds. Ctrl-C or SIGTERM finishes the
transaction being applied, copies sequence values, prints a summary and exits 0.
The slot is permanent: once the copy is done, Ctrl-C, SIGTERM and a lost connection keep it
(and the publication) so the follow can resume, and it holds the source's WAL until then; it is
dropped when the copy fails or is stopped, or when a follow with --until caught-up finishes. To
give a follow up, drop it on the source with SELECT pg_drop_replication_slot('<slot>'), the name
the follow printed. The password comes from PGPASSWORD or SQLCMDPASSWORD, or --password-file,
never from the URL.

      --create                  create the file if it is missing (it must not already hold
                                the source's tables)
      --schema <list>           schemas to copy, comma-separated (default: every non-system
                                schema)
      --publication <name>      PostgreSQL: use this publication; default: create
                                eggdb_follow FOR ALL TABLES (needs the owner or a superuser),
                                dropped with the slot
      --password-file <path>    read the source password from this file (default: PGPASSWORD
                                or SQLCMDPASSWORD)
      --poll <seconds>          SQL Server: how often to ask for changes (default 5)
      --changes cdc|change-tracking
                                SQL Server: read every table through CDC or through change
                                tracking (default: CDC for each table with a capture
                                instance of all its columns, change tracking for the rest)
      --reconnect-for <seconds> keep retrying a lost connection this long, waiting 1, 2, 4 ...
                                up to 60 seconds between tries (default 300; 0 stops at the
                                first loss)
      --until caught-up         stop by itself, exit 0, once every source change so far is
                                in the file

Examples:
  eggdb follow --create app.db 'postgres://ada@db.example.com/app?sslmode=verify-full&sslrootcert=ca.pem'
  eggdb follow --create app.db postgres://ada@127.0.0.1/app --until caught-up && eggdb serve app.db
  eggdb follow --create shop.db 'sqlserver://sa@sql.example.com/Shop?encrypt=strict' --poll 2
",
    options: &[
        flag("create", "create the file if it is missing"),
        valued("schema", "list", "schemas to copy, comma-separated (default: every non-system schema)"),
        valued(
            "publication",
            "name",
            "PostgreSQL: use this publication instead of creating eggdb_follow",
        ),
        valued(
            "password-file",
            "path",
            "read the source password from this file",
        ),
        OptionDefinition {
            default: Some("5"),
            ..valued("poll", "seconds", "SQL Server: how often to ask for changes")
        },
        valued(
            "changes",
            "cdc|change-tracking",
            "SQL Server: read every table through CDC or through change tracking",
        ),
        OptionDefinition {
            default: Some("300"),
            ..valued(
                "reconnect-for",
                "seconds",
                "how long to keep retrying a lost connection to the source (0 for none)",
            )
        },
        valued(
            "until",
            "caught-up",
            "stop by itself once every source change so far is in the file",
        ),
    ],
    operands: &[
        FILE,
        OperandDefinition {
            name: "source-url",
            kind: OperandType::Text,
            count: Count::One,
            standard_stream: false,
        },
    ],
    outputs: &[
        OutputDefinition {
            format: Format::Text,
            kind: OutputKind::Records(FOLLOW_FIELDS),
        },
        OutputDefinition {
            format: Format::Json,
            kind: OutputKind::Records(FOLLOW_FIELDS),
        },
    ],
    max_effect: Effect::Change,
    errors: FOLLOW_ERRORS,
    examples: &[
        "eggdb follow --create app.db 'postgres://ada@db.example.com/app?sslmode=verify-full&sslrootcert=ca.pem'",
        "eggdb follow --create app.db postgres://ada@127.0.0.1/app --until caught-up",
        "eggdb follow --create shop.db 'sqlserver://sa@sql.example.com/Shop?encrypt=strict' --poll 2",
    ],
    surfaces: "none yet: the GUI client (D15) brings a live-copy dialog",
};
