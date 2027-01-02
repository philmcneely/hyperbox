//! A large move and a long sync at the same time, with the real clients of Gmail, Outlook, JMAP and
//! IMAP on their fake servers, in real time. `HB_LANE_EMAILS` sets how many emails move, and
//! `HB_LANE_SEEDS` (as `0..100`) which random runs there are.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyperbox_conformance::engine::*;
use hyperbox_conformance::gmail::{FakeMailbox, FakeToken};
use hyperbox_conformance::graph::{FakeGraph, TOKEN as CALENDAR_TOKEN};
use hyperbox_conformance::graph_mail::{self, FakeGraphMail};
use hyperbox_conformance::imap::{FakeImap, PASSWORD};
use hyperbox_conformance::jmap::{self, FakeJmap, SESSION};
use hyperbox_conformance::lanes::{Lane, Watched};
use hyperbox_conformance::mail::{Fake, gmail_folders, inbox};
use hyperbox_conformance::servers::{Mode, closed_port, message, password, settings, source};
use hyperbox_conformance::store::file_store;
use hyperbox_conformance::tls::{Tls, localhost};
use hyperbox_core::contract::calendar::CalendarSource;
use hyperbox_core::contract::model::{
    Account, FlagChanges, FolderId, FolderRole, MessageId, ServiceConfig, ThreadId,
};
use hyperbox_core::contract::query::parse_search;
use hyperbox_core::contract::session::Session;
use hyperbox_core::contract::source::{MailSource, MailSubmission, SyncCursor};
use hyperbox_core::contract::{BoxFuture, Error, Result};
use hyperbox_core::new_folder::Change;
use hyperbox_graph::{Graph, GraphMail, MailboxLimit};
use hyperbox_imap::{ImapLimits, ImapSource, new_cursor, new_ids};
use hyperbox_jmap::{Jmap, SignIn};
use hyperbox_sync::{
    AccountState, DEFAULT_POLL, DEFAULT_UNDO_WINDOW, Engine, Event, FolderChange, FolderPaths,
    IdPair,
};
use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;
use tokio::time::sleep;

#[path = "lanes_wire/last_action.rs"]
mod last_action;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Gmail,
    Outlook,
    Jmap,
    /// The connections that the account may have, and what the server can do.
    Imap(u8, &'static [&'static str]),
}

/// An IMAP server that tells new ids and each change, one that tells new ids, and one that does not.
const FULL: &[&str] = &["UIDPLUS", "MOVE", "CONDSTORE", "QRESYNC", "ENABLE"];
const COPIES: &[&str] = &["UIDPLUS"];
const NO_NEW_IDS: &[&str] = &["MOVE"];
const IMAP_SERVERS: [&[&str]; 3] = [FULL, COPIES, NO_NEW_IDS];

/// The server can delete one email for good. Without that, it refuses, and the app shows the email
/// again.
fn deletes(server: &[&str]) -> bool {
    server.contains(&"UIDPLUS")
}

enum Server {
    Gmail(FakeMailbox),
    Outlook(FakeGraphMail),
    Jmap(FakeJmap),
    Imap(FakeImap, Tls),
}

/// The folder of each email, and if it is read.
type Mail = BTreeMap<String, (String, bool)>;

const INBOX: &str = "Inbox";
const TRAVEL: &str = "Travel";
const TRASH: &str = "Trash";
const DONE: &str = "Done";

impl Server {
    /// Another device reads every email: as many changes as emails for the next sync.
    fn read_all(&self) {
        match self {
            Self::Gmail(gmail) => {
                let mut mailbox = gmail.mailbox();
                let ids: Vec<String> = mailbox.messages.keys().cloned().collect();
                ids.iter()
                    .for_each(|id| mailbox.change(id, &[], &["UNREAD"]));
            }
            Self::Outlook(server) => {
                let ids: Vec<String> = server.state().messages.keys().cloned().collect();
                ids.iter().for_each(|id| server.mark_read(id));
            }
            Self::Jmap(server) => {
                let mut state = server.state();
                let ids = state.emails.iter().map(|e| e["id"].as_str().unwrap());
                let ids: Vec<String> = ids.map(str::to_owned).collect();
                for id in ids {
                    state.update_email(&id, |e| e["keywords"] = json!({ "$seen": true }));
                }
            }
            Self::Imap(server, _) => {
                let mut server = server.lock();
                for path in ["INBOX", TRAVEL] {
                    for uid in server.uids(path) {
                        server.set_flags(path, uid, &["\\Seen"]);
                    }
                }
            }
        }
    }

    /// A new email in the Inbox. Gives its id.
    fn deliver(&self, id: &str) -> String {
        let now = jiff::Timestamp::now().to_string();
        match self {
            Self::Imap(server, _) => {
                let raw = message(&format!("{id}@example.com"), &format!("Mail {id}"));
                let day = jiff::Zoned::now().strftime("%d-%b-%Y 00:00:00 +0000");
                let uid = (server.lock()).append("INBOX", &raw, &day.to_string(), &[]);
                return imap_id("INBOX", 101, uid);
            }
            Self::Gmail(gmail) => gmail.mailbox().add(id, &["INBOX", "UNREAD"]),
            Self::Outlook(server) => {
                server.deliver(graph_mail::INBOX, id, &format!("Mail {id}"), &now);
            }
            Self::Jmap(server) => server.add_email(jmap::email(id, "mb-inbox", &now)),
        }
        id.to_owned()
    }

    fn slow(&self, delay: Duration) {
        match self {
            Self::Gmail(gmail) => gmail.mailbox().delay = delay,
            Self::Outlook(server) => server.state().delay = delay,
            Self::Jmap(server) => server.state().delay = delay,
            Self::Imap(server, _) => server.lock().delay = delay,
        }
    }

    fn mail(&self) -> Mail {
        let name = |id: &str| match id {
            "INBOX" | graph_mail::INBOX | "mb-inbox" => INBOX.to_owned(),
            "Label_1" | graph_mail::PROJECTS | "mb-travel" => TRAVEL.to_owned(),
            other => other.to_owned(),
        };
        match self {
            Self::Gmail(gmail) => {
                let mailbox = gmail.mailbox();
                let mail = mailbox.messages.iter().map(|(id, labels)| {
                    let mut places = labels.iter().filter(|l| *l != "UNREAD");
                    let place = name(places.next().unwrap());
                    assert_eq!(places.next(), None, "{id}: {labels:?}");
                    (id.clone(), (place, !labels.contains("UNREAD")))
                });
                mail.collect()
            }
            Self::Outlook(server) => {
                let state = server.state();
                let mail = state.messages.iter().filter(|(_, m)| !m.deleted);
                mail.map(|(id, m)| (id.clone(), (name(&m.folder), m.json["isRead"] == true)))
                    .collect()
            }
            Self::Jmap(server) => {
                let state = server.state();
                let mail = state.emails.iter().map(|e| {
                    let places = e["mailboxIds"].as_object().unwrap();
                    assert_eq!(places.len(), 1, "{e}");
                    let place = name(places.keys().next().unwrap());
                    let seen = e["keywords"]["$seen"] == true;
                    (e["id"].as_str().unwrap().to_owned(), (place, seen))
                });
                mail.collect()
            }
            Self::Imap(server, _) => {
                let server = server.lock();
                let mail = server.mailboxes.iter().flat_map(|mailbox| {
                    mailbox.messages.iter().map(move |m| {
                        let id = imap_id(&mailbox.path, mailbox.uidvalidity, m.uid);
                        let seen = m.flags.contains("\\Seen");
                        (id, (name(&mailbox.path), seen))
                    })
                });
                mail.collect()
            }
        }
    }

    fn clients(&self, kind: Kind, t: &Setup, limit: &MailboxLimit) -> Clients {
        match self {
            Self::Gmail(gmail) => both(Arc::new(gmail.source())),
            Self::Outlook(server) => {
                let token = FakeToken::new(graph_mail::TOKEN);
                both(Arc::new(
                    GraphMail::routed(token, &server.uri(), limit).unwrap(),
                ))
            }
            Self::Jmap(server) => {
                let sign_in = SignIn::Bearer(FakeToken::new(jmap::TOKEN));
                both(Arc::new(
                    Jmap::routed(sign_in, SESSION, &[], &server.uri()).unwrap(),
                ))
            }
            Self::Imap(server, tls) => {
                let settings = settings((server.address, Mode::Tls), (closed_port(), Mode::Tls));
                let no_limits = ImapLimits {
                    bytes: None,
                    commands: None,
                };
                let source = source(settings, password(PASSWORD), tls);
                let source = Arc::new(source.with_limits(&account(kind).semantics, no_limits));
                let paths = ImapPaths(source.clone());
                t.engine
                    .set_folder_paths(move |_| Some(Arc::new(paths.clone())));
                (source, t.fake.clone())
            }
        }
    }
}

/// As the app gives it to the engine (`hyperbox-backends`).
#[derive(Clone)]
struct ImapPaths(Arc<ImapSource>);

impl FolderPaths for ImapPaths {
    fn moved<'a>(
        &'a self,
        stored: &'a [String],
        folder: &'a str,
        change: Change<'a>,
    ) -> BoxFuture<'a, Result<Vec<IdPair>>> {
        Box::pin(self.0.moved_folders(stored, folder, change))
    }

    fn messages(&self, messages: &[String], folders: &[IdPair]) -> Vec<IdPair> {
        new_ids(messages.iter().map(String::as_str), folders)
    }

    fn cursor(&self, cursor: SyncCursor, folders: &[IdPair]) -> SyncCursor {
        new_cursor(&cursor, folders).unwrap_or(cursor)
    }

    fn saved<'a>(&'a self, folders: &'a [IdPair]) -> BoxFuture<'a, ()> {
        Box::pin(self.0.rename_known(folders))
    }
}

type Clients = (Arc<dyn MailSource>, Arc<dyn MailSubmission>);

fn imap_id(path: &str, uidvalidity: u32, uid: u32) -> String {
    format!("{path}/{uidvalidity}:{uid}")
}

struct World {
    t: Setup,
    kind: Kind,
    server: Server,
    asked: Arc<Watched>,
    files: TempDir,
}

fn account(kind: Kind) -> Account {
    match kind {
        Kind::Gmail => gmail_account(),
        Kind::Outlook => outlook_account(),
        Kind::Jmap => fastmail_account(),
        Kind::Imap(connections, _) => {
            let mut account = imap_account();
            account.semantics.max_connections = connections;
            account
        }
    }
}

/// `emails` unread emails in the Inbox, at the server and here.
async fn synced(kind: Kind, emails: usize) -> World {
    synced_with(kind, emails, &MailboxLimit::new(), None).await
}

async fn synced_with(
    kind: Kind,
    emails: usize,
    limit: &MailboxLimit,
    calendar: Option<Arc<dyn CalendarSource>>,
) -> World {
    let server = match kind {
        Kind::Gmail => Server::Gmail(FakeMailbox::start()),
        Kind::Outlook => Server::Outlook(FakeGraphMail::start().await),
        Kind::Jmap => Server::Jmap(FakeJmap::start().await),
        Kind::Imap(_, capabilities) => {
            let tls = localhost();
            let server = FakeImap::start(Mode::Tls, &tls, capabilities).await;
            {
                let mut server = server.lock();
                server.add_mailbox("INBOX", &[], 101);
                server.add_mailbox(TRAVEL, &[], 102);
                server.add_mailbox(TRASH, &["\\Trash"], 103);
            }
            Server::Imap(server, tls)
        }
    };
    if let Server::Gmail(gmail) = &server {
        gmail.mailbox().labels.insert("Label_1".into());
    }
    for n in 1..=emails {
        server.deliver(&format!("m{n}"));
    }
    let fake = Fake::new(gmail_folders());
    let files = tempfile::tempdir().unwrap();
    let mut account = account(kind);
    if calendar.is_some() {
        account.calendar = Some(ServiceConfig::new(
            hyperbox_core::contract::model::CalendarBackend::Graph,
            account.mail.credential.clone(),
        ));
    }
    let mut t = setup_on(account, fake.clone(), file_store(&files)).await;
    if let Server::Gmail(gmail) = &server {
        // A first sync from Gmail waits for its quota: 20 units for each Message.
        let cursor = format!("history:{}", gmail.mailbox().history_id());
        let all = (1..=emails as u32).map(inbox).collect();
        fake.page(all, &cursor, false);
        t.start();
        until("the first sync", async || stored(&t).await.len() == emails).await;
        t.engine.shutdown().await;
        let queue = t.dir.path().join("queue.sqlite3");
        t.engine = Engine::open(file_store(&files), queue, DEFAULT_UNDO_WINDOW)
            .await
            .unwrap();
    }
    let (source, submit) = server.clients(kind, &t, limit);
    let asked = Watched::new(source);
    let session = Session {
        mail: asked.clone(),
        submit,
        calendar,
    };
    t.engine.start(t.account, session, DEFAULT_POLL).unwrap();
    until("the first sync of the client", async || {
        is_idle(&t) && stored(&t).await.len() == emails
    })
    .await;
    World {
        t,
        kind,
        server,
        asked,
        files,
    }
}

fn both<S: MailSource + MailSubmission + 'static>(source: Arc<S>) -> Clients {
    (source.clone(), source)
}

fn is_idle(t: &Setup) -> bool {
    t.engine.account_state(t.account) == Some(AccountState::Idle)
}

async fn until(what: &str, ready: impl AsyncFn() -> bool) -> Duration {
    let started = Instant::now();
    while !ready().await {
        assert!(started.elapsed() < Duration::from_secs(120), "no {what}");
        sleep(Duration::from_millis(25)).await;
    }
    started.elapsed()
}

/// An email as the app has it.
struct Here {
    remote_id: String,
    /// Its `Message-ID`.
    name: String,
    message: MessageId,
    thread: ThreadId,
    /// A stop of the app in the middle of a COPY gives it two for a time.
    place: String,
    seen: bool,
}

async fn emails_here(t: &Setup) -> Vec<Here> {
    let account = t.account;
    let read = move |s: &dyn hyperbox_core::contract::store::Store| {
        let folders = s.folders(account)?;
        let mut mail = Vec::new();
        let ids = s.remote_ids(account)?;
        for thread in s.threads_for_remote(account, &ids)? {
            for (m, _) in s.thread(thread)? {
                let place = |id: &FolderId| {
                    let place = folders.iter().find(|f| f.id == *id).unwrap();
                    match (place.role, place.name.as_str()) {
                        (Some(FolderRole::Inbox), _) => INBOX,
                        (Some(FolderRole::Trash), _) => TRASH,
                        (None, "Travel" | "Projects" | "Label_1") => TRAVEL,
                        (None, DONE) => DONE,
                        other => panic!("{other:?}"),
                    }
                };
                let places: Vec<&str> = m.folders.iter().map(place).collect();
                mail.push(Here {
                    remote_id: m.remote_id.clone(),
                    name: m.message_id.clone().unwrap_or_default(),
                    message: m.id,
                    thread,
                    place: places.join(", "),
                    seen: m.flags.seen,
                });
            }
        }
        Ok(mail)
    };
    t.engine.read(read).await.unwrap()
}

async fn stored(t: &Setup) -> Mail {
    let mut mail = Mail::new();
    for m in emails_here(t).await {
        let old = mail.insert(m.remote_id.clone(), (m.place, m.seen));
        assert_eq!(old, None, "{} two times", m.remote_id);
    }
    mail
}

async fn folder(t: &Setup, name: &str) -> FolderId {
    let account = t.account;
    let folders = t.engine.read(move |s| s.folders(account)).await.unwrap();
    let is = |f: &&hyperbox_core::contract::model::Folder| match name {
        INBOX => f.role == Some(FolderRole::Inbox),
        TRASH => f.role == Some(FolderRole::Trash),
        DONE => f.name == DONE,
        _ => matches!(f.name.as_str(), TRAVEL | "Projects" | "Label_1"),
    };
    folders.iter().find(is).unwrap().id
}

impl World {
    async fn move_all(&self) {
        let to = folder(&self.t, TRAVEL).await;
        self.change_all(INBOX, FolderChange::Move(to)).await;
    }

    async fn change_all(&self, place: &str, change: FolderChange) {
        let from = folder(&self.t, place).await;
        let engine = &self.t.engine;
        let changed = engine.change_folder(self.t.account, from, false, change);
        changed.await.unwrap();
    }

    /// The app closes in the middle of its work and starts again.
    async fn restart(&mut self) {
        self.t.engine.shutdown().await;
        let queue = self.t.dir.path().join("queue.sqlite3");
        let store = file_store(&self.files);
        self.t.engine = Engine::open(store, queue, DEFAULT_UNDO_WINDOW)
            .await
            .unwrap();
        let limit = MailboxLimit::new();
        let (source, submit) = self.server.clients(self.kind, &self.t, &limit);
        self.asked = Watched::new(source);
        let session = Session {
            mail: self.asked.clone(),
            submit,
            calendar: None,
        };
        let engine = &self.t.engine;
        engine.start(self.t.account, session, DEFAULT_POLL).unwrap();
    }

    fn waiting(&self) -> i64 {
        Connection::open(self.t.dir.path().join("queue.sqlite3"))
            .unwrap()
            .query_row("SELECT count(*) FROM actions", [], |r| r.get(0))
            .unwrap()
    }

    async fn settle(&self) {
        until("end of the changes", async || self.waiting() == 0).await;
        self.t.engine.wake(self.t.account);
        let started = Instant::now();
        loop {
            let (here, there) = (stored(&self.t).await, self.server.mail());
            if is_idle(&self.t) && here == there {
                return;
            }
            // The sync reads the headers of moved mail again, 50 in a page.
            let limit = Duration::from_secs(120 + there.len() as u64 / 50);
            if started.elapsed() > limit {
                let state = self.t.engine.account_state(self.t.account);
                let only = |one: &Mail, other: &Mail| {
                    let differs = one.iter().filter(|(id, m)| other.get(*id) != Some(*m));
                    format!("{:?}", differs.collect::<Vec<_>>())
                };
                panic!(
                    "{:?}, {state:?}: only here {}, only at the server {}",
                    self.kind,
                    only(&here, &there),
                    only(&there, &here)
                );
            }
            sleep(Duration::from_millis(25)).await;
        }
    }
}

fn emails(here: usize) -> usize {
    let asked = std::env::var("HB_LANE_EMAILS").ok();
    asked.map_or(here, |n| n.parse().unwrap())
}

/// Another device read every email, and the person moves them all. The sync reads page after page
/// while the moves go out.
async fn a_move_and_a_sync_run_together(kind: Kind, emails: usize) {
    let world = synced(kind, emails).await;
    let server = &world.server;
    server.slow(Duration::from_millis(80));
    if let Server::Gmail(gmail) = server {
        gmail.mailbox().history_page = Some(emails / 100);
    }
    world.move_all().await;
    server.read_all();
    world.t.engine.wake(world.t.account);
    world.settle().await;
    let mail = server.mail();
    assert_eq!(mail.len(), emails);
    let moved = mail.values().all(|(place, read)| place == TRAVEL && *read);
    assert!(moved, "{mail:?}");
    let (asked, together) = (&world.asked, world.asked.together());
    let pages = asked
        .spans()
        .iter()
        .filter(|s| s.lane == Lane::Read)
        .count();
    println!("{kind:?}: {emails} moves, {pages} reads, both lanes at the server for {together:?}");
    assert!(together > Duration::from_millis(300), "{together:?}");
    assert_eq!((asked.most(Lane::Read), asked.most(Lane::Change)), (1, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gmail_move_and_a_sync_run_together() {
    a_move_and_a_sync_run_together(Kind::Gmail, emails(2000)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_outlook_move_and_a_sync_run_together() {
    a_move_and_a_sync_run_together(Kind::Outlook, emails(60)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_jmap_move_and_a_sync_run_together() {
    a_move_and_a_sync_run_together(Kind::Jmap, emails(400)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_imap_move_and_a_sync_run_together() {
    for server in IMAP_SERVERS {
        a_move_and_a_sync_run_together(Kind::Imap(4, server), emails(1000)).await;
    }
}

/// New mail, a folder that the person opens and its next page do not wait for the end of a large
/// move.
async fn reads_do_not_wait_for_a_move(kind: Kind, emails: usize) {
    let world = synced(kind, emails).await;
    let (t, server) = (&world.t, &world.server);
    server.slow(Duration::from_millis(80));
    if let Server::Imap(server, _) = server {
        // Else the last group is at the server before the reads end.
        server.lock().move_delay = Duration::from_millis(700);
    }
    world.move_all().await;
    until("first moved email", async || {
        world.waiting() < emails as i64 - 1
    })
    .await;
    // A group of changes ends before the answer of an IMAP server is saved, and not more.
    let imap = matches!(kind, Kind::Imap(..));
    let inbox = match kind {
        Kind::Imap(..) => "INBOX",
        Kind::Gmail => "INBOX",
        Kind::Outlook => graph_mail::INBOX,
        Kind::Jmap => "mb-inbox",
    };
    t.engine.select_folder(t.account, Some(inbox.into()));
    let started = Instant::now();
    let page = async |from| {
        let started = Instant::now();
        let next = t.engine.folder_page(t.account, inbox.into(), from).await;
        (next.unwrap(), started.elapsed())
    };
    let (next, opened) = page(None).await;
    let older = match next {
        Some(next) => Some(page(Some(next)).await.1),
        None => None,
    };
    let new = server.deliver("new");
    let delivered = Instant::now();
    t.engine.wake(t.account);
    until("new email", async || stored(t).await.contains_key(&new)).await;
    let came = delivered.elapsed();
    let (left, asked) = (world.waiting(), started.elapsed());
    let found = if imap {
        let started = Instant::now();
        let query = parse_search("example").unwrap();
        let found = t.engine.search_remote(t.account, &query, 50).await;
        assert_eq!(found.unwrap().0.len(), 50);
        Some(started.elapsed())
    } else {
        None
    };
    server.slow(Duration::ZERO);
    if let Server::Imap(server, _) = server {
        server.lock().move_delay = Duration::ZERO;
    }
    world.settle().await;
    println!(
        "{kind:?}: {emails} moves: the folder opened in {opened:?}, its next page came in \
         {older:?}, the new email in {came:?}, the search in {found:?}; {left} left after \
         {asked:?}"
    );
    assert!(left > 0, "the move ended first");
}

#[tokio::test(flavor = "multi_thread")]
async fn gmail_reads_do_not_wait_for_a_move() {
    reads_do_not_wait_for_a_move(Kind::Gmail, emails(2000)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn outlook_reads_do_not_wait_for_a_move() {
    reads_do_not_wait_for_a_move(Kind::Outlook, emails(60)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn jmap_reads_do_not_wait_for_a_move() {
    reads_do_not_wait_for_a_move(Kind::Jmap, emails(1500)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn imap_reads_do_not_wait_for_a_move() {
    for server in IMAP_SERVERS {
        reads_do_not_wait_for_a_move(Kind::Imap(4, server), emails(500)).await;
    }
}

/// A large folder moves to another one, and new emails come to the Inbox: one second after the
/// start, then four seconds after the one before came. The server watches the Inbox and the large
/// folder, which is open. The numbers are for a person; `sync.rs` has the test of the rule.
async fn new_mail_comes_at_any_moment_of_a_move(emails: usize) {
    const INBOX_TOO: &[&str] = &["UIDPLUS", "MOVE", "CONDSTORE", "QRESYNC", "ENABLE", "IDLE"];
    let world = synced(Kind::Imap(8, INBOX_TOO), 50).await;
    let Server::Imap(server, _) = &world.server else {
        unreachable!()
    };
    {
        let mut server = server.lock();
        server.add_mailbox(DONE, &[], 104);
        let day = jiff::Zoned::now().strftime("%d-%b-%Y 00:00:00 +0000");
        for n in 0..emails {
            let raw = message(&format!("t{n}@example.com"), &format!("Mail t{n}"));
            server.append(TRAVEL, &raw, &day.to_string(), &[]);
        }
    }
    world.t.engine.wake(world.t.account);
    until("the large folder", async || {
        is_idle(&world.t) && stored(&world.t).await.len() == emails + 50
    })
    .await;
    // There and back, with one engine: the second move has the ids and the work of the first.
    for (round, (from, to)) in [(TRAVEL, DONE), (DONE, TRAVEL), (TRAVEL, DONE)]
        .into_iter()
        .enumerate()
    {
        // The person looks at the folder, so the server tells each change there too.
        let engine = &world.t.engine;
        engine.select_folder(world.t.account, Some(from.into()));
        let page = engine.folder_page(world.t.account, from.into(), None);
        let mut next = page.await.unwrap();
        sleep(Duration::from_secs(3)).await;
        world.server.slow(Duration::from_millis(80));
        let to = folder(&world.t, to).await;
        world.change_all(from, FolderChange::Move(to)).await;
        let started = Instant::now();
        let moves = async {
            until("end of the move", async || world.waiting() == 0).await;
            started.elapsed()
        };
        let arrivals = async {
            let mut came = Vec::new();
            sleep(Duration::from_secs(1)).await;
            while came.is_empty() || world.waiting() > 0 {
                let n = came.len();
                let new = world.server.deliver(&format!("new{round}-{n}"));
                let here = new.clone();
                let account = world.t.account;
                let is_here = async || {
                    let id = here.clone();
                    let ids = (world.t.engine).read(move |s| s.existing_remote_ids(account, &[id]));
                    !ids.await.unwrap().is_empty()
                };
                came.push((until("new email", is_here).await, world.waiting()));
                sleep(Duration::from_secs(4)).await;
            }
            came
        };
        // The list loses its emails, so the app asks for the next page again and again.
        let list = async {
            while let Some(at) = next.take() {
                let page = engine.folder_page(world.t.account, from.into(), Some(at));
                next = page.await.unwrap();
                sleep(Duration::from_millis(20)).await;
            }
            std::future::pending::<()>().await;
        };
        let (moved, came) = tokio::select! {
            both = async { tokio::join!(moves, arrivals) } => both,
            () = list => unreachable!(),
        };
        println!(
            "{from}: {emails} moves in {moved:?}; the new emails and the moves left: {came:?}"
        );
        world.server.slow(Duration::ZERO);
        world.settle().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn imap_new_mail_comes_at_any_moment_of_a_move() {
    new_mail_comes_at_any_moment_of_a_move(emails(500)).await;
}

/// The states that say that something does not work.
fn failures(t: &mut Setup) -> Vec<AccountState> {
    let failed = |event| match event {
        Event::Account { state, .. } => {
            Some(state).filter(|state| !matches!(state, AccountState::Idle | AccountState::Syncing))
        }
        _ => None,
    };
    t.events().into_iter().filter_map(failed).collect()
}

/// An IMAP server that takes 1 or 3 connections of the account, and one that takes fewer than its
/// provider says: the changes and the reads take turns, and the person sees no error.
#[tokio::test(flavor = "multi_thread")]
async fn an_imap_server_with_few_connections_gets_every_change() {
    for (connections, most) in [(1, None), (3, None), (4, Some(1)), (4, Some(2))] {
        let mut world = synced(Kind::Imap(connections, FULL), 300).await;
        world.t.events();
        let Server::Imap(server, _) = &world.server else {
            unreachable!()
        };
        {
            let mut server = server.lock();
            server.most_signed_in = most;
            server.most_open = server.open;
            // Every connection ends, and the server takes fewer of them from now on.
            if most.is_some() {
                server.fail_next("UID MOVE", "* BYE restart");
            }
        }
        world.server.slow(Duration::from_millis(20));
        world.move_all().await;
        world.server.read_all();
        world.t.engine.wake(world.t.account);
        world.settle().await;
        let mail = world.server.mail();
        assert_eq!(mail.len(), 300);
        let moved = mail.values().all(|(place, read)| place == TRAVEL && *read);
        assert!(moved, "{connections} {most:?}: {mail:?}");
        if most.is_none() {
            assert_eq!(world.asked.together(), Duration::ZERO, "{connections}");
            let Server::Imap(server, _) = &world.server else {
                unreachable!()
            };
            assert!(server.lock().most_open <= connections.into());
        }
        let refused = failures(&mut world.t)
            .into_iter()
            .find(|state| !matches!(state, AccountState::Offline(_)));
        assert_eq!(refused, None, "{connections} {most:?}");
    }
}

/// The connection of the changes ends before the answer to a move, and a sync sees the moved emails
/// before the next try. The mark that waits for the move reaches the email where it is now.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_move_keeps_the_next_change() {
    for capabilities in IMAP_SERVERS {
        let world = synced(Kind::Imap(4, capabilities), 20).await;
        let Server::Imap(server, _) = &world.server else {
            unreachable!()
        };
        let takes = match capabilities.contains(&"MOVE") {
            true => "UID MOVE",
            false => "UID EXPUNGE",
        };
        server.lock().cut_next(takes, 1);
        world.server.slow(Duration::from_millis(20));
        let messages = emails_here(&world.t).await;
        world.move_all().await;
        let read = FlagChanges {
            seen: Some(true),
            ..FlagChanges::default()
        };
        for m in &messages[..5] {
            world.t.engine.set_flags(m.message, read).await.unwrap();
        }
        world.settle().await;
        assert!(server.lock().cuts.is_empty(), "{capabilities:?}");
        let mail = world.server.mail();
        assert_eq!(mail.len(), 20, "{capabilities:?}");
        assert!(mail.values().all(|(place, _)| place == TRAVEL));
        let marked = mail.values().filter(|(_, read)| *read).count();
        assert_eq!(marked, 5, "{capabilities:?}: {mail:?}");
    }
}

/// How far an email is in the work of the person: unread, read, moved, in the trash. It never goes
/// back.
fn step_of(mail: &Here) -> u8 {
    match (mail.place.as_str(), mail.seen) {
        (INBOX, false) => 0,
        (INBOX, true) => 1,
        (TRAVEL, _) => 2,
        _ => 3,
    }
}

/// Pages of a sync without a pause come before, during and after each group of a mark, a move, a
/// trash and a delete. No page shows an email two times, without one, or as it was before.
#[tokio::test(flavor = "multi_thread")]
async fn no_imap_page_takes_a_change_back() {
    const EMAILS: usize = 250;
    for server in IMAP_SERVERS {
        let world = synced(Kind::Imap(4, server), EMAILS).await;
        world.server.slow(Duration::from_millis(4));
        let travel = folder(&world.t, TRAVEL).await;
        let mut steps: HashMap<String, u8> = HashMap::new();
        let mut look = async |gone: bool| {
            let mut now: HashMap<String, u8> = HashMap::new();
            for mail in emails_here(&world.t).await {
                let one = [INBOX, TRAVEL, TRASH].contains(&mail.place.as_str());
                assert!(one, "{server:?}: {} in {}", mail.name, mail.place);
                let step = step_of(&mail);
                let twice = now.insert(mail.name.clone(), step);
                assert_eq!(twice, None, "{server:?}: {} two times", mail.name);
            }
            for (name, old) in &steps {
                match now.get(name) {
                    Some(step) => {
                        assert!(step >= old, "{server:?}: {name} went from {old} to {step}")
                    }
                    None => assert!(gone, "{server:?}: {name} is gone"),
                }
            }
            let back = now.keys().find(|name| !steps.contains_key(*name));
            assert!(
                (!gone && steps.is_empty()) || back.is_none(),
                "{server:?}: {back:?} came back"
            );
            assert!(gone || now.len() == EMAILS);
            steps = now;
        };
        for (place, change) in [
            (INBOX, FolderChange::Read),
            (INBOX, FolderChange::Move(travel)),
            (TRAVEL, FolderChange::Trash),
            (TRASH, FolderChange::DeleteForever),
        ] {
            if change == FolderChange::DeleteForever && !deletes(server) {
                continue;
            }
            world.change_all(place, change).await;
            let gone = change == FolderChange::DeleteForever;
            while world.waiting() > 0 || !is_idle(&world.t) {
                world.t.engine.wake(world.t.account);
                look(gone).await;
                sleep(Duration::from_millis(3)).await;
            }
            // A Message without a known new id is found by the next sync.
            world.settle().await;
            look(gone).await;
        }
        assert_eq!(world.server.mail().is_empty(), deletes(server));
        assert!(world.asked.together() > Duration::ZERO);
    }
}

fn seeds(here: std::ops::Range<u64>) -> std::ops::Range<u64> {
    let Ok(asked) = std::env::var("HB_LANE_SEEDS") else {
        return here;
    };
    let (from, to) = asked.split_once("..").unwrap();
    from.parse().unwrap()..to.parse().unwrap()
}

/// A sync can take an email away just before the person changes it.
fn there<T>(changed: Result<T>) {
    if let Err(error) = changed {
        assert!(matches!(error, Error::NotFound(_)), "{error}");
    }
}

/// Another device reads an email.
fn another_device(server: &FakeImap, random: &mut fastrand::Rng) {
    let mut server = server.lock();
    let path = ["INBOX", TRAVEL][random.usize(0..2)];
    let uids = server.uids(path);
    if let Some(&uid) = random.choice(&uids) {
        let mut flags = server.flags_of(path, uid);
        flags.push("\\Seen".into());
        let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
        server.set_flags(path, uid, &flags);
    }
}

/// Another device removes what is marked as deleted. A restart between the mark and the `EXPUNGE` of
/// a move leaves such a copy, and the app does not show it.
fn expunge_marked(server: &Server) {
    let Server::Imap(server, _) = server else {
        return;
    };
    let mut server = server.lock();
    let paths: Vec<String> = server.mailboxes.iter().map(|m| m.path.clone()).collect();
    for path in paths {
        for uid in server.uids(&path) {
            let flags = server.flags_of(&path, uid);
            if flags.iter().any(|f| f == "\\Deleted") {
                server.expunge(&path, uid);
            }
        }
    }
}

/// Random work of the person and of another device, opened folders, new mail and a stop of the app,
/// during a sync that never stops. In the end the app has what the server has, and each email one
/// time.
#[tokio::test(flavor = "multi_thread")]
async fn after_random_work_the_app_has_the_mail_of_the_imap_server() {
    for seed in seeds(0..12) {
        println!("seed {seed}");
        let mut random = fastrand::Rng::with_seed(seed);
        let server = IMAP_SERVERS[seed as usize % 3];
        let connections = if seed % 4 == 3 { 3 } else { 4 };
        let kind = Kind::Imap(connections, server);
        let mut world = synced(kind, 40).await;
        world.server.slow(Duration::from_millis(random.u64(1..6)));
        let (mut came, mut deleted) = (40, 0);
        for step in 0..120 {
            let mail = emails_here(&world.t).await;
            let one = random.choice(&mail);
            let engine = &world.t.engine;
            match (random.u32(0..11), one) {
                (0..=2, Some(one)) => {
                    let to = if one.place == TRAVEL { INBOX } else { TRAVEL };
                    let to = folder(&world.t, to).await;
                    there(engine.move_thread(one.thread, to, None).await);
                }
                (3 | 4, Some(one)) => {
                    let read = FlagChanges {
                        seen: Some(true),
                        ..FlagChanges::default()
                    };
                    there(engine.set_flags(one.message, read).await);
                }
                (5, Some(one)) => there(engine.trash(one.thread).await),
                (6, _) => {
                    let trash = mail.iter().find(|m| m.place == TRASH);
                    let ids = trash.map(|m| m.message).into_iter().collect();
                    let asked = engine.delete_forever(ids).await.unwrap();
                    if deletes(server) {
                        deleted += asked;
                    }
                }
                (7, _) => {
                    let Server::Imap(server, _) = &world.server else {
                        unreachable!()
                    };
                    another_device(server, &mut random);
                }
                (8, _) => {
                    world.server.deliver(&format!("new{step}"));
                    came += 1;
                }
                (9, _) => {
                    // The server's list names a moved email by its new id. While the app does not
                    // know that id, it takes the email for another one, with one lane too. The
                    // restart can cut off the answer that has the id.
                    if !server.contains(&"UIDPLUS") || step > 60 {
                        until("end of the changes", async || world.waiting() == 0).await;
                    }
                    world.move_all().await;
                }
                (10, _) => {
                    let place = *random.choice(["INBOX", TRAVEL].iter()).unwrap();
                    let page = engine.folder_page(world.t.account, place.into(), None);
                    page.await.unwrap();
                }
                _ => {}
            }
            if step == 60 {
                world.restart().await;
            }
            world.t.engine.wake(world.t.account);
            sleep(Duration::from_millis(random.u64(0..25))).await;
        }
        until("end of the changes", async || world.waiting() == 0).await;
        expunge_marked(&world.server);
        world.settle().await;
        let mut names: Vec<_> = emails_here(&world.t).await;
        names.sort_by(|a, b| a.name.cmp(&b.name));
        let twice = names.windows(2).find(|two| two[0].name == two[1].name);
        let twice = twice.map(|two| (&two[0].name, &two[0].remote_id, &two[1].remote_id));
        assert!(twice.is_none(), "seed {seed}: {twice:?}");
        // A move without a known new id, a trash and a delete of the same email: the email can come
        // back, with one lane too. No other email is missing.
        let left = came - deleted..=came;
        assert!(left.contains(&names.len()), "seed {seed}: {}", names.len());
    }
}

/// Outlook takes four requests of a mailbox at once, of the mail and the calendar together.
#[tokio::test(flavor = "multi_thread")]
async fn both_lanes_and_the_calendar_keep_to_four_requests() {
    let limit = MailboxLimit::new();
    let calendar = FakeGraph::start().await;
    let token = FakeToken::new(CALENDAR_TOKEN);
    let source = Arc::new(Graph::routed_with(token, &calendar.uri(), &limit).unwrap());
    let world = synced_with(Kind::Outlook, 60, &limit, Some(source)).await;
    let delay = Duration::from_millis(150);
    world.server.slow(delay);
    calendar.state().delay = delay;
    calendar.take_seen();
    let Server::Outlook(mail) = &world.server else {
        unreachable!()
    };
    mail.take_seen();
    world.move_all().await;
    world.server.read_all();
    while world.waiting() > 0 {
        world.t.engine.wake(world.t.account);
        world.t.engine.sync_calendar(world.t.account);
        sleep(Duration::from_millis(200)).await;
    }
    let calendar: Vec<Instant> = calendar.state().seen.iter().map(|s| s.arrived).collect();
    assert!(calendar.len() > 3, "the calendar asked {}", calendar.len());
    assert!(world.asked.together() > Duration::ZERO);
    // A busy computer does not always send the fourth one.
    let peak = mail.peak_in_flight(&calendar);
    assert!((2..=4).contains(&peak), "{peak} at once");
}

/// Microsoft is busy: what the one lane hears holds the other one and the calendar too.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_mailbox_holds_both_lanes() {
    let world = synced(Kind::Outlook, 50).await;
    let Server::Outlook(mail) = &world.server else {
        unreachable!()
    };
    world.server.slow(Duration::from_millis(100));
    world.move_all().await;
    world.server.read_all();
    for _ in 0..3 {
        world.t.engine.wake(world.t.account);
        sleep(Duration::from_millis(700)).await;
        mail.take_seen();
        mail.fault(429, Some("2"), Some("TooManyRequests"));
        until("refused request", async || mail.state().faults.is_empty()).await;
        let refused = Instant::now();
        sleep(Duration::from_millis(1800)).await;
        let seen = mail.take_seen();
        // A request that was on its way when the answer came is not stopped.
        let on_its_way = refused + Duration::from_millis(150);
        let late: Vec<_> = seen.iter().filter(|s| s.arrived > on_its_way).collect();
        assert!(late.is_empty(), "{late:?}");
    }
    world.settle().await;
}
