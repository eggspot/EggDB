use crate::mutate::Random;
use crate::sign_in::SignIn;
use eggdb_parquet::{Cell, Column, ColumnType};
use std::panic::{AssertUnwindSafe, catch_unwind};

const CORPUS_SIZE: usize = 24;
const LARGEST_DECODED: usize = 1 << 20;

/// One decoder EggDB runs on untrusted bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    Zstd,
    Lz4,
    Sqlite,
    Arrow,
    Parquet,
    Bson,
    SignIn(SignIn),
}

fn sample_text(random: &mut Random) -> Vec<u8> {
    let words: [&[u8]; 6] = [
        b"egg ",
        b"database ",
        b"row ",
        b"page ",
        b"0123 ",
        b"\xff\x00",
    ];
    let mut text = Vec::new();
    for _ in 0..random.below(400) {
        text.extend_from_slice(words[random.below(words.len())]);
    }
    if random.below(3) == 0 {
        let length = random.below(200);
        text.extend(random.bytes(length));
    }
    text
}

pub(crate) fn guarded<T>(work: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(work)).map_err(|panic| {
        panic
            .downcast_ref::<&str>()
            .map(|text| (*text).to_owned())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic".to_owned())
    })
}

impl Target {
    pub(crate) fn named(name: &str) -> Option<Self> {
        Some(match name {
            "zstd" => Self::Zstd,
            "lz4" => Self::Lz4,
            "sqlite" => Self::Sqlite,
            "arrow" => Self::Arrow,
            "parquet" => Self::Parquet,
            "bson" => Self::Bson,
            other => return SignIn::named(other).map(Self::SignIn),
        })
    }

    /// Whether the target could make the keys and fixtures it needs.
    pub(crate) fn ready(self) -> Result<(), String> {
        match self {
            Self::SignIn(target) => target.ready(),
            _ => Ok(()),
        }
    }

    /// Every target's name, as the command line takes it.
    pub(crate) fn names() -> Vec<&'static str> {
        let mut names = vec!["zstd", "lz4", "sqlite", "arrow", "parquet", "bson"];
        names.extend(SignIn::names());
        names
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::Lz4 => "lz4",
            Self::Sqlite => "sqlite",
            Self::Arrow => "arrow",
            Self::Parquet => "parquet",
            Self::Bson => "bson",
            Self::SignIn(target) => target.name(),
        }
    }

    /// Valid inputs to start mutating from.
    pub(crate) fn corpus(self, random: &mut Random) -> Vec<Vec<u8>> {
        if let Self::SignIn(target) = self {
            let mut corpus = target.corpus(random);
            if corpus.is_empty() {
                corpus.push(Vec::new());
            }
            return corpus;
        }
        (0..CORPUS_SIZE)
            .map(|_| match self {
                Self::Zstd => eggdb_storage::compress_zstd(&sample_text(random)),
                Self::Lz4 => eggdb_storage::compress_lz4_frame(&sample_text(random)),
                Self::Sqlite => sqlite_sample(random),
                Self::Arrow => arrow_sample(random),
                Self::Parquet => eggdb_parquet::write(&sample_columns(random)).unwrap_or_default(),
                Self::Bson => bson_sample(random),
                Self::SignIn(_) => Vec::new(),
            })
            .collect()
    }

    /// Decodes `input`, which must not panic; an input whose decoding succeeds is checked further
    /// where the format allows (a decompressed frame compresses and decompresses back).
    pub(crate) fn check(self, input: &[u8]) -> Result<(), String> {
        match self {
            Self::SignIn(target) => target.check(input),
            Self::Zstd => {
                let decoded = guarded(|| eggdb_storage::decompress_zstd(input, LARGEST_DECODED))?;
                if let Ok(plain) = decoded {
                    let again = eggdb_storage::compress_zstd(&plain);
                    let back = guarded(|| eggdb_storage::decompress_zstd(&again, plain.len()))?;
                    if back.as_deref() != Ok(plain.as_slice()) {
                        return Err("a decoded frame does not round-trip".to_owned());
                    }
                }
                Ok(())
            }
            Self::Lz4 => {
                guarded(|| eggdb_storage::decompress_lz4_frame(input, LARGEST_DECODED))?;
                Ok(())
            }
            Self::Sqlite => {
                guarded(|| {
                    if let Ok(file) =
                        eggdb_sqlite_format::SqliteFile::from_bytes(input.to_vec(), &[])
                        && let Ok(schema) = file.schema()
                    {
                        let roots: Vec<u32> = schema.iter().map(|entry| entry.root_page).collect();
                        for root in &roots {
                            let _ = file.rows(*root);
                            let _ = file.index_records(*root);
                        }
                        let _ = eggdb_sqlite_format::recover_rows(input, &roots);
                    }
                    let _ = eggdb_sqlite_format::guess_page_size(input);
                })?;
                Ok(())
            }
            Self::Arrow => {
                guarded(|| eggdb_arrow::read(input))?;
                Ok(())
            }
            Self::Parquet => {
                guarded(|| eggdb_parquet::read(input))?;
                Ok(())
            }
            Self::Bson => {
                let decoded = guarded(|| eggdb_bson::read_document(input))?;
                if let Ok((document, _)) = decoded {
                    let again = document.to_bytes();
                    let stable = match guarded(|| eggdb_bson::read_document(&again))? {
                        Ok((reread, _)) => reread.to_bytes() == again,
                        Err(_) => false,
                    };
                    if !stable {
                        return Err("a decoded BSON document does not round-trip".to_owned());
                    }
                }
                Ok(())
            }
        }
    }
}

fn sqlite_sample(random: &mut Random) -> Vec<u8> {
    let rows = (0..random.below(300) as i64)
        .map(|rowid| eggdb_sqlite_format::SqliteRow {
            rowid,
            values: vec![
                eggdb_sqlite_format::SqliteValue::Integer(rowid * 7),
                eggdb_sqlite_format::SqliteValue::Text(
                    String::from_utf8_lossy(&sample_text(random)).into_owned(),
                ),
            ],
        })
        .collect();
    let objects = vec![eggdb_sqlite_format::SqliteObject::Table {
        name: "t".to_owned(),
        sql: "CREATE TABLE t(a, b)".to_owned(),
        rows,
    }];
    eggdb_sqlite_format::write_database(&objects).unwrap_or_default()
}

fn bson_sample(random: &mut Random) -> Vec<u8> {
    let mut inner = eggdb_bson::Document::new();
    inner.insert("n", eggdb_bson::Bson::Double(random.next() as f64));
    let mut document = eggdb_bson::Document::new();
    document.insert(
        "name",
        eggdb_bson::Bson::String(String::from_utf8_lossy(&sample_text(random)).into_owned()),
    );
    document.insert("inner", eggdb_bson::Bson::Document(inner));
    document.insert(
        "list",
        eggdb_bson::Bson::Array(
            (0..random.below(10))
                .map(|at| eggdb_bson::Bson::Double(at as f64))
                .collect(),
        ),
    );
    document.to_bytes()
}

fn arrow_sample(random: &mut Random) -> Vec<u8> {
    eggdb_arrow::write_stream(&sample_columns(random)).unwrap_or_default()
}

fn sample_columns(random: &mut Random) -> Vec<Column> {
    let count = random.below(50);
    let numbers = Column {
        name: "n".to_owned(),
        column_type: ColumnType::Int64,
        nullable: true,
        cells: (0..count)
            .map(|at| {
                if at % 5 == 0 {
                    Cell::Null
                } else {
                    Cell::Int(at as i64)
                }
            })
            .collect(),
    };
    let texts = Column {
        name: "t".to_owned(),
        column_type: ColumnType::Text,
        nullable: false,
        cells: (0..count)
            .map(|at| Cell::Bytes(format!("row {at}").into_bytes()))
            .collect(),
    };
    vec![numbers, texts]
}
