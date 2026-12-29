//! FTS5 tables (<https://sqlite.org/fts5.html>): the text in `%_content`, its inverted index in
//! `%_data` and `%_idx`, the length of each row in `%_docsize` and settings in `%_config`.

use super::fts_search::{
    Answered, SearchedTable, TermSource, Version, begin, keep, row_mark, search,
};
use super::fts5_index::{
    Detail, Index, MAIN_INDEX, PendingTerms, Place, Totals, add_row, decode_places, prefix_mark,
};
use super::tokenizers::{Tokenizer, option_words};
use super::{
    Shadow, StoredTable, dequoted, hidden_column, malformed, option_in, put_varint,
    settle_conflict, shown_column, text_in, varint, wrong,
};
use crate::error::SqlResult;
use crate::native_tables::{
    NativeChange, NativeColumn, NativeConstraint, NativeOperator, NativeRowSink,
};
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::types::Value;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

const FORMAT_VERSION: i64 = 4;
const PAGE_BYTES: i64 = 4050;
const AUTOMERGE: i64 = 4;
const LONGEST_TOKEN: usize = 32_768;

/// Where a table's text is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Content {
    /// In its own `%_content`.
    Own,
    /// Nowhere (`content=''`).
    Nowhere,
    /// In another table, whose column of this name is the rowid.
    Elsewhere { table: String, rowid: String },
}

/// An FTS5 table.
pub(crate) struct Fts5Table {
    name: String,
    columns: Vec<String>,
    unindexed: Vec<bool>,
    searched: SearchedTable,
    prefixes: Vec<usize>,
    content: Content,
    deletes_by_rowid: bool,
    keeps_sizes: bool,
    detail: Detail,
}

struct Settings {
    page_size: usize,
    automerge: usize,
    rank: String,
}

fn truncated(token: &str) -> &str {
    let mut end = token.len().min(LONGEST_TOKEN);
    while !token.is_char_boundary(end) {
        end -= 1;
    }
    &token[..end]
}

impl Fts5Table {
    pub(crate) fn new(name: &str, arguments: &[String]) -> SqlResult<Self> {
        let mut columns = Vec::new();
        let mut unindexed = Vec::new();
        let mut tokenizer = Tokenizer::unicode();
        let mut prefixes = Vec::new();
        let mut content = Content::Own;
        let mut content_rowid = "rowid".to_owned();
        let (mut keeps_sizes, mut deletes_by_rowid) = (true, false);
        let mut detail = Detail::Full;
        for argument in arguments {
            if let Some((option, value)) = option_in(argument) {
                match option.as_str() {
                    "tokenize" => tokenizer = Tokenizer::of_fts5(&option_words(&value))?,
                    "prefix" => {
                        for length in value.split([' ', ',']).filter(|part| !part.is_empty()) {
                            let length: usize = length
                                .parse()
                                .ok()
                                .filter(|length| (1..=999).contains(length))
                                .ok_or_else(|| wrong("prefix length out of range (max 999)"))?;
                            prefixes.push(length);
                        }
                    }
                    "content" if value.is_empty() => content = Content::Nowhere,
                    "content" => {
                        content = Content::Elsewhere {
                            table: value.to_lowercase(),
                            rowid: String::new(),
                        };
                    }
                    "content_rowid" => content_rowid = value,
                    "columnsize" => keeps_sizes = value != "0",
                    "contentless_delete" => deletes_by_rowid = value != "0",
                    "contentless_unindexed" | "locale" => {}
                    "detail" => {
                        detail = match value.to_ascii_lowercase().as_str() {
                            "full" => Detail::Full,
                            "column" | "col" => Detail::Columns,
                            "none" => Detail::Rows,
                            _ => return Err(wrong("malformed detail=... directive")),
                        };
                    }
                    _ => return Err(wrong(format!("unrecognized option: \"{option}\""))),
                }
                continue;
            }
            let words = option_words(argument);
            let Some((column, options)) = words.split_first() else {
                continue;
            };
            if column.eq_ignore_ascii_case("rank") || column.eq_ignore_ascii_case("rowid") {
                return Err(wrong(format!("reserved fts5 column name: {column}")));
            }
            columns.push(dequoted(column));
            unindexed.push(match options {
                [] => false,
                [option] if option.eq_ignore_ascii_case("unindexed") => true,
                [option, ..] => {
                    return Err(wrong(format!("unrecognized column option: {option}")));
                }
            });
        }
        if columns.is_empty() {
            return Err(wrong("fts5: no columns"));
        }
        if let Content::Elsewhere { rowid, .. } = &mut content {
            *rowid = content_rowid;
        }
        if deletes_by_rowid && content != Content::Nowhere {
            return Err(wrong("contentless_delete=1 requires a contentless table"));
        }
        Ok(Self {
            searched: SearchedTable {
                name: name.to_owned(),
                version: Version::Fts5,
                columns: columns.clone(),
                tokenizer,
            },
            name: name.to_owned(),
            columns,
            unindexed,
            prefixes,
            content,
            deletes_by_rowid,
            keeps_sizes,
            detail,
        })
    }

    fn settings(&self, reader: &dyn KeyValueRead) -> SqlResult<Settings> {
        let config = Shadow::open(reader, &self.name, "config")?;
        let read = |key: &str| -> SqlResult<Option<Value>> {
            Ok(config
                .get(reader, &[Value::Text(key.to_owned())])?
                .and_then(|row| row.into_iter().nth(1)))
        };
        let number = |key: &str, default: i64| -> SqlResult<i64> {
            Ok(read(key)?
                .and_then(|value| value.as_integer())
                .unwrap_or(default))
        };
        Ok(Settings {
            page_size: usize::try_from(number("pgsz", PAGE_BYTES)?.clamp(32, 65_000))
                .unwrap_or(4050),
            automerge: usize::try_from(number("automerge", AUTOMERGE)?.clamp(0, 16)).unwrap_or(4),
            rank: read("rank")?.map_or_else(|| "bm25()".to_owned(), |value| text_in(&value)),
        })
    }

    fn index(&self, reader: &dyn KeyValueRead, settings: &Settings) -> SqlResult<Index> {
        Index::open(
            reader,
            &self.name,
            self.detail,
            settings.page_size,
            self.deletes_by_rowid,
        )
    }

    fn places(&self, values: &[String]) -> (HashMap<String, Vec<Place>>, Vec<u64>) {
        let mut places: HashMap<String, Vec<Place>> = HashMap::new();
        let mut sizes = Vec::with_capacity(self.columns.len());
        for (column, text) in values.iter().enumerate() {
            if self.unindexed.get(column).copied().unwrap_or(true) {
                sizes.push(0);
                continue;
            }
            let tokens = self.searched.tokenizer.tokens(text);
            sizes.push(tokens.len() as u64);
            for (position, token) in tokens.iter().enumerate() {
                places
                    .entry(truncated(&token.text).to_owned())
                    .or_default()
                    .push((column as u32, position as u32));
            }
        }
        (places, sizes)
    }

    fn row(&self, reader: &dyn KeyValueRead, rowid: i64) -> SqlResult<Option<Vec<Value>>> {
        match &self.content {
            Content::Nowhere => Ok(None),
            Content::Own => {
                let content = Shadow::open(reader, &self.name, "content")?;
                Ok(content.get(reader, &[Value::BigInt(rowid)])?.map(|row| {
                    row.into_iter()
                        .skip(1)
                        .chain(std::iter::repeat(Value::Null))
                        .take(self.columns.len())
                        .collect()
                }))
            }
            Content::Elsewhere { table, rowid: key } => {
                super::content_row(reader, table, key, &self.columns, rowid)
            }
        }
    }

    fn sizes(&self, reader: &dyn KeyValueRead, rowid: i64) -> SqlResult<Option<Vec<u64>>> {
        if !self.keeps_sizes {
            let Some(row) = self.row(reader, rowid)? else {
                return Ok(None);
            };
            let texts: Vec<String> = row.iter().map(text_in).collect();
            return Ok(Some(self.places(&texts).1));
        }
        let sizes = Shadow::open(reader, &self.name, "docsize")?;
        let Some(bytes) = sizes.blob(reader, &[Value::BigInt(rowid)], 1)? else {
            return Ok(None);
        };
        let mut at = 0;
        (0..self.columns.len())
            .map(|_| {
                if at < bytes.len() {
                    varint(&bytes, &mut at)
                } else {
                    Ok(0)
                }
            })
            .collect::<SqlResult<_>>()
            .map(Some)
    }

    fn rowids(&self, reader: &dyn KeyValueRead) -> SqlResult<Vec<i64>> {
        let mut rowids = Vec::new();
        let end = match self.content {
            Content::Own => "content",
            _ if self.keeps_sizes => "docsize",
            Content::Nowhere => {
                return Err(wrong(format!(
                    "{}: table does not support scanning",
                    self.name
                )));
            }
            Content::Elsewhere { .. } => return self.content_rowids(reader),
        };
        Shadow::open(reader, &self.name, end)?.every(reader, &mut |row| {
            rowids.push(
                row.first()
                    .and_then(Value::as_integer)
                    .ok_or_else(malformed)?,
            );
            Ok(true)
        })?;
        Ok(rowids)
    }

    fn content_rowids(&self, reader: &dyn KeyValueRead) -> SqlResult<Vec<i64>> {
        match &self.content {
            Content::Elsewhere { table, rowid } => super::content_rowids(reader, table, rowid),
            _ => self.rowids(reader),
        }
    }

    fn answer(
        &self,
        reader: &dyn KeyValueRead,
        searched: &Rc<SearchedTable>,
        text: &str,
        column: Option<String>,
    ) -> SqlResult<Rc<Answered>> {
        let settings = self.settings(reader)?;
        let index = self.index(reader, &settings)?;
        let query = searched.query(text, column.as_deref())?;
        let source = IndexedTerms {
            index: &index,
            reader,
            prefixes: &self.prefixes,
        };
        let found = search(&query, &self.columns, &source)?;
        let totals = index.totals(reader, self.columns.len())?;
        let mut sizes = HashMap::new();
        for rowid in &found.rows {
            if let Some(size) = self.sizes(reader, *rowid)? {
                sizes.insert(*rowid, size);
            }
        }
        let answer = Rc::new(Answered {
            table: Rc::clone(searched),
            column,
            text: text.to_owned(),
            found,
            rows: totals.rows,
            tokens: totals.tokens,
            sizes,
        });
        keep(Rc::clone(&answer));
        Ok(answer)
    }

    fn weights(&self, rank: &str) -> SqlResult<Vec<f64>> {
        let bad = || wrong(format!("parse error in rank function: {rank}"));
        let (name, rest) = rank.split_once('(').ok_or_else(bad)?;
        if !name.trim().eq_ignore_ascii_case("bm25") {
            return Err(wrong(format!("no such function: {}", name.trim())));
        }
        rest.trim_end()
            .strip_suffix(')')
            .ok_or_else(bad)?
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(|part| part.parse().map_err(|_| bad()))
            .collect()
    }

    fn remove(
        &self,
        work: &mut Work<'_>,
        rowid: i64,
        given: Option<Vec<Value>>,
    ) -> SqlResult<bool> {
        let row = match given {
            Some(row) => Some(row),
            None => self.row(work.writer, rowid)?,
        };
        let Some(row) = row else {
            return Ok(false);
        };
        let texts: Vec<String> = row.iter().take(self.columns.len()).map(text_in).collect();
        let (places, sizes) = self.places(&texts);
        add_row(
            &mut work.pending,
            rowid,
            &places,
            &self.prefixes,
            self.detail,
            false,
        );
        work.totals.rows = work.totals.rows.saturating_sub(1);
        for (total, size) in work.totals.tokens.iter_mut().zip(&sizes) {
            *total = total.saturating_sub(*size);
        }
        if self.content == Content::Own {
            Shadow::open(work.writer, &self.name, "content")?
                .remove(work.writer, &[Value::BigInt(rowid)])?;
        }
        if self.keeps_sizes {
            Shadow::open(work.writer, &self.name, "docsize")?
                .remove(work.writer, &[Value::BigInt(rowid)])?;
        }
        Ok(true)
    }

    /// Removes a row of a contentless table by finding every term that names it.
    fn remove_by_rowid(&self, work: &mut Work<'_>, rowid: i64) -> SqlResult<bool> {
        let Some(sizes) = self.sizes(work.writer, rowid)? else {
            return Ok(false);
        };
        let settings = self.settings(work.writer)?;
        let index = self.index(work.writer, &settings)?;
        for (term, rows) in index.every_term(work.writer)? {
            if rows.contains_key(&rowid) {
                let posting = work
                    .pending
                    .entry(term)
                    .or_default()
                    .entry(rowid)
                    .or_default();
                posting.deletes = true;
                posting.holds = false;
                posting.places.clear();
            }
        }
        work.totals.rows = work.totals.rows.saturating_sub(1);
        for (total, size) in work.totals.tokens.iter_mut().zip(&sizes) {
            *total = total.saturating_sub(*size);
        }
        Shadow::open(work.writer, &self.name, "docsize")?
            .remove(work.writer, &[Value::BigInt(rowid)])?;
        Ok(true)
    }

    fn remove_row(&self, work: &mut Work<'_>, rowid: i64) -> SqlResult<bool> {
        match (&self.content, self.deletes_by_rowid) {
            (Content::Nowhere, true) => self.remove_by_rowid(work, rowid),
            (Content::Nowhere, false) => Err(wrong(format!(
                "cannot DELETE from contentless fts5 table: {}",
                self.name
            ))),
            _ => self.remove(work, rowid, None),
        }
    }

    fn index_row(&self, work: &mut Work<'_>, rowid: i64, row: &[Value]) -> SqlResult<()> {
        let texts: Vec<String> = row.iter().take(self.columns.len()).map(text_in).collect();
        let (places, sizes) = self.places(&texts);
        add_row(
            &mut work.pending,
            rowid,
            &places,
            &self.prefixes,
            self.detail,
            true,
        );
        work.totals.rows += 1;
        work.totals.tokens.resize(self.columns.len(), 0);
        for (total, size) in work.totals.tokens.iter_mut().zip(&sizes) {
            *total += size;
        }
        if self.keeps_sizes {
            let mut bytes = Vec::new();
            for size in &sizes {
                put_varint(&mut bytes, *size);
            }
            let mut stored = vec![Value::BigInt(rowid), Value::Bytea(bytes)];
            let docsize = Shadow::open(work.writer, &self.name, "docsize")?;
            if self.deletes_by_rowid {
                stored.push(Value::BigInt(work.origin as i64));
            }
            docsize.put(work.writer, &stored)?;
        }
        Ok(())
    }

    fn insert(&self, work: &mut Work<'_>, rowid: i64, row: Vec<Value>) -> SqlResult<()> {
        self.index_row(work, rowid, &row)?;
        if self.content == Content::Own {
            let mut stored = vec![Value::BigInt(rowid)];
            stored.extend(row.into_iter().take(self.columns.len()));
            Shadow::open(work.writer, &self.name, "content")?.put(work.writer, &stored)?;
        }
        Ok(())
    }

    fn next_rowid(&self, reader: &dyn KeyValueRead) -> SqlResult<i64> {
        let end = if self.content == Content::Own {
            "content"
        } else if self.keeps_sizes {
            "docsize"
        } else {
            return Err(wrong("fts5: a rowid is needed to insert into this table"));
        };
        Ok(Shadow::open(reader, &self.name, end)?.last_key(reader)? + 1)
    }

    fn holds_row(&self, reader: &dyn KeyValueRead, rowid: i64) -> SqlResult<bool> {
        let end = match self.content {
            Content::Own => "content",
            _ if self.keeps_sizes => "docsize",
            _ => return Ok(false),
        };
        Ok(Shadow::open(reader, &self.name, end)?
            .get(reader, &[Value::BigInt(rowid)])?
            .is_some())
    }

    fn finish(&self, work: &mut Work<'_>) -> SqlResult<()> {
        let settings = self.settings(work.writer)?;
        let index = self.index(work.writer, &settings)?;
        let pending = std::mem::take(&mut work.pending);
        let automerge = if settings.automerge == 0 {
            usize::from(u8::MAX)
        } else {
            settings.automerge
        };
        index.add(work.writer, &pending, automerge)?;
        index.keep_totals(work.writer, &work.totals)
    }

    fn work<'w>(&self, writer: &'w mut dyn KeyValueWrite) -> SqlResult<Work<'w>> {
        let settings = self.settings(writer)?;
        let index = self.index(writer, &settings)?;
        let totals = index.totals(writer, self.columns.len())?;
        let origin = index.next_origin(writer)?;
        Ok(Work {
            writer,
            pending: PendingTerms::new(),
            totals,
            origin,
        })
    }

    fn rebuild(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        if self.content == Content::Nowhere {
            return Err(wrong(
                "'rebuild' may not be used with a contentless fts5 table",
            ));
        }
        let rowids = self.content_rowids(writer)?;
        self.clear(writer)?;
        let mut work = self.work(writer)?;
        for rowid in rowids {
            crate::cancel::check()?;
            if let Some(row) = self.row(work.writer, rowid)? {
                self.index_row(&mut work, rowid, &row)?;
            }
        }
        self.finish(&mut work)
    }

    fn clear(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        let settings = self.settings(writer)?;
        self.index(writer, &settings)?
            .clear(writer, self.columns.len())?;
        if self.keeps_sizes {
            Shadow::open(writer, &self.name, "docsize")?.clear(writer, &[], &[])?;
        }
        Ok(())
    }

    fn check(&self, reader: &dyn KeyValueRead, against_content: bool) -> SqlResult<()> {
        let settings = self.settings(reader)?;
        let index = self.index(reader, &settings)?;
        let kept = index.every_term(reader)?;
        if self.content == Content::Nowhere
            || (matches!(self.content, Content::Elsewhere { .. }) && !against_content)
        {
            return Ok(());
        }
        let mut expected = PendingTerms::new();
        for rowid in self.content_rowids(reader)? {
            if let Some(row) = self.row(reader, rowid)? {
                let texts: Vec<String> = row.iter().map(text_in).collect();
                add_row(
                    &mut expected,
                    rowid,
                    &self.places(&texts).0,
                    &self.prefixes,
                    self.detail,
                    true,
                );
            }
        }
        if kept == expected {
            Ok(())
        } else {
            Err(malformed())
        }
    }

    /// `INSERT INTO t(t, rank) VALUES(command, value)`.
    fn command(
        &self,
        writer: &mut dyn KeyValueWrite,
        command: &str,
        value: &Value,
    ) -> SqlResult<()> {
        let settings = self.settings(writer)?;
        match command.to_ascii_lowercase().as_str() {
            "optimize" => self.index(writer, &settings)?.optimize(writer),
            "merge" => match value.as_integer() {
                Some(pages) if pages < 0 => self.index(writer, &settings)?.optimize(writer),
                _ => Ok(()),
            },
            "flush" => Ok(()),
            "rebuild" => self.rebuild(writer),
            "delete-all" if self.content == Content::Own => Err(wrong(
                "'delete-all' may only be used with a contentless or external content fts5 table",
            )),
            "delete-all" => self.clear(writer),
            "integrity-check" => self.check(writer, value.as_integer().unwrap_or(0) != 0),
            name @ ("pgsz" | "hashsize" | "automerge" | "usermerge" | "crisismerge" | "rank"
            | "secure-delete" | "deletemerge") => {
                if name == "rank" {
                    self.weights(&text_in(value))?;
                } else if value.as_integer().is_none_or(|number| number < 0) {
                    return Err(wrong("SQL logic error"));
                }
                Shadow::open(writer, &self.name, "config")?
                    .put(writer, &[Value::Text(name.to_owned()), value.clone()])
            }
            _ => Err(wrong("SQL logic error")),
        }
    }
}

struct Work<'w> {
    writer: &'w mut dyn KeyValueWrite,
    pending: PendingTerms,
    totals: Totals,
    origin: u64,
}

struct IndexedTerms<'i> {
    index: &'i Index,
    reader: &'i dyn KeyValueRead,
    prefixes: &'i [usize],
}

impl TermSource for IndexedTerms<'_> {
    fn rows_of(&self, token: &str, prefix: bool) -> SqlResult<BTreeMap<i64, Vec<Place>>> {
        let token = truncated(token);
        let length = token.chars().count();
        let of_prefix = self
            .prefixes
            .iter()
            .position(|kept| prefix && *kept == length);
        let mark = of_prefix.map_or(MAIN_INDEX, prefix_mark);
        let mut term = vec![mark];
        term.extend_from_slice(token.as_bytes());
        let exact = !prefix || of_prefix.is_some();
        let mut rows: BTreeMap<i64, Vec<Place>> = BTreeMap::new();
        for (_, postings) in self.index.terms(self.reader, &term, exact)? {
            for (rowid, posting) in postings {
                rows.entry(rowid)
                    .or_default()
                    .extend(decode_places(&posting.places, self.index.detail())?);
            }
        }
        for places in rows.values_mut() {
            places.sort_unstable();
        }
        Ok(rows)
    }

    fn numbers_tokens(&self) -> bool {
        self.index.detail() == Detail::Full
    }
}

impl StoredTable for Fts5Table {
    fn columns(&self) -> Vec<NativeColumn> {
        let mut columns: Vec<NativeColumn> = self
            .columns
            .iter()
            .map(|name| shown_column(name, ""))
            .collect();
        columns.push(hidden_column(&self.name));
        columns.push(hidden_column("rank"));
        columns
    }

    fn shadows(&self) -> Vec<(&'static str, String)> {
        let name = &self.name;
        let table = |end: &str, body: &str| format!("CREATE TABLE '{name}_{end}'{body}");
        let mut shadows = vec![
            (
                "data",
                table("data", "(id INTEGER PRIMARY KEY, block BLOB)"),
            ),
            (
                "idx",
                table(
                    "idx",
                    "(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID",
                ),
            ),
        ];
        if self.content == Content::Own {
            let columns: String = (0..self.columns.len())
                .map(|at| format!(", c{at}"))
                .collect();
            shadows.push((
                "content",
                table("content", &format!("(id INTEGER PRIMARY KEY{columns})")),
            ));
        }
        if self.keeps_sizes {
            let origin = if self.deletes_by_rowid {
                ", origin INTEGER"
            } else {
                ""
            };
            shadows.push((
                "docsize",
                table(
                    "docsize",
                    &format!("(id INTEGER PRIMARY KEY, sz BLOB{origin})"),
                ),
            ));
        }
        shadows.push((
            "config",
            table("config", "(k PRIMARY KEY, v) WITHOUT ROWID"),
        ));
        shadows
    }

    fn created(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        Shadow::open(writer, &self.name, "config")?.put(
            writer,
            &[
                Value::Text("version".to_owned()),
                Value::BigInt(FORMAT_VERSION),
            ],
        )?;
        let settings = self.settings(writer)?;
        self.index(writer, &settings)?
            .clear(writer, self.columns.len())
    }

    fn rows(
        &self,
        reader: &dyn KeyValueRead,
        constraints: &[NativeConstraint],
        sink: &mut NativeRowSink<'_>,
    ) -> SqlResult<()> {
        let searched = Rc::new(self.searched.clone());
        begin(&searched);
        let own_column = self.columns.len();
        let mut rank = None;
        let mut asked = None;
        let mut wanted = Rowids::default();
        for constraint in constraints {
            match (constraint.column, constraint.operator) {
                (Some(column), NativeOperator::Match) if column == own_column + 1 => {
                    rank = Some(text_in(&constraint.value));
                }
                (Some(column), NativeOperator::Equal) if column == own_column + 1 => {
                    rank = Some(text_in(&constraint.value));
                }
                (Some(column), NativeOperator::Match) if column < own_column => {
                    asked = Some(self.answer(
                        reader,
                        &searched,
                        &text_in(&constraint.value),
                        Some(self.columns[column].clone()),
                    )?);
                }
                (Some(column), NativeOperator::Match | NativeOperator::Equal)
                    if column == own_column =>
                {
                    if constraint.value.is_null() {
                        return Ok(());
                    }
                    asked =
                        Some(self.answer(reader, &searched, &text_in(&constraint.value), None)?);
                }
                (None, _) => wanted.narrow(constraint),
                _ => {}
            }
        }
        let rowids: Vec<i64> = match (&asked, wanted.exact) {
            (Some(answer), _) => answer.found.rows.iter().copied().collect(),
            (None, Some(rowid)) => vec![rowid],
            (None, None) => match self.content {
                Content::Elsewhere { .. } => self.content_rowids(reader)?,
                _ => self.rowids(reader)?,
            },
        };
        let weights = match &asked {
            Some(_) => {
                let rank = match rank {
                    Some(rank) => rank,
                    None => self.settings(reader)?.rank,
                };
                self.weights(&rank)?
            }
            None => Vec::new(),
        };
        for rowid in rowids.into_iter().filter(|rowid| wanted.takes(*rowid)) {
            let mut row = match self.row(reader, rowid)? {
                Some(row) => row,
                None if self.content == Content::Nowhere => vec![Value::Null; own_column],
                None if asked.is_some() && self.content == Content::Own => return Err(malformed()),
                None => continue,
            };
            if self.content == Content::Nowhere
                && asked.is_none()
                && !self.holds_row(reader, rowid)?
            {
                continue;
            }
            row.push(row_mark(&self.name, rowid));
            row.push(match &asked {
                Some(answer) => Value::Double(answer.score(rowid, &weights)),
                None => Value::Null,
            });
            if !sink(rowid, row) {
                break;
            }
        }
        Ok(())
    }

    fn change(
        &self,
        writer: &mut dyn KeyValueWrite,
        changes: Vec<NativeChange>,
    ) -> SqlResult<(usize, Option<i64>)> {
        let own_column = self.columns.len();
        if let [NativeChange::Insert { values, .. }] = changes.as_slice()
            && let Some(command) = values.get(own_column).filter(|value| !value.is_null())
            && text_in(command) != "delete"
        {
            let value = values.get(own_column + 1).cloned().unwrap_or(Value::Null);
            self.command(writer, &text_in(command), &value)?;
            return Ok((0, None));
        }
        let mut work = self.work(writer)?;
        let (mut count, mut last) = (0, None);
        for change in changes {
            match change {
                NativeChange::Insert {
                    rowid,
                    mut values,
                    on_conflict,
                } => {
                    let command = values.get(own_column).cloned().unwrap_or(Value::Null);
                    values.truncate(own_column);
                    if !command.is_null() {
                        let is_delete = text_in(&command) == "delete";
                        let allowed = self.content != Content::Own && !self.deletes_by_rowid;
                        let (Some(rowid), true, true) = (rowid, is_delete, allowed) else {
                            return Err(wrong("SQL logic error"));
                        };
                        self.remove(&mut work, rowid, Some(values))?;
                        continue;
                    }
                    let rowid = match rowid {
                        Some(rowid) => rowid,
                        None => self.next_rowid(work.writer)?,
                    };
                    if self.holds_row(work.writer, rowid)? && self.content != Content::Nowhere {
                        if self.content == Content::Own
                            && !settle_conflict(&self.name, "rowid", on_conflict)?
                        {
                            continue;
                        }
                        self.remove_row(&mut work, rowid)?;
                    } else if self.deletes_by_rowid {
                        self.remove_by_rowid(&mut work, rowid)?;
                    }
                    self.insert(&mut work, rowid, values)?;
                    last = Some(rowid);
                    count += 1;
                }
                NativeChange::Update {
                    rowid,
                    new_rowid,
                    mut values,
                    on_conflict,
                } => {
                    values.truncate(own_column);
                    if new_rowid != rowid && self.holds_row(work.writer, new_rowid)? {
                        if !settle_conflict(&self.name, "rowid", on_conflict)? {
                            continue;
                        }
                        self.remove_row(&mut work, new_rowid)?;
                    }
                    if self.content == Content::Nowhere && !self.deletes_by_rowid {
                        return Err(wrong(format!(
                            "cannot UPDATE contentless fts5 table: {}",
                            self.name
                        )));
                    }
                    self.remove_row(&mut work, rowid)?;
                    self.insert(&mut work, new_rowid, values)?;
                    count += 1;
                }
                NativeChange::Delete(rowid) => {
                    count += usize::from(self.remove_row(&mut work, rowid)?);
                }
            }
        }
        self.finish(&mut work)?;
        Ok((count, last))
    }
}

/// The rowids a query's constraints leave.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Rowids {
    pub(crate) exact: Option<i64>,
    least: Option<i64>,
    most: Option<i64>,
    none: bool,
}

impl Rowids {
    pub(crate) fn narrow(&mut self, constraint: &NativeConstraint) {
        let Some(value) = constraint.value.as_integer() else {
            return;
        };
        match constraint.operator {
            NativeOperator::Equal => {
                self.none |= self.exact.is_some_and(|exact| exact != value);
                self.exact = Some(value);
            }
            NativeOperator::Greater | NativeOperator::GreaterOrEqual => {
                self.least = Some(self.least.map_or(value, |least| least.max(value)));
            }
            NativeOperator::Less | NativeOperator::LessOrEqual => {
                self.most = Some(self.most.map_or(value, |most| most.min(value)));
            }
            _ => {}
        }
    }

    pub(crate) fn takes(&self, rowid: i64) -> bool {
        !self.none
            && self.exact.is_none_or(|exact| exact == rowid)
            && self.least.is_none_or(|least| rowid >= least)
            && self.most.is_none_or(|most| rowid <= most)
    }
}

pub(crate) fn every_fts5_term(
    reader: &dyn KeyValueRead,
    table: &str,
) -> SqlResult<(Fts5Table, PendingTerms)> {
    let text = crate::native_tables::text_of(reader, table)?
        .ok_or_else(|| wrong(format!("no such fts5 table: main.{table}")))?;
    let (module, arguments) =
        crate::native_tables::module_and_arguments(&text).ok_or_else(malformed)?;
    if module != "fts5" {
        return Err(wrong(format!("no such fts5 table: main.{table}")));
    }
    let table = Fts5Table::new(table, &arguments)?;
    let settings = table.settings(reader)?;
    let terms = table.index(reader, &settings)?.every_term(reader)?;
    Ok((table, terms))
}

impl Fts5Table {
    pub(crate) fn column_names(&self) -> &[String] {
        &self.columns
    }

    pub(crate) fn detail(&self) -> Detail {
        self.detail
    }
}
