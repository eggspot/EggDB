//! FTS3 and FTS4 tables (<https://sqlite.org/fts3.html>): the text in `%_content`, its inverted
//! index in `%_segdir` and `%_segments`, and for FTS4 the length of each row in `%_docsize` and
//! the totals in `%_stat`.

use super::fts_search::{
    Answered, SearchedTable, TermSource, Version, begin, keep, row_mark, search,
};
use super::fts4_index::{Index, Terms, put_varint, varint};
use super::fts5::Rowids;
use super::fts5_index::{Place, start_of};
use super::tokenizers::{Tokenizer, option_words};
use super::{
    Shadow, StoredTable, dequoted, hidden_column, malformed, option_in, settle_conflict,
    shown_column, text_in, wrong,
};
use crate::error::SqlResult;
use crate::native_tables::{
    NativeChange, NativeColumn, NativeConstraint, NativeOperator, NativeRowSink,
};
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::types::Value;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

const LANGUAGE: &str = "__langid";
const FTS4_OPTIONS: [&str; 8] = [
    "matchinfo",
    "prefix",
    "compress",
    "uncompress",
    "order",
    "content",
    "languageid",
    "notindexed",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Content {
    Own,
    Nowhere,
    Elsewhere(String),
}

/// An FTS3 or FTS4 table.
pub(crate) struct Fts4Table {
    name: String,
    searched: SearchedTable,
    unindexed: Vec<bool>,
    prefixes: Vec<usize>,
    content: Content,
    language: Option<String>,
    newest_first: bool,
    is_fts4: bool,
    keeps_sizes: bool,
}

#[derive(Default)]
struct Totals {
    rows: u64,
    tokens: Vec<u64>,
    bytes: u64,
}

struct Work<'w> {
    writer: &'w mut dyn KeyValueWrite,
    pending: BTreeMap<i64, Terms>,
    totals: Totals,
}

struct Tokenized {
    places: HashMap<String, Vec<Place>>,
    sizes: Vec<u64>,
    bytes: u64,
}

impl Fts4Table {
    pub(crate) fn new(name: &str, arguments: &[String], is_fts4: bool) -> SqlResult<Self> {
        let mut columns = Vec::new();
        let mut unindexed_names: Vec<String> = Vec::new();
        let mut tokenizer = Tokenizer::simple();
        let mut table = Self {
            name: name.to_owned(),
            searched: SearchedTable {
                name: name.to_owned(),
                version: Version::Fts4,
                columns: Vec::new(),
                tokenizer: Tokenizer::simple(),
            },
            unindexed: Vec::new(),
            prefixes: Vec::new(),
            content: Content::Own,
            language: None,
            newest_first: false,
            is_fts4,
            keeps_sizes: is_fts4,
        };
        for argument in arguments {
            let words = option_words(argument);
            let names_tokenizer = words
                .first()
                .is_some_and(|word| word.eq_ignore_ascii_case("tokenize"));
            if names_tokenizer && words.len() > 1 {
                tokenizer = Tokenizer::of_fts4(&words[1..])?;
                continue;
            }
            if let Some((option, value)) = option_in(argument) {
                let known =
                    option == "tokenize" || (is_fts4 && FTS4_OPTIONS.contains(&option.as_str()));
                if !known {
                    return Err(wrong(format!("unrecognized parameter: {argument}")));
                }
                match option.as_str() {
                    "tokenize" => {
                        let written = argument.split_once('=').map_or("", |(_, value)| value);
                        tokenizer = Tokenizer::of_fts4(&option_words(written))?;
                    }
                    "matchinfo" if value.eq_ignore_ascii_case("fts3") => table.keeps_sizes = false,
                    "matchinfo" => {
                        return Err(wrong(format!("unrecognized matchinfo: {value}")));
                    }
                    "prefix" => {
                        for length in value.split(',').filter(|part| !part.trim().is_empty()) {
                            let length = length.trim().parse().map_err(|_| {
                                wrong(format!("error parsing prefix parameter: {value}"))
                            })?;
                            if length > 0 {
                                table.prefixes.push(length);
                            }
                        }
                    }
                    "order" => {
                        table.newest_first = match value.to_ascii_lowercase().as_str() {
                            "asc" => false,
                            "desc" => true,
                            _ => return Err(wrong(format!("unrecognized order: {value}"))),
                        };
                    }
                    "content" if value.is_empty() => table.content = Content::Nowhere,
                    "content" => table.content = Content::Elsewhere(value.to_lowercase()),
                    "languageid" => table.language = Some(value),
                    "notindexed" => unindexed_names.push(value),
                    _ => return Err(wrong(format!("{option} is not supported"))),
                }
                continue;
            }
            if let Some(column) = words.first() {
                columns.push(dequoted(column));
            }
        }
        if columns.is_empty() {
            columns.push("content".to_owned());
        }
        for name in &unindexed_names {
            if !columns
                .iter()
                .any(|column| column.eq_ignore_ascii_case(name))
            {
                return Err(wrong(format!("no such column: {name}")));
            }
        }
        table.unindexed = columns
            .iter()
            .map(|column| {
                unindexed_names
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(column))
            })
            .collect();
        table.searched.columns = columns;
        table.searched.tokenizer = tokenizer;
        Ok(table)
    }

    fn columns(&self) -> &[String] {
        &self.searched.columns
    }

    fn index(&self, reader: &dyn KeyValueRead) -> SqlResult<Index> {
        Index::open(reader, &self.name, self.newest_first)
    }

    /// The number of the index for a language and a place in the list of prefixes, 0 for whole
    /// tokens.
    fn index_number(&self, language: i64, place: usize) -> i64 {
        language * (self.prefixes.len() as i64 + 1) + place as i64
    }

    fn tokenized(&self, row: &[Value]) -> Tokenized {
        let mut found = Tokenized {
            places: HashMap::new(),
            sizes: Vec::new(),
            bytes: 0,
        };
        for (column, value) in row.iter().take(self.columns().len()).enumerate() {
            let text = text_in(value);
            if self.unindexed[column] {
                found.sizes.push(0);
                continue;
            }
            found.bytes += text.len() as u64;
            let tokens = self.searched.tokenizer.tokens(&text);
            found.sizes.push(tokens.len() as u64);
            for (position, token) in tokens.into_iter().enumerate() {
                found
                    .places
                    .entry(token.text)
                    .or_default()
                    .push((column as u32, position as u32));
            }
        }
        found
    }

    fn note(
        &self,
        pending: &mut BTreeMap<i64, Terms>,
        rowid: i64,
        language: i64,
        found: &Tokenized,
        adds: bool,
    ) {
        let mut put = |number: i64, term: &str, places: &[Place]| {
            let documents = pending
                .entry(number)
                .or_default()
                .entry(term.as_bytes().to_vec())
                .or_default();
            documents.insert(rowid, if adds { places.to_vec() } else { Vec::new() });
        };
        for (token, places) in &found.places {
            put(self.index_number(language, 0), token, places);
        }
        for (at, length) in self.prefixes.iter().enumerate() {
            let mut starts: BTreeMap<&str, Vec<Place>> = BTreeMap::new();
            for (token, places) in &found.places {
                if let Some(start) = start_of(token, *length) {
                    starts.entry(start).or_default().extend_from_slice(places);
                }
            }
            for (start, mut places) in starts {
                places.sort_unstable();
                put(self.index_number(language, at + 1), start, &places);
            }
        }
    }

    /// The columns of a row, with its language after them.
    fn row(&self, reader: &dyn KeyValueRead, rowid: i64) -> SqlResult<Option<(Vec<Value>, i64)>> {
        let count = self.columns().len();
        match &self.content {
            Content::Nowhere => Ok(None),
            Content::Elsewhere(table) => {
                Ok(
                    super::content_row(reader, table, "rowid", self.columns(), rowid)?
                        .map(|row| (row, 0)),
                )
            }
            Content::Own => {
                let content = Shadow::open(reader, &self.name, "content")?;
                Ok(content.get(reader, &[Value::BigInt(rowid)])?.map(|row| {
                    let language = row.get(count + 1).and_then(Value::as_integer).unwrap_or(0);
                    let mut values: Vec<Value> = row.into_iter().skip(1).take(count).collect();
                    values.resize(count, Value::Null);
                    (values, language)
                }))
            }
        }
    }

    fn rowids(&self, reader: &dyn KeyValueRead) -> SqlResult<Vec<i64>> {
        let end = match &self.content {
            Content::Own => "content",
            Content::Elsewhere(table) => return super::content_rowids(reader, table, "rowid"),
            Content::Nowhere if self.keeps_sizes => "docsize",
            Content::Nowhere => return Ok(Vec::new()),
        };
        let mut rowids = Vec::new();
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

    fn totals(&self, reader: &dyn KeyValueRead) -> SqlResult<Totals> {
        let mut totals = Totals {
            tokens: vec![0; self.columns().len()],
            ..Totals::default()
        };
        if !self.is_fts4 {
            totals.rows = self.rowids(reader)?.len() as u64;
            return Ok(totals);
        }
        let stat = Shadow::open(reader, &self.name, "stat")?;
        if let Some(bytes) = stat.blob(reader, &[Value::BigInt(0)], 1)? {
            let mut at = 0;
            totals.rows = varint(&bytes, &mut at)?;
            for tokens in &mut totals.tokens {
                *tokens = varint(&bytes, &mut at)?;
            }
            if at < bytes.len() {
                totals.bytes = varint(&bytes, &mut at)?;
            }
        }
        Ok(totals)
    }

    fn sizes(&self, reader: &dyn KeyValueRead, rowid: i64) -> SqlResult<Vec<u64>> {
        if !self.keeps_sizes {
            return Ok(self
                .row(reader, rowid)?
                .map(|(row, _)| self.tokenized(&row).sizes)
                .unwrap_or_default());
        }
        let bytes = Shadow::open(reader, &self.name, "docsize")?
            .blob(reader, &[Value::BigInt(rowid)], 1)?
            .unwrap_or_default();
        let mut at = 0;
        let mut sizes = Vec::new();
        while at < bytes.len() && sizes.len() < self.columns().len() {
            sizes.push(varint(&bytes, &mut at)?);
        }
        Ok(sizes)
    }

    fn work<'w>(&self, writer: &'w mut dyn KeyValueWrite) -> SqlResult<Work<'w>> {
        let totals = self.totals(writer)?;
        Ok(Work {
            writer,
            pending: BTreeMap::new(),
            totals,
        })
    }

    fn finish(&self, work: &mut Work<'_>) -> SqlResult<()> {
        let index = self.index(work.writer)?;
        for (number, terms) in std::mem::take(&mut work.pending) {
            index.add(work.writer, number, &terms)?;
        }
        if !self.is_fts4 {
            return Ok(());
        }
        let mut bytes = Vec::new();
        put_varint(&mut bytes, work.totals.rows);
        for tokens in &work.totals.tokens {
            put_varint(&mut bytes, *tokens);
        }
        put_varint(&mut bytes, work.totals.bytes);
        Shadow::open(work.writer, &self.name, "stat")?
            .put(work.writer, &[Value::BigInt(0), Value::Bytea(bytes)])
    }

    fn remove_row(&self, work: &mut Work<'_>, rowid: i64) -> SqlResult<bool> {
        if self.content == Content::Nowhere {
            return Err(wrong("SQL logic error"));
        }
        let Some((row, language)) = self.row(work.writer, rowid)? else {
            return Ok(false);
        };
        let found = self.tokenized(&row);
        self.note(&mut work.pending, rowid, language, &found, false);
        work.totals.rows = work.totals.rows.saturating_sub(1);
        work.totals.bytes = work.totals.bytes.saturating_sub(found.bytes);
        for (total, size) in work.totals.tokens.iter_mut().zip(&found.sizes) {
            *total = total.saturating_sub(*size);
        }
        let key = [Value::BigInt(rowid)];
        if self.content == Content::Own {
            Shadow::open(work.writer, &self.name, "content")?.remove(work.writer, &key)?;
        }
        if self.keeps_sizes {
            Shadow::open(work.writer, &self.name, "docsize")?.remove(work.writer, &key)?;
        }
        Ok(true)
    }

    fn index_row(
        &self,
        work: &mut Work<'_>,
        rowid: i64,
        row: &[Value],
        language: i64,
    ) -> SqlResult<()> {
        let found = self.tokenized(row);
        self.note(&mut work.pending, rowid, language, &found, true);
        work.totals.rows += 1;
        work.totals.bytes += found.bytes;
        for (total, size) in work.totals.tokens.iter_mut().zip(&found.sizes) {
            *total += size;
        }
        if self.keeps_sizes {
            let mut bytes = Vec::new();
            for size in &found.sizes {
                put_varint(&mut bytes, *size);
            }
            Shadow::open(work.writer, &self.name, "docsize")?
                .put(work.writer, &[Value::BigInt(rowid), Value::Bytea(bytes)])?;
        }
        Ok(())
    }

    fn insert(
        &self,
        work: &mut Work<'_>,
        rowid: i64,
        row: Vec<Value>,
        language: i64,
    ) -> SqlResult<()> {
        self.index_row(work, rowid, &row, language)?;
        if self.content == Content::Own {
            let mut stored = vec![Value::BigInt(rowid)];
            stored.extend(row);
            if self.language.is_some() {
                stored.push(Value::BigInt(language));
            }
            Shadow::open(work.writer, &self.name, "content")?.put(work.writer, &stored)?;
        }
        Ok(())
    }

    fn holds_row(&self, reader: &dyn KeyValueRead, rowid: i64) -> SqlResult<bool> {
        if self.content != Content::Own {
            return Ok(false);
        }
        Ok(Shadow::open(reader, &self.name, "content")?
            .get(reader, &[Value::BigInt(rowid)])?
            .is_some())
    }

    fn next_rowid(&self, reader: &dyn KeyValueRead) -> SqlResult<i64> {
        let end = if self.content == Content::Own {
            "content"
        } else if self.keeps_sizes {
            "docsize"
        } else {
            return Err(wrong("a docid is needed to insert into this table"));
        };
        Ok(Shadow::open(reader, &self.name, end)?.last_key(reader)? + 1)
    }

    fn rebuild(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        if self.content == Content::Nowhere {
            return Err(wrong("SQL logic error"));
        }
        let rowids = self.rowids(writer)?;
        self.index(writer)?.clear(writer)?;
        for (end, exists) in [("docsize", self.keeps_sizes), ("stat", self.is_fts4)] {
            if exists {
                Shadow::open(writer, &self.name, end)?.clear(writer, &[], &[])?;
            }
        }
        let mut work = Work {
            writer,
            pending: BTreeMap::new(),
            totals: Totals {
                tokens: vec![0; self.columns().len()],
                ..Totals::default()
            },
        };
        for rowid in rowids {
            crate::cancel::check()?;
            if let Some((row, language)) = self.row(work.writer, rowid)? {
                self.index_row(&mut work, rowid, &row, language)?;
            }
        }
        self.finish(&mut work)
    }

    fn check(&self, reader: &dyn KeyValueRead) -> SqlResult<()> {
        let index = self.index(reader)?;
        let mut expected: BTreeMap<i64, Terms> = BTreeMap::new();
        for rowid in self.rowids(reader)? {
            if let Some((row, language)) = self.row(reader, rowid)? {
                self.note(&mut expected, rowid, language, &self.tokenized(&row), true);
            }
        }
        for (number, terms) in &expected {
            if index.every_term(reader, *number)? != *terms {
                return Err(malformed());
            }
        }
        Ok(())
    }

    fn command(&self, writer: &mut dyn KeyValueWrite, command: &str) -> SqlResult<()> {
        let command = command.to_ascii_lowercase();
        match command.split('=').next().unwrap_or_default() {
            "optimize" => {
                let index = self.index(writer)?;
                for number in 0..=self.prefixes.len() as i64 {
                    index.optimize(writer, number)?;
                }
                Ok(())
            }
            "rebuild" => self.rebuild(writer),
            "integrity-check" => self.check(writer),
            "merge" | "automerge" | "nodesize" | "maxpending" | "flush" => Ok(()),
            _ => Err(wrong("SQL logic error")),
        }
    }

    fn answer(
        &self,
        reader: &dyn KeyValueRead,
        searched: &Rc<SearchedTable>,
        text: &str,
        column: Option<String>,
        language: i64,
    ) -> SqlResult<Rc<Answered>> {
        let query = searched.query(text, column.as_deref())?;
        let source = IndexedTerms {
            index: self.index(reader)?,
            table: self,
            reader,
            language,
        };
        let found = search(&query, self.columns(), &source)?;
        let totals = self.totals(reader)?;
        let mut sizes = HashMap::new();
        for rowid in &found.rows {
            sizes.insert(*rowid, self.sizes(reader, *rowid)?);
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

    /// The terms of the table and its columns, for `fts4aux`.
    pub(crate) fn vocabulary(&self, reader: &dyn KeyValueRead) -> SqlResult<(Vec<String>, Terms)> {
        let terms = self.index(reader)?.every_term(reader, 0)?;
        Ok((self.columns().to_vec(), terms))
    }
}

struct IndexedTerms<'i> {
    index: Index,
    table: &'i Fts4Table,
    reader: &'i dyn KeyValueRead,
    language: i64,
}

impl TermSource for IndexedTerms<'_> {
    fn rows_of(&self, token: &str, prefix: bool) -> SqlResult<BTreeMap<i64, Vec<Place>>> {
        let length = token.chars().count();
        let of_prefix = self
            .table
            .prefixes
            .iter()
            .position(|kept| prefix && *kept == length)
            .map(|at| at + 1);
        let number = self
            .table
            .index_number(self.language, of_prefix.unwrap_or(0));
        let exact = !prefix || of_prefix.is_some();
        let found = self
            .index
            .terms(self.reader, number, token.as_bytes(), exact)?;
        let mut rows: BTreeMap<i64, Vec<Place>> = BTreeMap::new();
        for (rowid, places) in found.into_values().flatten() {
            rows.entry(rowid).or_default().extend(places);
        }
        for places in rows.values_mut() {
            places.sort_unstable();
        }
        Ok(rows)
    }
}

impl StoredTable for Fts4Table {
    fn columns(&self) -> Vec<NativeColumn> {
        let mut columns: Vec<NativeColumn> = self
            .searched
            .columns
            .iter()
            .map(|name| shown_column(name, ""))
            .collect();
        columns.push(hidden_column(&self.name));
        columns.push(hidden_column("docid"));
        columns.push(hidden_column(self.language.as_deref().unwrap_or(LANGUAGE)));
        columns
    }

    fn shadows(&self) -> Vec<(&'static str, String)> {
        let table = |end: &str, body: &str| format!("CREATE TABLE '{}_{end}'({body})", self.name);
        let mut shadows = Vec::new();
        if self.content == Content::Own {
            let mut columns: String = self
                .searched
                .columns
                .iter()
                .enumerate()
                .map(|(at, name)| format!(", 'c{at}{}'", name.replace('\'', "''")))
                .collect();
            if self.language.is_some() {
                columns.push_str(", langid");
            }
            shadows.push((
                "content",
                table("content", &format!("docid INTEGER PRIMARY KEY{columns}")),
            ));
        }
        shadows.push((
            "segments",
            table("segments", "blockid INTEGER PRIMARY KEY, block BLOB"),
        ));
        shadows.push((
            "segdir",
            table(
                "segdir",
                "level INTEGER,idx INTEGER,start_block INTEGER,leaves_end_block INTEGER,end_block INTEGER,root BLOB,PRIMARY KEY(level, idx)",
            ),
        ));
        if self.keeps_sizes {
            shadows.push((
                "docsize",
                table("docsize", "docid INTEGER PRIMARY KEY, size BLOB"),
            ));
        }
        if self.is_fts4 {
            shadows.push(("stat", table("stat", "id INTEGER PRIMARY KEY, value BLOB")));
        }
        shadows
    }

    fn rows(
        &self,
        reader: &dyn KeyValueRead,
        constraints: &[NativeConstraint],
        sink: &mut NativeRowSink<'_>,
    ) -> SqlResult<()> {
        let searched = Rc::new(self.searched.clone());
        begin(&searched);
        let count = self.columns().len();
        let mut wanted = Rowids::default();
        let mut language = None;
        for constraint in constraints {
            match constraint.column {
                Some(column) if column == count + 1 => wanted.narrow(constraint),
                None => wanted.narrow(constraint),
                Some(column)
                    if column == count + 2 && constraint.operator == NativeOperator::Equal =>
                {
                    language = constraint.value.as_integer();
                }
                _ => {}
            }
        }
        let mut asked = None;
        for constraint in constraints {
            let is_question = match constraint.operator {
                NativeOperator::Match => constraint.column.is_some_and(|column| column <= count),
                NativeOperator::Equal => constraint.column == Some(count),
                _ => false,
            };
            if !is_question {
                continue;
            }
            if constraint.value.is_null() {
                return Ok(());
            }
            let column = constraint
                .column
                .and_then(|column| self.columns().get(column))
                .cloned();
            asked = Some(self.answer(
                reader,
                &searched,
                &text_in(&constraint.value),
                column,
                language.unwrap_or(0),
            )?);
        }
        let mut rowids: Vec<i64> = match (&asked, wanted.exact) {
            (Some(answer), _) => answer.found.rows.iter().copied().collect(),
            (None, Some(rowid)) => vec![rowid],
            (None, None) => self.rowids(reader)?,
        };
        if self.newest_first {
            rowids.reverse();
        }
        for rowid in rowids.into_iter().filter(|rowid| wanted.takes(*rowid)) {
            let (mut row, spoken) = match self.row(reader, rowid)? {
                Some(found) => found,
                None if self.content == Content::Nowhere => (vec![Value::Null; count], 0),
                None => continue,
            };
            if language.is_some_and(|language| language != spoken) {
                continue;
            }
            row.push(row_mark(&self.name, rowid));
            row.push(Value::BigInt(rowid));
            row.push(Value::BigInt(spoken));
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
        let count = self.columns().len();
        if let [NativeChange::Insert { values, .. }] = changes.as_slice()
            && let Some(command) = values.get(count).filter(|value| !value.is_null())
        {
            self.command(writer, &text_in(command))?;
            return Ok((0, None));
        }
        let mut work = self.work(writer)?;
        let (mut changed, mut last) = (0, None);
        for change in changes {
            let (rowid, new_rowid, mut values, on_conflict) = match change {
                NativeChange::Delete(rowid) => {
                    changed += usize::from(self.remove_row(&mut work, rowid)?);
                    continue;
                }
                NativeChange::Insert {
                    rowid,
                    values,
                    on_conflict,
                } => {
                    let given = values.get(count + 1).and_then(Value::as_integer).or(rowid);
                    let new_rowid = match given {
                        Some(rowid) => rowid,
                        None => self.next_rowid(work.writer)?,
                    };
                    last = Some(new_rowid);
                    (None, new_rowid, values, on_conflict)
                }
                NativeChange::Update {
                    rowid,
                    new_rowid,
                    values,
                    on_conflict,
                } => {
                    let document = values.get(count + 1).and_then(Value::as_integer);
                    let new_rowid = match document {
                        Some(document) if document != rowid => document,
                        _ => new_rowid,
                    };
                    (Some(rowid), new_rowid, values, on_conflict)
                }
            };
            let language = values
                .get(count + 2)
                .and_then(Value::as_integer)
                .unwrap_or(0);
            if self.language.is_none() && language != 0 {
                return Err(wrong("SQL logic error"));
            }
            if rowid != Some(new_rowid) && self.holds_row(work.writer, new_rowid)? {
                if !settle_conflict(&self.name, "docid", on_conflict)? {
                    continue;
                }
                self.remove_row(&mut work, new_rowid)?;
            }
            if let Some(rowid) = rowid {
                self.remove_row(&mut work, rowid)?;
            }
            values.truncate(count);
            self.insert(&mut work, new_rowid, values, language)?;
            changed += 1;
        }
        self.finish(&mut work)?;
        Ok((changed, last))
    }
}
