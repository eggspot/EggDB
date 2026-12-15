use super::*;

struct Harness {
    keyspace: MemoryKeyspace,
    client: Client,
    now_ms: u64,
    password: Option<[u8; 32]>,
}

impl Harness {
    fn new() -> Self {
        Self {
            keyspace: MemoryKeyspace::default(),
            client: Client {
                authenticated: true,
                ..Client::default()
            },
            now_ms: 1_000_000,
            password: None,
        }
    }

    fn run(&mut self, line: &str) -> Reply {
        let arguments: Vec<Vec<u8>> = line
            .split(' ')
            .map(|word| word.as_bytes().to_vec())
            .collect();
        let context = Context {
            keyspace: &self.keyspace,
            password_sha256: self.password.as_ref(),
            now_ms: self.now_ms,
            reply_room_bytes: usize::MAX,
            blocked_clients: 0,
            scripts: None,
        };
        execute(&context, &mut self.client, &arguments)
    }

    fn text(&mut self, line: &str) -> String {
        let mut out = Vec::new();
        self.run(line).encode(&mut out, self.client.resp3);
        String::from_utf8(out).unwrap().replace("\r\n", "|")
    }
}

#[test]
fn strings_counters_and_expiry_follow_the_documented_semantics() {
    let mut redis = Harness::new();
    assert_eq!(redis.text("SET k v"), "+OK|");
    assert_eq!(redis.text("GET k"), "$1|v|");
    assert_eq!(redis.text("SET k w NX"), "$-1|");
    assert_eq!(redis.text("SET k w XX GET"), "$1|v|");
    assert_eq!(redis.text("INCR n"), ":1|");
    assert_eq!(redis.text("INCRBY n 41"), ":42|");
    assert_eq!(
        redis.text("INCR k"),
        "-ERR value is not an integer or out of range|"
    );
    assert_eq!(redis.text("INCRBYFLOAT f 2.5"), "$3|2.5|");
    assert_eq!(redis.text("APPEND k xyz"), ":4|");
    assert_eq!(redis.text("GETRANGE k 1 -1"), "$3|xyz|");
    assert_eq!(redis.text("MSET a 1 b 2"), "+OK|");
    assert_eq!(redis.text("MGET a b nope"), "*3|$1|1|$1|2|$-1|");
    assert_eq!(redis.text("SET t v EX 10"), "+OK|");
    assert_eq!(redis.text("TTL t"), ":10|");
    assert_eq!(redis.text("PTTL nope"), ":-2|");
    assert_eq!(redis.text("TTL k"), ":-1|");
    redis.now_ms += 10_000;
    assert_eq!(redis.text("GET t"), "$-1|");
    assert_eq!(redis.text("EXISTS t k"), ":1|");
    assert_eq!(redis.text("DEL k a nope"), ":2|");
    assert_eq!(redis.text("TYPE b"), "+string|");
    assert_eq!(redis.text("KEYS *"), "*3|$1|b|$1|f|$1|n|");
    assert_eq!(redis.text("RENAME b c"), "+OK|");
    assert_eq!(redis.text("DBSIZE"), ":3|");
    assert_eq!(redis.text("BOGUS"), "-ERR unknown command 'bogus'|");
    assert_eq!(
        redis.text("GET"),
        "-ERR wrong number of arguments for 'get' command|"
    );
}

#[test]
fn hashes_lists_sets_and_sorted_sets_behave_as_documented() {
    let mut redis = Harness::new();
    assert_eq!(redis.text("HSET h f1 a f2 b"), ":2|");
    assert_eq!(redis.text("HGET h f2"), "$1|b|");
    assert_eq!(redis.text("HINCRBY h n 5"), ":5|");
    assert_eq!(redis.text("HDEL h f1 nope"), ":1|");
    assert_eq!(redis.text("HGETALL h"), "*4|$2|f2|$1|b|$1|n|$1|5|");
    assert_eq!(
        redis.text("GET h"),
        "-WRONGTYPE Operation against a key holding the wrong kind of value|"
    );
    assert_eq!(redis.text("RPUSH l a b c"), ":3|");
    assert_eq!(redis.text("LPUSH l z"), ":4|");
    assert_eq!(redis.text("LRANGE l 0 -1"), "*4|$1|z|$1|a|$1|b|$1|c|");
    assert_eq!(redis.text("LPOP l"), "$1|z|");
    assert_eq!(redis.text("RPOP l 2"), "*2|$1|c|$1|b|");
    assert_eq!(redis.text("LLEN l"), ":1|");
    assert_eq!(redis.text("LPOP l"), "$1|a|");
    assert_eq!(redis.text("EXISTS l"), ":0|");
    assert_eq!(redis.text("SADD s x y x"), ":2|");
    assert_eq!(redis.text("SADD t y z"), ":2|");
    assert_eq!(redis.text("SINTER s t"), "*1|$1|y|");
    assert_eq!(redis.text("SUNION s t"), "*3|$1|x|$1|y|$1|z|");
    assert_eq!(redis.text("SISMEMBER s x"), ":1|");
    assert_eq!(redis.text("ZADD z 2 b 1 a 3 c"), ":3|");
    assert_eq!(
        redis.text("ZRANGE z 0 -1 WITHSCORES"),
        "*6|$1|a|$1|1|$1|b|$1|2|$1|c|$1|3|"
    );
    assert_eq!(redis.text("ZINCRBY z 10 a"), "$2|11|");
    assert_eq!(redis.text("ZRANK z a"), ":2|");
    assert_eq!(redis.text("ZRANGEBYSCORE z (2 +inf"), "*2|$1|c|$1|a|");
    assert_eq!(redis.text("ZCOUNT z -inf 3"), ":2|");
    assert_eq!(redis.text("ZSCORE z nope"), "$-1|");
}

#[test]
fn auth_hello_and_select_guard_the_connection() {
    let mut redis = Harness::new();
    redis.password = Some(eggdb_crypto::sha256(b"secret"));
    redis.client.authenticated = false;
    assert_eq!(redis.text("GET k"), "-NOAUTH Authentication required.|");
    assert_eq!(
        redis.text("AUTH wrong"),
        "-WRONGPASS invalid username-password pair or user is disabled.|"
    );
    assert_eq!(redis.text("AUTH secret"), "+OK|");
    assert!(redis.text("HELLO 3").starts_with("%7|"));
    assert_eq!(redis.text("HGETALL nope"), "%0|");
    assert_eq!(redis.text("SELECT 16"), "-ERR DB index is out of range|");
    assert_eq!(redis.text("SET k one"), "+OK|");
    assert_eq!(redis.text("SELECT 1"), "+OK|");
    assert_eq!(redis.text("GET k"), "_|");
    assert_eq!(redis.text("PING"), "+PONG|");
}

#[test]
fn the_server_config_debug_output_never_shows_the_password_hash() {
    let config = ServerConfig {
        password_sha256: Some([0xab; 32]),
        max_connections: 8,
        memory_budget: std::sync::Arc::default(),
        cluster: false,
    };
    let shown = format!("{config:?}");
    assert!(!shown.contains("171"), "{shown}");
    assert!(shown.contains("requires_password: true"), "{shown}");
}

#[test]
fn a_server_answers_a_pipelined_client_over_tcp() {
    use std::io::{Read, Write};
    let keyspace = MemoryKeyspace::default();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let stopped = std::sync::atomic::AtomicBool::new(false);
    let config = ServerConfig {
        password_sha256: None,
        max_connections: 8,
        memory_budget: std::sync::Arc::default(),
        cluster: false,
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            serve(
                &keyspace,
                &listener,
                &config,
                &|| stopped.load(std::sync::atomic::Ordering::Acquire),
                &|_| {},
            )
            .unwrap();
        });
        let mut client = std::net::TcpStream::connect(address).unwrap();
        client
            .write_all(b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$2\r\nhi\r\nGET k\r\nQUIT\r\n")
            .unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert_eq!(answer, "+OK\r\n$2\r\nhi\r\n+OK\r\n");
        stopped.store(true, std::sync::atomic::Ordering::Release);
    });
}

#[test]
fn transactions_queue_and_run_together_and_watch_aborts_them() {
    let mut redis = Harness::new();
    let mut run = |line: &str| {
        let arguments: Vec<Vec<u8>> = line
            .split(' ')
            .map(|word| word.as_bytes().to_vec())
            .collect();
        let context = Context {
            keyspace: &redis.keyspace,
            password_sha256: None,
            now_ms: redis.now_ms,
            reply_room_bytes: usize::MAX,
            blocked_clients: 0,
            scripts: None,
        };
        let mut out = Vec::new();
        execute_with_transactions(&context, &mut redis.client, &arguments).encode(&mut out, false);
        String::from_utf8(out).unwrap().replace("\r\n", "|")
    };
    assert_eq!(run("MULTI"), "+OK|");
    assert_eq!(run("SET a 1"), "+QUEUED|");
    assert_eq!(run("INCR a"), "+QUEUED|");
    assert_eq!(run("EXEC"), "*2|+OK|:2|");
    assert_eq!(run("WATCH a"), "+OK|");
    assert_eq!(run("SET a 5"), "+OK|");
    assert_eq!(run("MULTI"), "+OK|");
    assert_eq!(run("INCR a"), "+QUEUED|");
    assert_eq!(run("EXEC"), "*-1|");
    assert_eq!(run("GET a"), "$1|5|");
    assert_eq!(run("EXEC"), "-ERR EXEC without MULTI|");
}

#[test]
fn streams_add_range_read_and_trim() {
    let mut redis = Harness::new();
    redis.now_ms = 5;
    assert_eq!(redis.text("XADD s * a 1"), "$3|5-0|");
    assert_eq!(redis.text("XADD s * b 2"), "$3|5-1|");
    assert_eq!(
        redis.text("XADD s 3-0 c 3"),
        "-ERR The ID specified in XADD is equal or smaller than the target stream top item|"
    );
    assert_eq!(redis.text("XADD s 9-9 c 3"), "$3|9-9|");
    assert_eq!(redis.text("XLEN s"), ":3|");
    assert_eq!(
        redis.text("XRANGE s - + COUNT 1"),
        "*1|*2|$3|5-0|*2|$1|a|$1|1|"
    );
    assert_eq!(
        redis.text("XREVRANGE s + (5-1"),
        "*1|*2|$3|9-9|*2|$1|c|$1|3|"
    );
    assert_eq!(
        redis.text("XREAD STREAMS s 5-0"),
        "*1|*2|$1|s|*2|*2|$3|5-1|*2|$1|b|$1|2|*2|$3|9-9|*2|$1|c|$1|3|"
    );
    assert_eq!(redis.text("XREAD STREAMS s $"), "*-1|");
    assert_eq!(redis.text("XTRIM s MAXLEN 1"), ":2|");
    assert_eq!(redis.text("TYPE s"), "+stream|");
}

fn bulk_command(words: &[&[u8]]) -> Vec<u8> {
    let mut request = format!("*{}\r\n", words.len()).into_bytes();
    for word in words {
        request.extend_from_slice(format!("${}\r\n", word.len()).as_bytes());
        request.extend_from_slice(word);
        request.extend_from_slice(b"\r\n");
    }
    request
}

fn read_reply_line(client: &mut std::io::BufReader<std::net::TcpStream>) -> String {
    use std::io::BufRead;
    let mut line = String::new();
    client.read_line(&mut line).unwrap();
    line
}

#[test]
fn requests_and_replies_past_the_memory_budget_get_oom_and_other_clients_go_on() {
    use std::io::{Read, Write};
    let keyspace = MemoryKeyspace::default();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let stopped = std::sync::atomic::AtomicBool::new(false);
    let budget = std::sync::Arc::new(eggdb_platform::connection_limits::MemoryBudget::new(
        256 * 1024,
    ));
    let config = ServerConfig {
        password_sha256: None,
        max_connections: 8,
        memory_budget: std::sync::Arc::clone(&budget),
        cluster: false,
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            serve(
                &keyspace,
                &listener,
                &config,
                &|| stopped.load(std::sync::atomic::Ordering::Acquire),
                &|_| {},
            )
            .unwrap();
        });
        let mut greedy = std::net::TcpStream::connect(address).unwrap();
        greedy
            .write_all(b"*3\r\n$3\r\nSET\r\n$4\r\nhuge\r\n$204800\r\n")
            .unwrap();
        let mut refused = String::new();
        greedy.read_to_string(&mut refused).unwrap();
        assert!(refused.starts_with("-OOM "), "{refused}");

        let stream = std::net::TcpStream::connect(address).unwrap();
        let mut client = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let value = vec![b'v'; 60 * 1024];
        for key in [b"a", b"b", b"c", b"d", b"e"] {
            writer
                .write_all(&bulk_command(&[b"SET", key, &value]))
                .unwrap();
            assert_eq!(read_reply_line(&mut client), "+OK\r\n");
        }
        writer
            .write_all(&bulk_command(&[b"MGET", b"a", b"b", b"c", b"d", b"e"]))
            .unwrap();
        let answer = read_reply_line(&mut client);
        assert!(answer.starts_with("-OOM "), "{answer}");
        writer.write_all(&bulk_command(&[b"GET", b"a"])).unwrap();
        assert_eq!(read_reply_line(&mut client), format!("${}\r\n", 60 * 1024));
        let mut rest = vec![0u8; 60 * 1024 + 2];
        client.read_exact(&mut rest).unwrap();
        writer.write_all(b"PING\r\n").unwrap();
        assert_eq!(read_reply_line(&mut client), "+PONG\r\n");
        assert_eq!(budget.used_bytes(), 0);
        writer.write_all(b"QUIT\r\n").unwrap();
        stopped.store(true, std::sync::atomic::Ordering::Release);
    });
}

#[test]
fn replies_of_many_keys_stop_with_oom_once_they_pass_the_reply_room() {
    let mut redis = Harness::new();
    let value = "v".repeat(1000);
    for key in ["a", "b", "c", "d"] {
        assert_eq!(redis.text(&format!("SET {key} {value}")), "+OK|");
        assert_eq!(redis.text(&format!("SADD s{key} {key}{value}")), ":1|");
    }
    let mut run = |line: &str, reply_room_bytes: usize| {
        let arguments: Vec<Vec<u8>> = line
            .split(' ')
            .map(|word| word.as_bytes().to_vec())
            .collect();
        let context = Context {
            keyspace: &redis.keyspace,
            password_sha256: None,
            now_ms: redis.now_ms,
            reply_room_bytes,
            blocked_clients: 0,
            scripts: None,
        };
        let mut out = Vec::new();
        execute(&context, &mut redis.client, &arguments).encode(&mut out, false);
        String::from_utf8(out).unwrap()
    };
    for line in ["MGET a b c d", "SUNION sa sb sc sd"] {
        let refused = run(line, 2500);
        assert!(refused.starts_with("-OOM "), "{line}: {refused}");
        assert!(run(line, 8000).starts_with('*'), "{line}");
    }
    assert!(run("KEYS *", 20).starts_with("-OOM "));
    assert!(run("MGET a b", 2500).starts_with("*2\r\n"));
}

#[test]
fn a_large_value_and_an_exec_s_replies_are_measured_against_the_reply_room() {
    let mut redis = Harness::new();
    let value = "v".repeat(1000);
    assert_eq!(redis.text(&format!("SET big {value}")), "+OK|");
    let mut run = |line: &str, reply_room_bytes: usize| {
        let arguments: Vec<Vec<u8>> = line
            .split(' ')
            .map(|word| word.as_bytes().to_vec())
            .collect();
        let context = Context {
            keyspace: &redis.keyspace,
            password_sha256: None,
            now_ms: redis.now_ms,
            reply_room_bytes,
            blocked_clients: 0,
            scripts: None,
        };
        let mut out = Vec::new();
        crate::transactions::execute_with_transactions(&context, &mut redis.client, &arguments)
            .encode(&mut out, false);
        String::from_utf8(out).unwrap()
    };
    assert!(run("GET big", 500).starts_with("-OOM "));
    assert!(run("GET big", 2000).starts_with("$1000\r\n"));
    assert_eq!(run("MULTI", usize::MAX), "+OK\r\n");
    for _ in 0..3 {
        assert_eq!(run("GET big", usize::MAX), "+QUEUED\r\n");
    }
    let replies = run("EXEC", 2500);
    assert!(replies.starts_with("*3\r\n$1000\r\n"), "{replies}");
    assert_eq!(replies.matches("$1000\r\n").count(), 2, "{replies}");
    assert!(replies.contains("-OOM "), "{replies}");
}

#[test]
fn object_encoding_names_redis_s_representations() {
    let mut redis = Harness::new();
    redis.run("SET n 12345");
    redis.run("SET s hello");
    redis.run("SET r 0123456789012345678901234567890123456789012345");
    redis.run("SADD ints 1 2 3");
    redis.run("SADD words a b");
    redis.run("RPUSH l a b");
    assert_eq!(redis.text("OBJECT ENCODING n"), "$3|int|");
    assert_eq!(redis.text("OBJECT ENCODING s"), "$6|embstr|");
    assert_eq!(redis.text("OBJECT ENCODING r"), "$3|raw|");
    assert_eq!(redis.text("OBJECT ENCODING ints"), "$6|intset|");
    assert_eq!(redis.text("OBJECT ENCODING words"), "$8|listpack|");
    assert_eq!(redis.text("OBJECT ENCODING l"), "$8|listpack|");
    assert_eq!(redis.text("OBJECT ENCODING missing"), "$-1|");
    assert_eq!(redis.text("OBJECT REFCOUNT n"), ":1|");
    assert!(redis.text("OBJECT FREQ n").starts_with("-ERR An LFU"));
    assert!(redis.text("OBJECT NOPE n").starts_with("-ERR unknown subcommand"));
}

#[test]
fn info_answers_every_section_or_the_ones_asked_for() {
    let mut redis = Harness::new();
    redis.run("SET a 1");
    redis.run("SET b 2 PX 100000");
    let every = redis.text("INFO");
    for section in ["# Server", "# Clients", "# Memory", "# Persistence", "# Stats", "# Replication", "# CPU", "# Keyspace"] {
        assert!(every.contains(section), "{section}: {every}");
    }
    assert!(every.contains("db0:keys=2,expires=1,avg_ttl=0"), "{every}");
    let keyspace = redis.text("INFO keyspace");
    assert!(keyspace.contains("# Keyspace") && !keyspace.contains("# Server"), "{keyspace}");
}

#[test]
fn debug_object_sleep_and_help_answer_as_redis_does() {
    let mut redis = Harness::new();
    redis.run("SET s hello");
    let object = redis.text("DEBUG OBJECT s");
    assert!(
        object.starts_with("+Value at:0x0 refcount:1 encoding:embstr serializedlength:5"),
        "{object}"
    );
    assert_eq!(redis.text("DEBUG OBJECT missing"), "-ERR no such key|");
    assert_eq!(redis.text("DEBUG SLEEP 0"), "+OK|");
    assert_eq!(redis.text("DEBUG SET-ACTIVE-EXPIRE 0"), "+OK|");
    assert!(redis.text("DEBUG NOPE").starts_with("-ERR unknown subcommand"));
}

#[test]
fn consumer_groups_deliver_acknowledge_and_claim() {
    let mut redis = Harness::new();
    assert_eq!(redis.text("XGROUP CREATE s g $"), "-ERR The XGROUP subcommand requires the key to exist. Note that for CREATE you may want to use the MKSTREAM option to create an empty stream automatically.|");
    assert_eq!(redis.text("XGROUP CREATE s g $ MKSTREAM"), "+OK|");
    assert_eq!(redis.text("XGROUP CREATE s g $"), "-BUSYGROUP Consumer Group name already exists|");
    assert_eq!(redis.text("XADD s 1-0 a 1"), "$3|1-0|");
    assert_eq!(redis.text("XREADGROUP GROUP g c1 STREAMS s >"), "*1|*2|$1|s|*1|*2|$3|1-0|*2|$1|a|$1|1|");
    assert_eq!(redis.text("XREADGROUP GROUP g c1 STREAMS s >"), "*-1|");
    assert_eq!(redis.text("XPENDING s g"), "*4|:1|$3|1-0|$3|1-0|*1|*2|$2|c1|$1|1|");
    redis.now_ms += 5000;
    assert_eq!(redis.text("XCLAIM s g c2 1000 1-0 JUSTID"), "*1|$3|1-0|");
    assert_eq!(redis.text("XACK s g 1-0"), ":1|");
    assert_eq!(redis.text("XPENDING s g"), "*4|:0|$-1|$-1|*-1|");
}

struct TwoUsers;

impl crate::Logins for TwoUsers {
    fn check(&self, user: &[u8], password: &[u8]) -> Option<crate::LoginAccess> {
        match (user, password) {
            (b"writer", b"w-secret") => Some(crate::LoginAccess::ReadWrite),
            (b"reader", b"r-secret") => Some(crate::LoginAccess::Read),
            _ => None,
        }
    }
}

#[test]
fn a_user_the_logins_know_logs_in_and_a_reader_cannot_write() {
    use std::io::{Read, Write};
    let keyspace = MemoryKeyspace::default();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let stopped = std::sync::atomic::AtomicBool::new(false);
    let config = ServerConfig {
        password_sha256: Some(eggdb_crypto::sha256(b"default-secret")),
        max_connections: 8,
        memory_budget: std::sync::Arc::default(),
        cluster: false,
    };
    let session = |input: &[u8]| -> String {
        let mut client = std::net::TcpStream::connect(address).unwrap();
        client.write_all(input).unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        answer
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            crate::serve_with_logins(
                &keyspace,
                &listener,
                &config,
                Some(&TwoUsers),
                &|| stopped.load(std::sync::atomic::Ordering::Acquire),
                &|_| {},
            )
            .unwrap();
        });
        assert_eq!(
            session(b"AUTH writer w-secret\r\nSET k hi\r\nQUIT\r\n"),
            "+OK\r\n+OK\r\n+OK\r\n"
        );
        let read = session(b"AUTH reader r-secret\r\nGET k\r\nSET k bye\r\nQUIT\r\n");
        assert!(read.starts_with("+OK\r\n$2\r\nhi\r\n-NOPERM"), "{read}");
        assert_eq!(
            session(b"AUTH reader wrong\r\nGET k\r\nQUIT\r\n"),
            "-WRONGPASS invalid username-password pair or user is disabled.\r\n-NOAUTH Authentication required.\r\n+OK\r\n"
        );
        let hello = session(b"HELLO 2 AUTH reader r-secret\r\nGET k\r\nQUIT\r\n");
        assert!(hello.starts_with('*'), "{hello}");
        assert!(hello.contains("$2\r\nhi\r\n"), "{hello}");
        assert_eq!(
            session(b"AUTH default-secret\r\nSET k bye\r\nGET k\r\nQUIT\r\n"),
            "+OK\r\n+OK\r\n$3\r\nbye\r\n+OK\r\n"
        );
        let guesses = session(&b"AUTH reader wrong\r\n".repeat(12));
        assert_eq!(guesses.matches("-WRONGPASS").count(), 10, "the connection closes after ten wrong passwords: {guesses}");
        stopped.store(true, std::sync::atomic::Ordering::Release);
    });
}

struct StagedSql<'k> {
    shared: &'k MemoryKeyspace,
    staged: Option<MemoryKeyspace>,
}

struct StagedSessions<'k> {
    shared: &'k MemoryKeyspace,
}

impl SqlSessions for StagedSessions<'_> {
    fn open(&self, _user: Option<&str>) -> Result<Box<dyn SqlSession + '_>, String> {
        Ok(Box::new(StagedSql {
            shared: self.shared,
            staged: None,
        }))
    }
}

impl SqlSession for StagedSql<'_> {
    fn run(&mut self, text: &str) -> Result<Vec<SqlAnswer>, String> {
        let tag = match text {
            "BEGIN" => {
                self.staged = Some(MemoryKeyspace::default());
                "BEGIN"
            }
            "COMMIT" => {
                if let Some(staged) = self.staged.take() {
                    let mut entries = Vec::new();
                    staged.read(0, &mut |keys| {
                        entries = keys.scan(b"")?;
                        Ok(())
                    })?;
                    self.shared.write(0, &mut |keys| {
                        for (key, value) in &entries {
                            keys.put(key, value)?;
                        }
                        Ok(())
                    })?;
                }
                "COMMIT"
            }
            "ROLLBACK" => {
                self.staged = None;
                "ROLLBACK"
            }
            "SELECT 1" => {
                return Ok(vec![SqlAnswer {
                    tag: "SELECT 1".to_owned(),
                    columns: vec!["one".to_owned()],
                    rows: vec![vec![Some("1".to_owned())]],
                }]);
            }
            other => return Err(format!("syntax error at \"{other}\"")),
        };
        Ok(vec![SqlAnswer {
            tag: tag.to_owned(),
            columns: Vec::new(),
            rows: Vec::new(),
        }])
    }

    fn in_block(&self) -> bool {
        self.staged.is_some()
    }

    fn in_block_keys(
        &mut self,
        db: u32,
        body: &mut dyn FnMut(&mut dyn KeysWrite) -> Result<(), String>,
    ) -> Result<(), String> {
        match &self.staged {
            Some(staged) => staged.write(db, body),
            None => Err("no block".to_owned()),
        }
    }
}

fn resp_command(words: &[&str]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", words.len()).into_bytes();
    for word in words {
        out.extend_from_slice(format!("${}\r\n{word}\r\n", word.len()).as_bytes());
    }
    out
}

fn ask_server(client: &mut std::net::TcpStream, words: &[&str]) -> String {
    use std::io::{Read, Write};
    client.write_all(&resp_command(words)).unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut buffer = [0u8; 512];
    let read = client.read(&mut buffer).unwrap();
    String::from_utf8_lossy(&buffer[..read]).replace("\r\n", "|")
}

#[test]
fn key_value_commands_join_the_connection_sql_block_until_it_ends() {
    let keyspace = MemoryKeyspace::default();
    let sessions = StagedSessions { shared: &keyspace };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let stopped = std::sync::atomic::AtomicBool::new(false);
    let config = ServerConfig {
        password_sha256: None,
        max_connections: 8,
        memory_budget: std::sync::Arc::default(),
        cluster: false,
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            serve_with_sql(
                &keyspace,
                &listener,
                &config,
                None,
                Some(&sessions),
                &|| stopped.load(std::sync::atomic::Ordering::Acquire),
                &|_| {},
            )
            .unwrap();
        });
        let mut first = std::net::TcpStream::connect(address).unwrap();
        let mut second = std::net::TcpStream::connect(address).unwrap();
        assert_eq!(ask_server(&mut first, &["EGGDB.SQL", "SELECT 1"]), "*2|*1|$3|one|*1|$1|1|");
        assert_eq!(ask_server(&mut first, &["EGGDB.SQL", "BEGIN"]), "+BEGIN|");
        assert_eq!(ask_server(&mut first, &["SET", "pending", "yes"]), "+OK|");
        assert_eq!(ask_server(&mut first, &["GET", "pending"]), "$3|yes|");
        assert_eq!(ask_server(&mut second, &["GET", "pending"]), "$-1|");
        assert_eq!(ask_server(&mut first, &["EGGDB.SQL", "ROLLBACK"]), "+ROLLBACK|");
        assert_eq!(ask_server(&mut first, &["GET", "pending"]), "$-1|");
        assert_eq!(ask_server(&mut first, &["EGGDB.SQL", "BEGIN"]), "+BEGIN|");
        assert_eq!(ask_server(&mut first, &["SET", "kept", "1"]), "+OK|");
        assert_eq!(ask_server(&mut first, &["EGGDB.SQL", "COMMIT"]), "+COMMIT|");
        assert_eq!(ask_server(&mut second, &["GET", "kept"]), "$1|1|");
        assert!(ask_server(&mut first, &["EGGDB.SQL", "nonsense"]).starts_with("-ERR syntax error"));
        stopped.store(true, std::sync::atomic::Ordering::Release);
    });
}

#[test]
fn eggdb_sql_is_refused_where_the_server_has_no_sql_sessions() {
    let keyspace = MemoryKeyspace::default();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let stopped = std::sync::atomic::AtomicBool::new(false);
    let config = ServerConfig {
        password_sha256: None,
        max_connections: 8,
        memory_budget: std::sync::Arc::default(),
        cluster: false,
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            serve(
                &keyspace,
                &listener,
                &config,
                &|| stopped.load(std::sync::atomic::Ordering::Acquire),
                &|_| {},
            )
            .unwrap();
        });
        let mut client = std::net::TcpStream::connect(address).unwrap();
        assert_eq!(
            ask_server(&mut client, &["EGGDB.SQL", "BEGIN"]),
            "-ERR EGGDB.SQL is not available on this server|"
        );
        stopped.store(true, std::sync::atomic::Ordering::Release);
    });
}
