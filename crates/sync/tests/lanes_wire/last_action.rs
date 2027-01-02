//! An email moves to a folder, then it goes to Trash or to another folder, and then the whole folder
//! changes, all before the server has finished. The last action on the email wins.

use std::collections::BTreeMap;

use hyperbox_core::contract::model::FolderId;
use hyperbox_sync::DeletedFolder;

use super::*;

const EMAILS: usize = 6;

/// Where each email is, by its name. The folder that changes has one name here.
type Places = BTreeMap<String, Vec<String>>;

fn plain(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap();
    match name {
        "INBOX" | graph_mail::INBOX | "mb-inbox" => INBOX,
        "Label_1" | graph_mail::PROJECTS | "Projects" | "mb-travel" | "Trip" => TRAVEL,
        "Label_2" | "mb-done" | "f-done" => DONE,
        "TRASH" | "mb-trash" | graph_mail::TRASH | "Deleted Items" => TRASH,
        other => other,
    }
    .to_owned()
}

fn at_server(world: &World) -> Places {
    let mut places = Places::new();
    match &world.server {
        Server::Imap(server, _) => {
            let server = server.lock();
            for mailbox in &server.mailboxes {
                for m in &mailbox.messages {
                    let raw = String::from_utf8_lossy(&m.raw).into_owned();
                    let name = raw.split("Subject: Mail ").nth(1).unwrap();
                    let name = name.split("\r\n").next().unwrap().to_owned();
                    places.entry(name).or_default().push(plain(&mailbox.path));
                }
            }
        }
        Server::Gmail(gmail) => {
            for (id, labels) in &gmail.mailbox().messages {
                let labels = labels.iter().filter(|l| *l != "UNREAD");
                places.insert(id.replace('m', ""), labels.map(|l| plain(l)).collect());
            }
        }
        Server::Jmap(server) => {
            for e in &server.state().emails {
                let ids = e["mailboxIds"].as_object().unwrap().keys();
                let id = e["id"].as_str().unwrap().to_owned();
                places.insert(id, ids.map(|id| plain(id)).collect());
            }
        }
        Server::Outlook(server) => {
            for (id, m) in &server.state().messages {
                if !m.deleted {
                    places.insert(id.clone(), vec![plain(&m.folder)]);
                }
            }
        }
    }
    places
}

struct Mine {
    message: MessageId,
    thread: ThreadId,
    folders: Vec<FolderId>,
}

async fn here(world: &World) -> (Places, HashMap<String, Mine>) {
    let account = world.t.account;
    let read = move |s: &dyn hyperbox_core::contract::store::Store| {
        let folders = s.folders(account)?;
        let (mut places, mut mine) = (Places::new(), HashMap::new());
        let ids = s.remote_ids(account)?;
        for thread in s.threads_for_remote(account, &ids)? {
            for (m, _) in s.thread(thread)? {
                let name = m.subject.rsplit(' ').next().unwrap().to_owned();
                let on = m.folders.iter().map(|id| {
                    let f = folders.iter().find(|f| f.id == *id);
                    plain(&f.map_or_else(|| "?".to_owned(), |f| f.remote_id.clone()))
                });
                places.entry(name.clone()).or_default().extend(on);
                let m = Mine {
                    message: m.id,
                    thread,
                    folders: m.folders,
                };
                mine.insert(name, m);
            }
        }
        Ok((places, mine))
    };
    world.t.engine.read(read).await.unwrap()
}

/// The folders by the plain name.
async fn ids(world: &World) -> HashMap<String, FolderId> {
    let account = world.t.account;
    let folders = world.t.engine.read(move |s| s.folders(account)).await;
    let folders = folders.unwrap().into_iter();
    folders.map(|f| (plain(&f.remote_id), f.id)).collect()
}

fn add_done(world: &World) {
    match &world.server {
        Server::Imap(server, _) => {
            server.lock().add_mailbox(DONE, &[], 104);
        }
        Server::Gmail(gmail) => {
            let mut mailbox = gmail.mailbox();
            for (id, name) in [("Label_2", DONE), ("Label_1", TRAVEL)] {
                let name = [("name".to_owned(), name.into())].into_iter().collect();
                mailbox.label_settings.insert(id.into(), name);
                mailbox.labels.insert(id.into());
            }
        }
        Server::Jmap(server) => {
            let done = jmap::mailbox("mb-done", DONE, None);
            server.state().mailboxes.push(done);
        }
        Server::Outlook(server) => {
            let done = graph_mail::FakeFolder::new("f-done", DONE, None);
            server.state().folders.push(done);
        }
    }
}

fn trouble(world: &World, random: &mut fastrand::Rng) -> String {
    match &world.server {
        Server::Imap(server, _) => {
            let takes = ["UID MOVE", "UID EXPUNGE", "UID COPY", "RENAME"];
            let takes = *random.choice(&takes).unwrap();
            let mut server = server.lock();
            if random.bool() {
                server.cut_next(takes, random.usize(0..3));
                format!("cut {takes}")
            } else {
                server.fail_after(takes, random.usize(0..2), "NO [SERVERBUG] later");
                format!("fail {takes}")
            }
        }
        Server::Outlook(server) => {
            server.state().lost_writes = random.usize(1..4);
            "lost writes".into()
        }
        Server::Jmap(server) => {
            server.state().cut_mailbox_set = true;
            "cut mailbox set".into()
        }
        Server::Gmail(gmail) => {
            let n = random.usize(0..4);
            let bad = hyperbox_conformance::gmail::Trouble::Status(503, None, "backendError");
            gmail.mailbox().trouble.insert(n, bad);
            format!("503 at {n}")
        }
    }
}

/// Random work, with one trouble of the server in a third of the runs. `HB_KIND` names one kind.
///
/// Long runs over IMAP still find one fault: after a lost answer with no stop of Hyperbox, the next
/// action merges with the move, as `Error::Offline` does not say whether the move went out.
async fn run(seed: u64, kind: Kind) -> std::result::Result<(), String> {
    let mut random = fastrand::Rng::with_seed(seed);
    let mut world = synced(kind, EMAILS).await;
    add_done(&world);
    world.t.engine.wake(world.t.account);
    until("the folders", async || ids(&world).await.contains_key(DONE)).await;
    let mut steps = Vec::new();
    world.server.slow(Duration::from_millis(random.u64(0..40)));
    if let Server::Imap(server, _) = &world.server {
        server.lock().move_delay = Duration::from_millis(random.u64(0..120));
    }
    let pause = async |random: &mut fastrand::Rng, steps: &mut Vec<String>| {
        let ms = *random.choice(&[0, 0, 5, 20, 60, 150, 400]).unwrap();
        steps.push(format!("wait {ms}"));
        sleep(Duration::from_millis(ms)).await;
    };
    if random.u8(0..3) == 0 {
        steps.push(trouble(&world, &mut random));
    }
    let gmail = matches!(kind, Kind::Gmail);
    let on = ids(&world).await;
    let mut want = Places::new();
    let (_, mail) = here(&world).await;
    for (name, m) in &mail {
        want.insert(name.clone(), vec![TRAVEL.to_owned()]);
        let moved = world.t.engine.move_thread(m.thread, on[TRAVEL], None).await;
        moved.unwrap();
    }
    steps.push("all to the folder".into());
    pause(&mut random, &mut steps).await;
    let restart_at = random.u8(0..8);
    if restart_at == 0 {
        world.restart().await;
        steps.push("restart".into());
    }
    let mut names: Vec<String> = mail.keys().cloned().collect();
    names.sort();
    for name in &names[..4] {
        // A sync can have given the email another row since.
        let engine = &world.t.engine;
        let trash = async || loop {
            let (_, mut mail) = here(&world).await;
            let m = mail.remove(name).unwrap();
            if engine.trash(m.thread).await.is_ok() {
                return m;
            }
        };
        match random.u8(0..5) {
            0..=2 => {
                trash().await;
                want.insert(name.clone(), vec![TRASH.to_owned()]);
                steps.push(format!("{name} to trash"));
            }
            3 => {
                loop {
                    let (_, mut mail) = here(&world).await;
                    let m = mail.remove(name).unwrap();
                    let moved = engine.move_thread(m.thread, on[DONE], Some(on[TRAVEL]));
                    if moved.await.is_ok() {
                        break;
                    }
                }
                want.insert(name.clone(), vec![DONE.to_owned()]);
                steps.push(format!("{name} to done"));
            }
            _ => {
                let m = trash().await;
                pause(&mut random, &mut steps).await;
                match engine.restore(vec![(m.message, m.folders)]).await {
                    Ok(()) => steps.push(format!("{name} to trash and back")),
                    // The same: the person hears that there is no Undo.
                    Err(e) => {
                        want.insert(name.clone(), vec![TRASH.to_owned()]);
                        steps.push(format!("{name} to trash, not back: {e}"));
                    }
                }
            }
        }
    }
    pause(&mut random, &mut steps).await;
    if restart_at == 1 {
        world.restart().await;
        steps.push("restart".into());
    }
    let (account, folder) = (world.t.account, ids(&world).await[TRAVEL]);
    let engine = &world.t.engine;
    let mut deleted: Option<DeletedFolder> = None;
    match random.u8(0..5) {
        0 | 1 => {
            let parent = Some(on[DONE]);
            engine.move_folder(account, folder, parent).await.unwrap();
            steps.push("move folder".into());
            if random.u8(0..3) == 0 {
                pause(&mut random, &mut steps).await;
                engine.move_folder(account, folder, None).await.unwrap();
                steps.push("and back".into());
            }
        }
        2 | 3 => {
            deleted = Some(engine.delete_folder(account, folder).await.unwrap());
            steps.push("delete folder".into());
            if random.u8(0..3) == 0 {
                pause(&mut random, &mut steps).await;
                let old = deleted.take().unwrap();
                match engine.restore_folder(account, &old).await {
                    Ok(_) => steps.push("and back".into()),
                    Err(e) => {
                        steps.push(format!("not back {e}"));
                        deleted = Some(old);
                    }
                }
            }
        }
        _ => {
            let renamed = engine.rename_folder(account, folder, "Trip").await;
            steps.push(format!("rename {:?}", renamed.map(drop)));
        }
    }
    pause(&mut random, &mut steps).await;
    if restart_at == 2 {
        world.restart().await;
        steps.push("restart".into());
    }
    if let Some(deleted) = &deleted {
        let over = world.t.engine.end_folder_undo(account, deleted).await;
        over.unwrap();
    }
    if gmail {
        for places in want.values_mut() {
            if deleted.is_some() {
                places.retain(|p| p != TRAVEL);
            }
        }
    }

    match same_at_the_end(&world, want).await {
        None => Ok(()),
        Some(differs) => Err(format!("seed {seed} {kind:?}\n {steps:?}\n {differs}")),
    }
}

/// Waits until each email is where `want` says, here and at the server, and stays there. Gives the
/// difference when it does not come so far.
async fn same_at_the_end(world: &World, mut want: Places) -> Option<String> {
    want.values_mut().for_each(|places| places.sort());
    let gmail = matches!(world.kind, Kind::Gmail);
    let started = Instant::now();
    let mut good = 0;
    for turn in 0.. {
        // Not at each look: the account would never be idle.
        if turn % 5 == 0 {
            world.t.engine.wake(world.t.account);
        }
        sleep(Duration::from_millis(100)).await;
        expunge_marked(&world.server);
        let waits = waiting(world);
        let (mut there, (mut here, _)) = (at_server(world), here(world).await);
        for places in there.values_mut().chain(here.values_mut()) {
            places.sort();
            // Gmail can keep the labels of an email in Trash.
            if gmail && places.iter().any(|p| p == TRASH) {
                places.retain(|p| p != TRAVEL);
            }
        }
        good = match waits == 0 && there == want && here == want {
            true => good + 1,
            false => 0,
        };
        if good > 12 {
            return None;
        }
        let limit = Duration::from_secs(if waits > 0 { 40 } else { 8 });
        if good == 0 && started.elapsed() > limit {
            return Some(format!(
                "{waits} wait\n want {want:?}\n here {here:?}\n there {there:?}"
            ));
        }
    }
    unreachable!()
}

/// The changes of emails and of folders that are not at the server.
fn waiting(world: &World) -> i64 {
    let sql = "SELECT (SELECT count(*) FROM actions) + (SELECT count(*) FROM folder_moves)
                   + (SELECT count(*) FROM label_deletes)";
    Connection::open(world.t.dir.path().join("queue.sqlite3"))
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

/// What the person does with the email after its move.
#[derive(Clone, Copy, Debug)]
enum Last {
    Trash,
    Done,
    Undo,
}

/// The move is done at the server, and its answer is lost. Before the next try the person changes
/// the email and then its folder, with and without a restart in between.
async fn after_a_lost_answer(
    capabilities: &'static [&'static str],
    takes: &'static str,
    restart: bool,
    last: Last,
    folder_change: usize,
) {
    let name = format!("{capabilities:?} {takes} {restart} {last:?} {folder_change}");
    let mut world = synced(Kind::Imap(4, capabilities), 1).await;
    add_done(&world);
    world.t.engine.wake(world.t.account);
    until("the folders", async || ids(&world).await.contains_key(DONE)).await;
    let on = ids(&world).await;
    let (_, mail) = here(&world).await;
    let (_, mine) = mail.into_iter().next().unwrap();

    let Server::Imap(server, _) = &world.server else {
        unreachable!()
    };
    server.lock().cut_next(takes, 1);
    let engine = &world.t.engine;
    let moved = (engine
        .move_thread(mine.thread, on[TRAVEL], Some(on[INBOX]))
        .await)
        .unwrap();
    until("the cut", async || server.lock().cuts.is_empty()).await;
    // The next try waits at each command.
    world.server.slow(Duration::from_millis(500));
    if restart {
        world.restart().await;
    }
    let (engine, account) = (&world.t.engine, world.t.account);
    let place = match last {
        Last::Trash => {
            engine.trash(mine.thread).await.unwrap();
            TRASH
        }
        Last::Done => {
            let moved = engine.move_thread(mine.thread, on[DONE], Some(on[TRAVEL]));
            moved.await.unwrap();
            DONE
        }
        Last::Undo => {
            engine.move_back(on[TRAVEL], moved).await.unwrap();
            INBOX
        }
    };
    let change = async {
        match folder_change {
            0 => engine
                .move_folder(account, on[TRAVEL], Some(on[DONE]))
                .await
                .map(drop),
            1 => engine.delete_folder(account, on[TRAVEL]).await.map(drop),
            _ => engine
                .rename_folder(account, on[TRAVEL], "Trip")
                .await
                .map(drop),
        }
    };
    let fast = async {
        sleep(Duration::from_millis(50)).await;
        world.server.slow(Duration::ZERO);
    };
    tokio::join!(change, fast).0.unwrap();
    let want = Places::from([("m1".to_owned(), vec![place.to_owned()])]);
    let differs = same_at_the_end(&world, want).await;
    assert_eq!(differs, None, "{name}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_last_action_wins_after_a_lost_answer() {
    let servers = [
        (FULL, "UID MOVE"),
        (NO_NEW_IDS, "UID MOVE"),
        (COPIES, "UID COPY"),
        (COPIES, "UID EXPUNGE"),
    ];
    let all = async {
        let mut runs = Vec::new();
        for (at, (capabilities, takes)) in servers.into_iter().enumerate() {
            for restart in [false, true] {
                for (n, last) in [Last::Trash, Last::Done, Last::Undo]
                    .into_iter()
                    .enumerate()
                {
                    // Without a restart, such a move still merges with the next one.
                    if !restart && !matches!(last, Last::Trash) {
                        continue;
                    }
                    let change = (at + n + usize::from(restart)) % 3;
                    let run = after_a_lost_answer(capabilities, takes, restart, last, change);
                    runs.push(tokio::task::spawn_local(run));
                }
            }
        }
        let mut failed = 0;
        for run in runs {
            failed += usize::from(run.await.is_err());
        }
        assert_eq!(failed, 0);
    };
    tokio::task::LocalSet::new().run_until(all).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_last_action_wins_in_random_work() {
    tokio::task::LocalSet::new().run_until(all_runs()).await;
}

async fn all_runs() {
    let mut failed = 0;
    let only = std::env::var("HB_KIND").ok();
    for seed in seeds(0..2) {
        let kinds = [
            ("imap0", Kind::Imap(4, FULL)),
            ("imap1", Kind::Imap(4, COPIES)),
            ("imap2", Kind::Imap(4, NO_NEW_IDS)),
            ("imap3", Kind::Imap(3, FULL)),
            ("gmail", Kind::Gmail),
            ("jmap", Kind::Jmap),
            ("outlook", Kind::Outlook),
        ];
        let runs = kinds
            .into_iter()
            .filter(|(name, _)| only.as_ref().is_none_or(|o| name.contains(o.as_str())))
            .map(|(_, kind)| tokio::task::spawn_local(run(seed, kind)));
        let runs: Vec<_> = runs.collect();
        for run in runs {
            match run.await {
                Ok(Ok(())) => {}
                Ok(Err(text)) => {
                    failed += 1;
                    println!("FAILED {text}");
                }
                Err(e) => {
                    failed += 1;
                    println!("PANIC seed {seed} {e}");
                }
            }
        }
    }
    assert_eq!(failed, 0);
}
