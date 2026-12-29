pub(super) use eggdb::keyspace::{
    CONNECT_COLLECTIONS, DAV_COLLECTIONS, DYNAMODB_COLLECTIONS, DatabaseKeyspace, ES_COLLECTIONS,
    ETCD_COLLECTIONS, GRAPH_COLLECTIONS, KAFKA_COLLECTIONS, MAIL_COLLECTIONS,
    MEMCACHED_COLLECTIONS, MONGO_COLLECTIONS, MQTT_COLLECTIONS, NATS_COLLECTIONS,
    OBJECT_COLLECTIONS, QUEUE_COLLECTIONS, RDF_COLLECTIONS, RESP_COLLECTIONS,
    ZOOKEEPER_COLLECTIONS,
};

/// The database's stored roles as RESP users (D1364): a role that may log in and has a
/// password logs in with `AUTH <role> <password>`, reaching what `eggdb_sql::protocol_access`
/// gives it.
pub(super) struct RoleLogins<'d> {
    pub(super) db: &'d eggdb::Database,
}

impl RoleLogins<'_> {
    fn access(&self, user: &str, password: &[u8]) -> Option<eggdb_sql::ProtocolAccess> {
        let store = eggdb::sql::Store(self.db);
        let reader = eggdb_sql::KeyValueStore::begin_read(&store).ok()?;
        let verifier = eggdb_pgwire::ScramVerifier::from_stored(
            &eggdb_sql::login_verifier(&reader, user).ok()??,
        )?;
        if !verifier.matches_password(password) {
            return None;
        }
        eggdb_sql::protocol_access(&reader, user).ok()?
    }
}

impl eggdb_resp::Logins for RoleLogins<'_> {
    fn check(&self, user: &[u8], password: &[u8]) -> Option<eggdb_resp::LoginAccess> {
        match self.access(std::str::from_utf8(user).ok()?, password)? {
            eggdb_sql::ProtocolAccess::Read => Some(eggdb_resp::LoginAccess::Read),
            eggdb_sql::ProtocolAccess::ReadWrite => Some(eggdb_resp::LoginAccess::ReadWrite),
        }
    }
}

impl eggdb_esrest::RoleLogins for RoleLogins<'_> {
    fn check(&self, user: &str, password: &str) -> Option<eggdb_esrest::RoleAccess> {
        match self.access(user, password.as_bytes())? {
            eggdb_sql::ProtocolAccess::Read => Some(eggdb_esrest::RoleAccess::Read),
            eggdb_sql::ProtocolAccess::ReadWrite => Some(eggdb_esrest::RoleAccess::ReadWrite),
        }
    }
}

impl eggdb_mongowire::RoleLogins for RoleLogins<'_> {
    fn login(&self, user: &str) -> Option<eggdb_mongowire::RoleLogin> {
        const ADMIN: &str = "admin";
        let store = eggdb::sql::Store(self.db);
        let reader = eggdb_sql::KeyValueStore::begin_read(&store).ok()?;
        let verifier = eggdb_pgwire::ScramVerifier::from_stored(
            &eggdb_sql::login_verifier(&reader, user).ok()??,
        )?;
        let superuser = eggdb_sql::stored_role(&reader, user).ok()??.superuser;
        let roles = match eggdb_sql::protocol_access(&reader, user).ok()?? {
            _ if superuser => vec![("root", ADMIN)],
            eggdb_sql::ProtocolAccess::Read => vec![("readAnyDatabase", ADMIN)],
            eggdb_sql::ProtocolAccess::ReadWrite => {
                vec![
                    ("readWriteAnyDatabase", ADMIN),
                    ("dbAdminAnyDatabase", ADMIN),
                ]
            }
        };
        Some(eggdb_mongowire::RoleLogin { verifier, roles })
    }
}

/// SQL sessions for RESP connections' `EGGDB.SQL` (#147), on the database whose collections
/// hold the RESP databases' keys, so a connection's key-value commands join its SQL session's
/// open transaction block.
pub(super) struct RespSqlSessions<'d> {
    pub(super) store: eggdb::sql::Store<'d>,
    pub(super) user: String,
    pub(super) database: String,
}

struct RespSqlSession<'s> {
    session: eggdb_sql::Session<'s>,
    past_every_key: Vec<u8>,
}

impl eggdb_resp::SqlSessions for RespSqlSessions<'_> {
    fn open(&self, user: Option<&str>) -> Result<Box<dyn eggdb_resp::SqlSession + '_>, String> {
        let mut session = self.store.session(eggdb_sql::Dialect::PostgreSql);
        match user {
            Some(role) => session
                .identify_role(role, &self.database)
                .map_err(|error| error.message().to_owned())?,
            None => session.identify(&self.user, &self.database),
        }
        Ok(Box::new(RespSqlSession {
            session,
            past_every_key: vec![u8::MAX; self.store.0.max_key_bytes().saturating_add(1)],
        }))
    }
}

fn answer_of(result: eggdb_sql::QueryResult) -> eggdb_resp::SqlAnswer {
    eggdb_resp::SqlAnswer {
        tag: result.tag,
        columns: result
            .columns
            .unwrap_or_default()
            .into_iter()
            .map(|column| column.name)
            .collect(),
        rows: result
            .rows
            .iter()
            .map(|row| row.iter().map(eggdb_sql::Value::to_text).collect())
            .collect(),
    }
}

impl eggdb_resp::SqlSession for RespSqlSession<'_> {
    fn run(&mut self, text: &str) -> Result<Vec<eggdb_resp::SqlAnswer>, String> {
        let mut answers = Vec::new();
        self.session
            .execute(text, &mut |result| answers.push(answer_of(result)))
            .map_err(|error| error.message().to_owned())?;
        Ok(answers)
    }

    fn in_block(&self) -> bool {
        self.session.in_block()
    }

    fn in_block_keys(
        &mut self,
        db: u32,
        body: &mut dyn FnMut(&mut dyn eggdb_resp::KeysWrite) -> Result<(), String>,
    ) -> Result<(), String> {
        let collection = format!("{RESP_COLLECTIONS}{db}");
        let past_every_key = &self.past_every_key;
        self.session
            .write_in_block("RESP", |writer| {
                let mut keys = BlockKeys {
                    writer,
                    collection: &collection,
                    past_every_key,
                };
                body(&mut keys).map_err(|reason| {
                    eggdb_sql::SqlError::new(eggdb_sql::SqlState::DATA_EXCEPTION, reason)
                })
            })
            .map_err(|error| error.message().to_owned())
    }
}

/// One RESP database's keys inside a SQL session's open block: its collection, read and written
/// through the block's writes.
struct BlockKeys<'w> {
    writer: &'w mut dyn eggdb_sql::KeyValueWrite,
    collection: &'w str,
    past_every_key: &'w [u8],
}

fn sql_failed(error: eggdb_sql::SqlError) -> String {
    error.message().to_owned()
}

impl BlockKeys<'_> {
    fn visit_between(
        &self,
        start: &[u8],
        end: &[u8],
        visit: &mut eggdb_resp::EntryVisitor<'_>,
    ) -> Result<(), String> {
        let mut refused = None;
        self.writer
            .collection_scan(
                self.collection,
                start,
                end,
                eggdb_sql::ScanDirection::Forward,
                &mut |key, value| match visit(key, value) {
                    Ok(go_on) => Ok(go_on),
                    Err(reason) => {
                        refused = Some(reason);
                        Ok(false)
                    }
                },
            )
            .map_err(sql_failed)?;
        refused.map_or(Ok(()), Err)
    }
}

impl eggdb_resp::KeysRead for BlockKeys<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
        self.writer
            .collection_get(self.collection, key)
            .map_err(sql_failed)
    }

    fn keys(&self) -> Result<Vec<Vec<u8>>, String> {
        let mut keys = Vec::new();
        self.visit_between(b"", self.past_every_key, &mut |key, _| {
            keys.push(key.to_vec());
            Ok(true)
        })?;
        Ok(keys)
    }

    fn visit_keys(
        &self,
        visit: &mut dyn FnMut(Vec<u8>) -> Result<bool, String>,
    ) -> Result<(), String> {
        self.visit_between(b"", self.past_every_key, &mut |key, _| visit(key.to_vec()))
    }

    fn scan(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
        let mut found = Vec::new();
        self.visit_prefix(prefix, &mut |key, value| {
            found.push((key.to_vec(), value.to_vec()));
            Ok(true)
        })?;
        Ok(found)
    }

    fn visit_prefix(
        &self,
        prefix: &[u8],
        visit: &mut eggdb_resp::EntryVisitor<'_>,
    ) -> Result<(), String> {
        let end = eggdb_keyspace::keys_after_prefix(prefix);
        self.visit_between(prefix, end.as_deref().unwrap_or(self.past_every_key), visit)
    }

    fn visit_range(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        visit: &mut eggdb_resp::EntryVisitor<'_>,
    ) -> Result<(), String> {
        self.visit_between(start, end.unwrap_or(self.past_every_key), visit)
    }
}

impl eggdb_resp::KeysWrite for BlockKeys<'_> {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), String> {
        if self
            .writer
            .collection_put(self.collection, key, value, None)
            .map_err(sql_failed)?
        {
            return Ok(());
        }
        self.writer
            .create_collection(self.collection)
            .map_err(sql_failed)?;
        self.writer
            .collection_put(self.collection, key, value, None)
            .map_err(sql_failed)
            .map(drop)
    }

    fn delete(&mut self, key: &[u8]) -> Result<bool, String> {
        self.writer
            .collection_delete(self.collection, key)
            .map(|deleted| deleted.unwrap_or(false))
            .map_err(sql_failed)
    }

    fn clear(&mut self) -> Result<(), String> {
        for key in eggdb_resp::KeysRead::keys(self)? {
            self.delete(&key)?;
        }
        Ok(())
    }
}
