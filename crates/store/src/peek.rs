//! Search for a short last word ("s", "su") by the text of the newest Threads.
//!
//! FTS5 joins the lists of all the words that start with a prefix before it gives one row, and
//! again for each Message that a query looks up: 0.2 s for one letter in 200,000 Messages. But
//! almost every Message has a word that starts with the letter, so a page is full after a few
//! Threads.

use std::collections::HashSet;

use hyperbox_core::contract::Result;
use hyperbox_core::contract::model::{Address, MessageBody, ThreadId, ThreadRow};
use hyperbox_core::contract::query::{Query, Term};
use hyperbox_core::contract::store::Page;
use rusqlite::types::Value;
use rusqlite::{Connection, Row, params_from_iter};

use crate::codec::Json;
use crate::search::{self, Plan};
use crate::{Db, text};

/// The most Threads whose text one search reads. A long HTML body takes 1 ms.
pub const THREADS: usize = 100;
/// How many Threads a search reads at a time.
const STEP: usize = 50;
/// A longer prefix has few words, and FTS5 joins their lists fast.
const SHORT: usize = 2;

const HEADERS: &str = "m.subject, m.sender, m.to_list, m.cc_list";

fn headers(r: &Row<'_>) -> rusqlite::Result<Vec<String>> {
    let sender: Address = r.get::<_, Json<_>>(2)?.0;
    let to: Vec<Address> = r.get::<_, Json<_>>(3)?.0;
    let cc: Vec<Address> = r.get::<_, Json<_>>(4)?.0;
    Ok(vec![
        r.get(1)?,
        text::people([&sender]),
        text::people(to.iter().chain(&cc)),
    ])
}

const BODY: &str = "b.text, b.html";

fn body(r: &Row<'_>) -> rusqlite::Result<Vec<String>> {
    Ok(vec![text::body(&MessageBody {
        text: r.get(1)?,
        html: r.get(2)?,
        missing: false,
    })])
}

/// A query with a short prefix: the FTS5 query of that prefix, and the other clauses.
pub struct Peek {
    prefix: String,
    rest: Query,
}

impl Peek {
    /// `None` when `query` has no short prefix.
    pub fn new(query: &Query) -> Option<Self> {
        let (at, prefix) = query.clauses.iter().enumerate().find_map(|(at, clause)| {
            let Term::TextPrefix(value) = &clause.term else {
                return None;
            };
            let last = value
                .rsplit(|c: char| !c.is_alphanumeric())
                .find(|word| !word.is_empty())?;
            let short = !clause.negated && last.chars().count() <= SHORT;
            short.then(|| text::prefix(value))?.map(|p| (at, p))
        })?;
        let mut rest = query.clone();
        rest.clauses.remove(at);
        Some(Self { prefix, rest })
    }

    /// The page, or `None` when the newest [`THREADS`] Threads of the other clauses do not fill
    /// it: then only the search index can tell.
    pub fn threads(&self, conn: &Connection, page: Page) -> Result<Option<Vec<ThreadRow>>> {
        let limit = page.limit as usize;
        if limit > THREADS {
            return Ok(None);
        }
        let mut found = Vec::new();
        let mut read = 0;
        let mut next = Page {
            limit: STEP as u32,
            ..page
        };
        while read < THREADS {
            let rows = search::threads(conn, &self.rest, next)?;
            read += rows.len();
            next.before = rows.last().map(|r| (r.date, r.id));
            let end = rows.len() < STEP;
            let ids: Vec<ThreadId> = rows.iter().map(|r| r.id).collect();
            let matching = self.matching(conn, &ids)?;
            found.extend(rows.into_iter().filter(|r| matching.contains(&r.id)));
            if end || found.len() >= limit {
                found.truncate(limit);
                return Ok(Some(found));
            }
            if found.len() * THREADS < limit * read {
                // At this rate the page does not fill.
                break;
            }
        }
        Ok(None)
    }

    /// The Threads of `ids` that match the query.
    pub fn matching(&self, conn: &Connection, ids: &[ThreadId]) -> Result<HashSet<ThreadId>> {
        let mut found = self.with_word(conn, ids, HEADERS, headers)?;
        let left: Vec<ThreadId> = ids
            .iter()
            .copied()
            .filter(|id| !found.contains(id))
            .collect();
        // Bodies are long: they are read only where the headers do not match.
        found.extend(self.with_word(conn, &left, BODY, body)?);
        Ok(found)
    }

    /// The Threads of `ids` with a Message that passes the other clauses and has the prefix in
    /// the texts that `read` takes from `columns`. FTS5 itself finds the words, so they are
    /// split and compared as in the search index.
    fn with_word(
        &self,
        conn: &Connection,
        ids: &[ThreadId],
        columns: &str,
        read: fn(&Row<'_>) -> rusqlite::Result<Vec<String>>,
    ) -> Result<HashSet<ThreadId>> {
        if ids.is_empty() {
            return Ok(HashSet::new());
        }
        let mut plan = Plan::new(
            conn,
            &self.rest,
            Page {
                before: None,
                limit: 0,
            },
        )?;
        plan.params.push(Value::Text(crate::codec::json(ids)?));
        let sql = format!(
            "SELECT m.thread, {columns} FROM messages m LEFT JOIN bodies b ON b.message = m.id
             WHERE m.thread IN (SELECT value FROM json_each(?{})) {}",
            plan.params.len(),
            plan.probes()
        );
        let words = Connection::open_in_memory().db()?;
        words
            .execute_batch(
                "CREATE VIRTUAL TABLE words USING fts5(
                     thread UNINDEXED, text, tokenize = 'unicode61 remove_diacritics 2');
                 BEGIN;",
            )
            .db()?;
        let mut add = words
            .prepare("INSERT INTO words (thread, text) VALUES (?, ?)")
            .db()?;
        let mut messages = conn.prepare_cached(&sql).db()?;
        let mut rows = messages.query(params_from_iter(&plan.params)).db()?;
        while let Some(row) = rows.next().db()? {
            let thread: i64 = row.get(0).db()?;
            // One row for each text: a phrase never runs from one into the next.
            for text in read(row).db()? {
                add.execute((thread, text)).db()?;
            }
        }
        words
            .prepare("SELECT thread FROM words WHERE words MATCH ?")
            .db()?
            .query_map([&self.prefix], |r| r.get(0).map(ThreadId))
            .db()?
            .collect::<rusqlite::Result<_>>()
            .db()
    }
}
