//! Remembers Message-IDs of drafts that vanished from the server (for example on standard IMAP
//! where moving a draft from Drafts to Trash deletes the Drafts UID and creates a new Trash UID
//! without `\Draft`), and checks whether a trashed message is a known Hyperbox server-draft copy.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use hyperbox_core::contract::Result;
use hyperbox_core::contract::model::{
    AccountId, FolderId, FolderRole, MessageBody, MessageMeta, ThreadId,
};
use hyperbox_core::contract::query::{Clause, FolderRef, Query, Term};
use hyperbox_core::contract::source::DraftMirror;
use hyperbox_core::contract::store::{Page, Store};
use rusqlite::{Connection, params};

use crate::queue::{Db as _, json};

/// Cache table in `queue.sqlite`, made at each open (`Queue::open`), so older builds ignore it.
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS vanished_drafts (
    account INTEGER NOT NULL,
    message_id TEXT NOT NULL,
    sender TEXT NOT NULL DEFAULT '',
    thread INTEGER NOT NULL DEFAULT 0,
    at INTEGER NOT NULL,
    PRIMARY KEY (account, message_id)
) WITHOUT ROWID;
";

/// How long a vanished draft's Message-ID is remembered while waiting for its Trash copy (ms).
const KEEP_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Special folder ids used to classify drafts vs sent/trashed copies.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Roles {
    pub drafts: Option<FolderId>,
    pub trash: Option<FolderId>,
    pub sent: Option<FolderId>,
}

/// Metadata remembered for a draft that vanished from the server while waiting for its Trash copy.
#[derive(Debug, Clone)]
pub(crate) struct VanishedDraft {
    pub sender: String,
    pub thread: Option<ThreadId>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Whether `m` is a non-draft copy living outside Drafts and Trash (or in Sent).
pub(crate) fn is_non_draft_outside_drafts_and_trash(m: &MessageMeta, roles: Roles) -> bool {
    !m.flags.draft
        && (roles.sent.is_some_and(|s| m.folders.contains(&s))
            || (!roles.drafts.is_some_and(|d| m.folders.contains(&d))
                && !roles.trash.is_some_and(|t| m.folders.contains(&t))))
}

fn has_in_messages(
    messages: &[(MessageMeta, MessageBody)],
    account: AccountId,
    message_id: &str,
    exclude_remote: Option<&str>,
    roles: Roles,
) -> bool {
    messages.iter().any(|(m, _)| {
        m.account == account
            && exclude_remote.is_none_or(|r| m.remote_id != r)
            && m.message_id.as_deref() == Some(message_id)
            && is_non_draft_outside_drafts_and_trash(m, roles)
    })
}

fn has_in_recent_threads(
    store: &dyn Store,
    account: AccountId,
    message_id: &str,
    exclude_remote: Option<&str>,
    skip_thread: Option<ThreadId>,
    roles: Roles,
) -> Result<bool> {
    let mut query = Query::default().and(Term::Account(account));
    query.clauses.push(Clause {
        negated: true,
        term: Term::In(FolderRef::Role(FolderRole::Drafts)),
    });
    query.clauses.push(Clause {
        negated: true,
        term: Term::In(FolderRef::Role(FolderRole::Trash)),
    });
    for row in store.threads(
        &query,
        Page {
            before: None,
            limit: 32,
        },
    )? {
        if Some(row.id) == skip_thread {
            continue;
        }
        let msgs = store.thread(row.id)?;
        if has_in_messages(&msgs, account, message_id, exclude_remote, roles) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `store` already contains a non-draft copy of `message_id` in `account` outside Drafts
/// and Trash (excluding `exclude_remote` if given).
pub(crate) fn has_non_draft_copy(
    store: &dyn Store,
    account: AccountId,
    message_id: &str,
    exclude_remote: Option<&str>,
    hint_thread: Option<ThreadId>,
    check_recent: bool,
    roles: Roles,
) -> Result<bool> {
    let mut hint_empty = true;
    if let Some(tid) = hint_thread {
        let msgs = store.thread(tid)?;
        if !msgs.is_empty() {
            hint_empty = false;
            if has_in_messages(&msgs, account, message_id, exclude_remote, roles) {
                return Ok(true);
            }
        }
    }
    if let Some(rid) = exclude_remote {
        for tid in store.threads_for_remote(account, &[rid.to_owned()])? {
            if Some(tid) == hint_thread {
                continue;
            }
            let msgs = store.thread(tid)?;
            if has_in_messages(&msgs, account, message_id, exclude_remote, roles) {
                return Ok(true);
            }
        }
    }
    if hint_empty || check_recent {
        return has_in_recent_threads(
            store,
            account,
            message_id,
            exclude_remote,
            hint_thread,
            roles,
        );
    }
    Ok(false)
}

/// If `remote_id` is currently stored as a draft, has a non-empty Message-ID, and the store does
/// not already contain a non-draft copy of that Message-ID outside Drafts and Trash, remember that
/// Message-ID before the row is deleted so a subsequent Trash copy without `\Draft` stays a draft.
pub(crate) fn note_if_draft(
    conn: &Connection,
    store: &dyn Store,
    account: AccountId,
    remote_id: &str,
    roles: Roles,
) -> Result<Option<(String, VanishedDraft)>> {
    let Some((flags, folders)) = store.message_state(account, remote_id)? else {
        return Ok(None);
    };
    let is_draft = flags.draft || roles.drafts.is_some_and(|d| folders.contains(&d));
    if !is_draft {
        return Ok(None);
    }
    let mut found = None;
    for tid in store.threads_for_remote(account, &[remote_id.to_owned()])? {
        let msgs = store.thread(tid)?;
        if let Some((meta, _)) = msgs
            .iter()
            .find(|(m, _)| m.account == account && m.remote_id == remote_id)
        {
            found = Some((tid, meta.clone(), msgs));
            break;
        }
    }
    let Some((thread, meta, msgs)) = found else {
        return Ok(None);
    };
    let Some(mid) = meta
        .message_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
    else {
        return Ok(None);
    };
    if has_in_messages(&msgs, account, mid, Some(remote_id), roles) {
        return Ok(None);
    }
    if meta.provider_thread.is_some()
        && has_in_recent_threads(store, account, mid, Some(remote_id), Some(thread), roles)?
    {
        return Ok(None);
    }
    let sender = meta.from.email.trim().to_owned();
    note_at(conn, account, mid, &sender, thread, now_ms())?;
    Ok(Some((
        mid.to_owned(),
        VanishedDraft {
            sender,
            thread: Some(thread),
        },
    )))
}

fn note_at(
    conn: &Connection,
    account: AccountId,
    message_id: &str,
    sender: &str,
    thread: ThreadId,
    at: i64,
) -> Result<()> {
    conn.prepare_cached("DELETE FROM vanished_drafts WHERE at < ?")
        .db()?
        .execute([at.saturating_sub(KEEP_MS)])
        .db()?;
    conn.prepare_cached(
        "INSERT OR REPLACE INTO vanished_drafts (account, message_id, sender, thread, at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .db()?
    .execute(params![account.0, message_id, sender, thread.0, at])
    .db()?;
    Ok(())
}

/// All live vanished-draft Message-IDs of `account`, read once per sync page.
pub(crate) fn for_account(
    conn: &Connection,
    account: AccountId,
) -> Result<HashMap<String, VanishedDraft>> {
    let since = now_ms().saturating_sub(KEEP_MS);
    let mut stmt = conn
        .prepare_cached(
            "SELECT message_id, sender, thread FROM vanished_drafts
             WHERE account = ?1 AND at >= ?2",
        )
        .db()?;
    stmt.query_map(params![account.0, since], |r| {
        let mid: String = r.get(0)?;
        let sender: String = r.get(1)?;
        let thread: i64 = r.get(2)?;
        Ok((
            mid,
            VanishedDraft {
                sender,
                thread: (thread > 0).then_some(ThreadId(thread)),
            },
        ))
    })
    .db()?
    .collect::<rusqlite::Result<_>>()
    .db()
}

/// Forgets `message_ids` in one write when non-draft copies appear outside Trash (for example a
/// draft sent with the same Message-ID), so trashing that sent message later does not mark it as
/// a draft.
pub(crate) fn forget_all(
    conn: &Connection,
    account: AccountId,
    message_ids: &[String],
) -> Result<()> {
    if message_ids.is_empty() {
        return Ok(());
    }
    conn.prepare_cached(
        "DELETE FROM vanished_drafts
         WHERE account = ?1 AND message_id IN (SELECT value FROM json_each(?2))",
    )
    .db()?
    .execute(params![account.0, json(&message_ids)?])
    .db()?;
    Ok(())
}

/// Whether `(account, remote_id)` or its Hyperbox draft mirror key is known in the local draft
/// mirror tables.
pub(crate) fn is_known_mirror(
    conn: &Connection,
    account: AccountId,
    remote_id: &str,
    message_id: Option<&str>,
) -> Result<bool> {
    let by_location: bool = conn
        .prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM draft_locations WHERE account = ?1 AND location = ?2
             )",
        )
        .db()?
        .query_row(params![account.0, remote_id], |r| r.get(0))
        .db()?;
    if by_location {
        return Ok(true);
    }
    let Some(key) = message_id.and_then(DraftMirror::key_in) else {
        return Ok(false);
    };
    conn.prepare_cached(
        "SELECT EXISTS (
             SELECT 1 FROM draft_mirrors WHERE account = ?1 AND key = ?2
         )",
    )
    .db()?
    .query_row(params![account.0, key], |r| r.get(0))
    .db()
}
