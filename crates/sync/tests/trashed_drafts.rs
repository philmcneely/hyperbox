//! A deleted reply draft stays marked as a draft in Trash — never a sent message — regardless of
//! how it lost the `\Draft` flag on its way to Trash (Hyperbox, another app, or the server), while
//! legitimate sent and received messages in Trash remain normal non-draft messages.

use hyperbox_conformance::engine::*;
use hyperbox_conformance::mail::*;
use hyperbox_conformance::store::*;
use hyperbox_core::contract::Error;
use hyperbox_core::contract::model::{AccountId, Address, Draft, Flags, FolderRole};
use hyperbox_core::contract::session::Session;
use hyperbox_core::contract::source::{Change, DraftMirror, RemoteMessage, RemoteSummary};
use hyperbox_sync::{
    Change as LocalChange, DEFAULT_POLL, DEFAULT_UNDO_WINDOW, EditorDraft, Engine,
};

const KEY: &str = "55555555-1234-4123-8123-555555555555";

fn folders() -> Vec<hyperbox_core::contract::source::RemoteFolder> {
    let mut all = imap_folders();
    all.push(folder("Drafts", "Drafts", Some(FolderRole::Drafts)));
    all
}

fn raw_msg(
    from: &str,
    to: &str,
    message_id: &str,
    in_reply_to: Option<&str>,
    extra: &str,
) -> Vec<u8> {
    let mut out = format!(
        "From: {from}\r\n\
         To: {to}\r\n\
         Subject: Re: Plans\r\n\
         Date: Mon, 11 Nov 2026 09:00:00 +0000\r\n\
         Message-ID: <{message_id}>\r\n"
    );
    if let Some(parent) = in_reply_to {
        out.push_str(&format!("In-Reply-To: <{parent}>\r\n"));
    }
    out.push_str(extra);
    out.push_str("\r\nBody text.\r\n");
    out.into_bytes()
}

fn new_msg(remote_id: &str, folders: &[&str], flags: Flags, raw: Vec<u8>) -> Change {
    Change::New(RemoteMessage {
        remote_id: remote_id.into(),
        provider_thread: None,
        folders: folders.iter().map(|s| (*s).into()).collect(),
        flags,
        received: Some(1_794_387_600),
        raw,
    })
}

fn summary_msg(remote_id: &str, folders: &[&str], flags: Flags, headers: Vec<u8>) -> Change {
    Change::Summary(RemoteSummary {
        arrived: false,
        remote_id: remote_id.into(),
        provider_thread: None,
        folders: folders.iter().map(|s| (*s).into()).collect(),
        flags,
        received: Some(1_794_387_600),
        headers,
        snippet: "Body text.".into(),
        size: 128,
    })
}

fn editor(account: AccountId, revision: i64) -> EditorDraft {
    EditorDraft {
        key: KEY.into(),
        account,
        revision,
        updated: 100,
        editor: revision.to_string(),
        summary: String::new(),
        content: Draft {
            from: Some(Address {
                name: None,
                email: "me@example.com".into(),
            }),
            to: vec![Address {
                name: None,
                email: "lina@example.com".into(),
            }],
            text: format!("revision {revision}"),
            ..Default::default()
        },
    }
}

/// Hyperbox `trash_draft` (discard button on a card or in Drafts): works when the draft had no
/// `\Draft` flag locally, and stays a draft when the server drops `\Draft` on move to Trash.
#[tokio::test(start_paused = true)]
async fn hyperbox_trash_draft_keeps_draft_flag_when_server_drops_it() {
    let fake = Fake::new(folders());
    let received = new_msg(
        "m1",
        &["INBOX"],
        Flags {
            seen: true,
            ..Flags::default()
        },
        raw_msg(
            "lina@example.com",
            "me@example.com",
            "parent@example.com",
            None,
            "",
        ),
    );
    // Draft sits in Drafts without `\Draft` flag (some clients omit the flag).
    let draft = new_msg(
        "m2",
        &["Drafts"],
        Flags {
            seen: true,
            draft: false,
            ..Flags::default()
        },
        raw_msg(
            "me@example.com",
            "lina@example.com",
            "reply-draft@example.com",
            Some("parent@example.com"),
            "",
        ),
    );
    fake.page(vec![received, draft], "c1", false);
    let t = setup(imap_account(), fake.clone()).await;
    t.start();
    run_for(1).await;

    let draft_id = t.find_remote("m2").await.1.id;
    let before = t.engine.trash_draft(draft_id).await.unwrap();
    // Immediately after local trash_draft (before server responds), it is marked draft in Trash.
    assert!(
        t.find_remote("m2").await.1.flags.draft,
        "local trash_draft sets draft flag when leaving Drafts for Trash"
    );

    // Server moves it to Trash and clears `\Draft`, announcing both Flags and Folders + Summary.
    fake.page(
        vec![
            Change::Flags {
                remote_id: "m2".into(),
                flags: Flags {
                    seen: true,
                    draft: false,
                    ..Flags::default()
                },
            },
            Change::Folders {
                remote_id: "m2".into(),
                folders: vec!["Trash".into()],
            },
        ],
        "c2",
        false,
    );
    run_for(120).await;
    assert!(
        t.find_remote("m2").await.1.flags.draft,
        "server clearing \\Draft in Trash does not turn discarded draft into sent mail"
    );

    // Undo restores it back to Drafts.
    t.engine.restore(vec![(draft_id, before)]).await.unwrap();
    run_for(30).await;
    assert_eq!(
        t.find_remote("m2").await.1.folders,
        [t.folder_id("Drafts").await]
    );
}

/// Hyperbox `trash_retired` (imported foreign draft discarded or sent) and `Change::Trash(thread)`:
/// discarded drafts stay drafts, while received and sent mail in the same thread stay non-draft.
#[tokio::test(start_paused = true)]
async fn retired_import_and_thread_trash_preserve_draft_without_affecting_normal_mail() {
    let fake = Fake::new(folders());
    let received = new_msg(
        "m1",
        &["INBOX"],
        Flags {
            seen: true,
            ..Flags::default()
        },
        raw_msg(
            "lina@example.com",
            "me@example.com",
            "p1@example.com",
            None,
            "",
        ),
    );
    let sent_reply = new_msg(
        "m2",
        &["Sent"],
        Flags {
            seen: true,
            ..Flags::default()
        },
        raw_msg(
            "me@example.com",
            "lina@example.com",
            "sent1@example.com",
            Some("p1@example.com"),
            "",
        ),
    );
    let imported_draft = new_msg(
        "m3",
        &["Drafts"],
        Flags {
            seen: true,
            draft: false,
            ..Flags::default()
        },
        raw_msg(
            "me@example.com",
            "lina@example.com",
            "imp@example.com",
            Some("p1@example.com"),
            "",
        ),
    );
    let thread_draft = new_msg(
        "m4",
        &["Drafts"],
        Flags {
            seen: true,
            draft: true,
            ..Flags::default()
        },
        raw_msg(
            "me@example.com",
            "lina@example.com",
            "td@example.com",
            Some("p1@example.com"),
            "",
        ),
    );
    fake.page(
        vec![received, sent_reply, imported_draft, thread_draft],
        "c1",
        false,
    );
    let t = setup(imap_account(), fake.clone()).await;
    t.start();
    run_for(1).await;

    // Import m3 and discard the editor -> trash_retired moves m3 to Trash.
    t.engine
        .import_editor(editor(t.account, 1), Draft::default(), "m3".into())
        .await
        .unwrap();
    t.engine.discard_editor(KEY.into(), 2).await.unwrap();
    assert!(t.find_remote("m3").await.1.flags.draft);

    // Trash the entire thread: m1 (received), m2 (sent), m4 (draft) all move to Trash.
    let (thread, _) = t.find_remote("m1").await;
    t.engine
        .change(vec![LocalChange::Trash(thread)])
        .await
        .unwrap();

    // Server strips `\Draft` from every message in Trash.
    fake.page(
        vec![
            Change::Flags {
                remote_id: "m3".into(),
                flags: Flags {
                    seen: true,
                    draft: false,
                    ..Flags::default()
                },
            },
            Change::Flags {
                remote_id: "m4".into(),
                flags: Flags {
                    seen: true,
                    draft: false,
                    ..Flags::default()
                },
            },
        ],
        "c2",
        false,
    );
    run_for(120).await;

    assert!(
        !t.find_remote("m1").await.1.flags.draft,
        "received mail stays non-draft"
    );
    assert!(
        !t.find_remote("m2").await.1.flags.draft,
        "sent reply stays non-draft"
    );
    assert!(
        t.find_remote("m3").await.1.flags.draft,
        "retired import stays draft"
    );
    assert!(
        t.find_remote("m4").await.1.flags.draft,
        "trashed reply draft stays draft"
    );
}

/// Another app moves a draft to Trash on a stable-ID backend (Gmail / Graph / JMAP), clearing
/// `\Draft` either before or after updating folders, or in a single Summary.
#[tokio::test(start_paused = true)]
async fn another_app_trashing_draft_on_stable_id_backend_keeps_draft_flag() {
    let fake = Fake::new(folders());
    let parent = new_msg(
        "p1",
        &["INBOX"],
        Flags {
            seen: true,
            ..Flags::default()
        },
        raw_msg(
            "lina@example.com",
            "me@example.com",
            "p1@example.com",
            None,
            "",
        ),
    );
    // d1: Flags cleared BEFORE Folders in the same page (IMAP Gmail order).
    let d1 = new_msg(
        "d1",
        &["Drafts"],
        Flags {
            seen: true,
            draft: true,
            ..Flags::default()
        },
        raw_msg(
            "me@example.com",
            "lina@example.com",
            "d1@example.com",
            Some("p1@example.com"),
            "",
        ),
    );
    // d2: Folders changed BEFORE Flags cleared.
    let d2 = new_msg(
        "d2",
        &["Drafts"],
        Flags {
            seen: true,
            draft: true,
            ..Flags::default()
        },
        raw_msg(
            "me@example.com",
            "lina@example.com",
            "d2@example.com",
            Some("p1@example.com"),
            "",
        ),
    );
    // d3: Flag-only draft (not in Drafts), Flags cleared before Folders in same page.
    let d3 = new_msg(
        "d3",
        &["INBOX"],
        Flags {
            seen: true,
            draft: true,
            ..Flags::default()
        },
        raw_msg(
            "me@example.com",
            "lina@example.com",
            "d3@example.com",
            Some("p1@example.com"),
            "",
        ),
    );
    // d4: Replaced by a Summary with folders=[Trash] and draft=false.
    let d4 = new_msg(
        "d4",
        &["Drafts"],
        Flags {
            seen: true,
            draft: true,
            ..Flags::default()
        },
        raw_msg(
            "me@example.com",
            "lina@example.com",
            "d4@example.com",
            Some("p1@example.com"),
            "",
        ),
    );
    fake.page(vec![parent, d1, d2, d3, d4], "c1", false);
    let t = setup(gmail_account(), fake.clone()).await;
    t.start();
    run_for(1).await;

    let cleared = Flags {
        seen: true,
        draft: false,
        ..Flags::default()
    };
    fake.page(
        vec![
            Change::Flags {
                remote_id: "d1".into(),
                flags: cleared,
            },
            Change::Folders {
                remote_id: "d1".into(),
                folders: vec!["Trash".into()],
            },
            Change::Folders {
                remote_id: "d2".into(),
                folders: vec!["Trash".into()],
            },
            Change::Flags {
                remote_id: "d2".into(),
                flags: cleared,
            },
            Change::Flags {
                remote_id: "d3".into(),
                flags: cleared,
            },
            Change::Folders {
                remote_id: "d3".into(),
                folders: vec!["Trash".into()],
            },
            summary_msg(
                "d4",
                &["Trash"],
                cleared,
                raw_msg(
                    "me@example.com",
                    "lina@example.com",
                    "d4@example.com",
                    Some("p1@example.com"),
                    "",
                ),
            ),
        ],
        "c2",
        false,
    );
    run_for(120).await;

    for id in ["d1", "d2", "d3", "d4"] {
        assert!(
            t.find_remote(id).await.1.flags.draft,
            "{id} must stay marked as draft in Trash"
        );
    }
}

/// Another app moves a draft from Drafts to Trash on standard UID-based IMAP (remote_id changes
/// from Drafts UID to Trash UID), including across a restart between Deleted and Summary.
#[tokio::test(start_paused = true)]
async fn another_app_trashing_draft_on_uid_imap_keeps_draft_across_pages_and_restart() {
    let fake = Fake::new(folders());
    let dir = tempfile::tempdir().unwrap();
    let queue = dir.path().join("queue.sqlite3");
    let open = || async {
        Engine::open(file_store(&dir), &queue, DEFAULT_UNDO_WINDOW)
            .await
            .unwrap()
    };

    let parent = new_msg(
        "INBOX/1:1",
        &["INBOX"],
        Flags {
            seen: true,
            ..Flags::default()
        },
        raw_msg(
            "lina@example.com",
            "me@example.com",
            "parent@example.com",
            None,
            "",
        ),
    );
    // Case A: Deleted then Summary in same sync page.
    let same_page_draft = new_msg(
        "Drafts/1:10",
        &["Drafts"],
        Flags {
            seen: true,
            draft: true,
            ..Flags::default()
        },
        raw_msg(
            "me@example.com",
            "lina@example.com",
            "same-page@example.com",
            Some("parent@example.com"),
            "",
        ),
    );
    // Case B: Deleted before restart, Summary arrives after restart.
    let restart_draft = new_msg(
        "Drafts/1:11",
        &["Drafts"],
        Flags {
            seen: true,
            draft: false,
            ..Flags::default()
        },
        raw_msg(
            "me@example.com",
            "lina@example.com",
            "across-restart@example.com",
            Some("parent@example.com"),
            "",
        ),
    );
    // Case C: Summary arrives BEFORE Deleted.
    let reverse_draft = new_msg(
        "Drafts/1:12",
        &["Drafts"],
        Flags {
            seen: true,
            draft: true,
            ..Flags::default()
        },
        raw_msg(
            "me@example.com",
            "lina@example.com",
            "reverse-order@example.com",
            Some("parent@example.com"),
            "",
        ),
    );
    fake.page(
        vec![parent, same_page_draft, restart_draft, reverse_draft],
        "c1",
        false,
    );

    let cleared = Flags {
        seen: true,
        draft: false,
        ..Flags::default()
    };
    let account = {
        let engine = open().await;
        let account = engine.add_account(imap_account()).await.unwrap();
        engine
            .start(account, Session::single(fake.clone()), DEFAULT_POLL)
            .unwrap();
        run_for(1).await;

        // Page 2: same-page Deleted+Summary, restart-draft Deleted only, reverse-draft Summary first.
        fake.page(
            vec![
                Change::Deleted {
                    remote_id: "Drafts/1:10".into(),
                },
                summary_msg(
                    "Trash/2:100",
                    &["Trash"],
                    cleared,
                    raw_msg(
                        "me@example.com",
                        "lina@example.com",
                        "same-page@example.com",
                        Some("parent@example.com"),
                        "",
                    ),
                ),
                Change::Deleted {
                    remote_id: "Drafts/1:11".into(),
                },
                summary_msg(
                    "Trash/2:102",
                    &["Trash"],
                    cleared,
                    raw_msg(
                        "me@example.com",
                        "lina@example.com",
                        "reverse-order@example.com",
                        Some("parent@example.com"),
                        "",
                    ),
                ),
                Change::Deleted {
                    remote_id: "Drafts/1:12".into(),
                },
            ],
            "c2",
            false,
        );
        run_for(120).await;
        account
    };

    // Restart Hyperbox before Trash/2:101 arrives!
    fake.page(
        vec![summary_msg(
            "Trash/2:101",
            &["Trash"],
            cleared,
            raw_msg(
                "me@example.com",
                "lina@example.com",
                "across-restart@example.com",
                Some("parent@example.com"),
                "",
            ),
        )],
        "c3",
        false,
    );
    let engine = open().await;
    engine
        .start(account, Session::single(fake.clone()), DEFAULT_POLL)
        .unwrap();
    run_for(120).await;

    for remote in ["Trash/2:100", "Trash/2:101", "Trash/2:102"] {
        let state = engine
            .read(move |s| s.message_state(account, remote))
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{remote} missing"));
        assert!(state.0.draft, "{remote} must stay marked as draft in Trash");
    }
}

/// Another app SENDS a draft reusing the exact same Message-ID, and the user later trashes that
/// sent reply: forgetting the vanished draft once it lands in Sent keeps the trashed sent reply
/// visible as a normal sent message.
#[tokio::test(start_paused = true)]
async fn a_draft_sent_with_same_message_id_and_later_trashed_stays_non_draft() {
    let fake = Fake::new(folders());
    let parent = new_msg(
        "INBOX/1:1",
        &["INBOX"],
        Flags {
            seen: true,
            ..Flags::default()
        },
        raw_msg(
            "lina@example.com",
            "me@example.com",
            "p@example.com",
            None,
            "",
        ),
    );
    let draft = new_msg(
        "Drafts/1:20",
        &["Drafts"],
        Flags {
            seen: true,
            draft: true,
            ..Flags::default()
        },
        raw_msg(
            "me@example.com",
            "lina@example.com",
            "reused-mid@example.com",
            Some("p@example.com"),
            "",
        ),
    );
    fake.page(vec![parent, draft], "c1", false);
    let t = setup(imap_account(), fake.clone()).await;
    t.start();
    run_for(1).await;

    // Another app sends the draft reusing the same Message-ID: Drafts UID vanishes, Sent UID appears.
    let normal = Flags {
        seen: true,
        draft: false,
        ..Flags::default()
    };
    fake.page(
        vec![
            Change::Deleted {
                remote_id: "Drafts/1:20".into(),
            },
            summary_msg(
                "Sent/3:55",
                &["Sent"],
                normal,
                raw_msg(
                    "me@example.com",
                    "lina@example.com",
                    "reused-mid@example.com",
                    Some("p@example.com"),
                    "",
                ),
            ),
        ],
        "c2",
        false,
    );
    run_for(120).await;
    assert!(!t.find_remote("Sent/3:55").await.1.flags.draft);

    // Later the user trashes that sent reply.
    fake.page(
        vec![
            Change::Deleted {
                remote_id: "Sent/3:55".into(),
            },
            summary_msg(
                "Trash/2:200",
                &["Trash"],
                normal,
                raw_msg(
                    "me@example.com",
                    "lina@example.com",
                    "reused-mid@example.com",
                    Some("p@example.com"),
                    "",
                ),
            ),
        ],
        "c3",
        false,
    );
    run_for(120).await;
    assert!(
        !t.find_remote("Trash/2:200").await.1.flags.draft,
        "a sent message that reused a draft Message-ID must stay visible in Trash"
    );
}

/// First sync / never-seen drafts already in Trash without `\Draft` (Hyperbox mirror, Apple Mail,
/// Thunderbird) are marked as drafts, while spoofed received mail, normal sent mail, and Gmail
/// Sent+Trash mail stay non-draft.
#[tokio::test(start_paused = true)]
async fn never_seen_drafts_in_trash_are_detected_without_catching_legitimate_mail() {
    let fake = Fake::new(folders());
    let normal = Flags {
        seen: true,
        draft: false,
        ..Flags::default()
    };
    let mirror_id = DraftMirror::message_id_of(KEY);
    let other_mirror_id = DraftMirror::message_id_of("66666666-1234-4123-8123-666666666666");
    fake.page(
        vec![
            new_msg(
                "parent",
                &["INBOX"],
                normal,
                raw_msg("lina@example.com", "me@example.com", "p@example.com", None, ""),
            ),
            // Hyperbox mirror auto-trashed by server without \Draft.
            summary_msg(
                "hb-mirror",
                &["Trash"],
                normal,
                raw_msg("omar@example.org", "lina@example.com", &mirror_id, Some("p@example.com"), ""),
            ),
            // Apple Mail draft in Trash without \Draft.
            summary_msg(
                "apple-draft",
                &["Trash"],
                normal,
                raw_msg(
                    "omar@example.org",
                    "lina@example.com",
                    "apple@example.com",
                    Some("p@example.com"),
                    "X-Uniform-Type-Identifier: com.apple.mail-draft\r\n",
                ),
            ),
            // Thunderbird draft in Trash without \Draft (even with empty From).
            summary_msg(
                "tb-draft",
                &["Trash"],
                normal,
                raw_msg(
                    "",
                    "lina@example.com",
                    "tb@example.com",
                    Some("p@example.com"),
                    "X-Mozilla-Draft-Info: internal/draft; vcard=0\r\n",
                ),
            ),
            // Spoofed received mail in Trash with Received hop + draft header -> NOT a draft!
            summary_msg(
                "spoofed-received",
                &["Trash"],
                normal,
                raw_msg(
                    "omar@example.org",
                    "omar@example.org",
                    "spoof@example.com",
                    Some("p@example.com"),
                    "Received: from relay.example.org by mx.example.com\r\nX-Mozilla-Draft-Info: internal/draft\r\n",
                ),
            ),
            // Forged mail from someone else using a Hyperbox mirror Message-ID (both unique and
            // colliding with our own draft) -> NOT a draft!
            summary_msg(
                "forged-other",
                &["Trash"],
                normal,
                raw_msg("lina@example.com", "omar@example.org", &other_mirror_id, Some("p@example.com"), ""),
            ),
            summary_msg(
                "forged-same-mid",
                &["Trash"],
                normal,
                raw_msg("lina@example.com", "omar@example.org", &mirror_id, Some("p@example.com"), ""),
            ),
            // Delivered mail with own sender AND a forged Hyperbox mirror Message-ID + Received
            // hop -> NOT a draft!
            summary_msg(
                "forged-own-received-mirror",
                &["Trash"],
                normal,
                raw_msg(
                    "omar@example.org",
                    "omar@example.org",
                    &other_mirror_id,
                    Some("p@example.com"),
                    "Received: from relay.example.org by mx.example.com\r\n",
                ),
            ),
            // Legitimate sent reply moved to Trash -> NOT a draft!
            summary_msg(
                "legit-sent",
                &["Trash"],
                normal,
                raw_msg("omar@example.org", "lina@example.com", "legit-sent@example.com", Some("p@example.com"), ""),
            ),
            // Legitimate received message moved to Trash -> NOT a draft!
            summary_msg(
                "legit-received",
                &["Trash"],
                normal,
                raw_msg("lina@example.com", "omar@example.org", "legit-recv@example.com", Some("p@example.com"), ""),
            ),
            // Sent + Trash (Gmail) -> NOT a draft even with a mirror-like id!
            summary_msg(
                "sent-and-trash",
                &["Sent", "Trash"],
                normal,
                raw_msg("omar@example.org", "lina@example.com", &mirror_id, Some("p@example.com"), ""),
            ),
        ],
        "c1",
        false,
    );
    let t = setup(imap_account(), fake.clone()).await;
    t.start();
    run_for(1).await;

    for draft_id in ["hb-mirror", "apple-draft", "tb-draft"] {
        assert!(
            t.find_remote(draft_id).await.1.flags.draft,
            "{draft_id} should be recognized as a draft in Trash"
        );
    }
    for normal_id in [
        "spoofed-received",
        "forged-other",
        "forged-same-mid",
        "forged-own-received-mirror",
        "legit-sent",
        "legit-received",
        "sent-and-trash",
    ] {
        assert!(
            !t.find_remote(normal_id).await.1.flags.draft,
            "{normal_id} must NOT be marked as a draft"
        );
    }
}

/// Offline discard interrupted by a restart, followed by the server moving the draft to Trash and
/// clearing `\Draft`: the draft stays marked as a draft throughout.
#[tokio::test(start_paused = true)]
async fn offline_trash_draft_survives_restart_and_server_dropping_flag() {
    let fake = Fake::new(folders());
    let dir = tempfile::tempdir().unwrap();
    let queue = dir.path().join("queue.sqlite3");
    let open = || async {
        Engine::open(file_store(&dir), &queue, DEFAULT_UNDO_WINDOW)
            .await
            .unwrap()
    };
    fake.page(
        vec![
            new_msg(
                "p1",
                &["INBOX"],
                Flags {
                    seen: true,
                    ..Flags::default()
                },
                raw_msg(
                    "lina@example.com",
                    "me@example.com",
                    "p1@example.com",
                    None,
                    "",
                ),
            ),
            new_msg(
                "d1",
                &["Drafts"],
                Flags {
                    seen: true,
                    draft: false,
                    ..Flags::default()
                },
                raw_msg(
                    "me@example.com",
                    "lina@example.com",
                    "d1@example.com",
                    Some("p1@example.com"),
                    "",
                ),
            ),
        ],
        "c1",
        false,
    );

    let account = {
        let engine = open().await;
        let account = engine.add_account(imap_account()).await.unwrap();
        engine
            .start(account, Session::single(fake.clone()), DEFAULT_POLL)
            .unwrap();
        run_for(1).await;
        fake.script().down = Some(Error::Offline("offline".into()));
        let (_, meta) = {
            let mut found = None;
            for thread in engine
                .read(move |s| s.threads_for_remote(account, &["d1".into()]))
                .await
                .unwrap()
            {
                for (m, _) in engine.read(move |s| s.thread(thread)).await.unwrap() {
                    if m.remote_id == "d1" {
                        found = Some((thread, m));
                    }
                }
            }
            found.unwrap()
        };
        engine.trash_draft(meta.id).await.unwrap();
        assert!(
            engine
                .read(move |s| s.message_state(account, "d1"))
                .await
                .unwrap()
                .unwrap()
                .0
                .draft
        );
        account
    };

    fake.script().down = None;
    fake.page(
        vec![Change::Flags {
            remote_id: "d1".into(),
            flags: Flags {
                seen: true,
                draft: false,
                ..Flags::default()
            },
        }],
        "c2",
        false,
    );
    let engine = open().await;
    engine
        .start(account, Session::single(fake.clone()), DEFAULT_POLL)
        .unwrap();
    run_for(120).await;

    let (flags, folders) = engine
        .read(move |s| s.message_state(account, "d1"))
        .await
        .unwrap()
        .unwrap();
    assert!(
        flags.draft,
        "draft flag persists across offline restart and server sync"
    );
    let trash_id = engine
        .read(move |s| s.folders(account))
        .await
        .unwrap()
        .into_iter()
        .find(|f| f.role == Some(FolderRole::Trash))
        .unwrap()
        .id;
    assert_eq!(folders, [trash_id]);
}

/// Sending an imported foreign reply draft retires the old server draft into Trash; even when the
/// server strips `\Draft`, the retired draft stays marked as a draft instead of appearing as a
/// duplicate sent message alongside the real sent reply.
#[tokio::test(start_paused = true)]
async fn sending_imported_draft_keeps_retired_server_draft_marked_in_trash() {
    let fake = Fake::new(folders());
    let received = new_msg(
        "p1",
        &["INBOX"],
        Flags {
            seen: true,
            ..Flags::default()
        },
        raw_msg(
            "lina@example.com",
            "omar@example.org",
            "p1@example.com",
            None,
            "",
        ),
    );
    let foreign_draft = new_msg(
        "d1",
        &["Drafts"],
        Flags {
            seen: true,
            draft: false,
            ..Flags::default()
        },
        raw_msg(
            "omar@example.org",
            "lina@example.com",
            "foreign@example.com",
            Some("p1@example.com"),
            "",
        ),
    );
    fake.page(vec![received, foreign_draft], "c1", false);
    let t = setup(imap_account(), fake.clone()).await;
    t.start();
    run_for(1).await;

    let mut ed = editor(t.account, 1);
    ed.content.from = Some(Address {
        name: None,
        email: "omar@example.org".into(),
    });
    t.engine
        .import_editor(ed, Draft::default(), "d1".into())
        .await
        .unwrap();
    let mut ed2 = editor(t.account, 2);
    ed2.content.from = Some(Address {
        name: None,
        email: "omar@example.org".into(),
    });
    let draft_to_send = ed2.content.clone();
    t.engine.save_editor(ed2, None).await.unwrap();
    t.engine
        .send_editor(
            KEY.into(),
            t.account,
            draft_to_send,
            None,
            None,
            Default::default(),
            None,
        )
        .await
        .unwrap();
    run_for(120).await;

    // Server strips `\Draft` on the retired draft in Trash.
    fake.page(
        vec![Change::Flags {
            remote_id: "d1".into(),
            flags: Flags {
                seen: true,
                draft: false,
                ..Flags::default()
            },
        }],
        "c2",
        false,
    );
    run_for(120).await;

    let (_, retired) = t.find_remote("d1").await;
    assert_eq!(retired.folders, [t.folder_id("Trash").await]);
    assert!(
        retired.flags.draft,
        "retired foreign draft stays marked as draft after sending"
    );
}

/// On UID IMAP, when another client sends a draft reusing the same Message-ID and `Summary Sent`
/// arrives BEFORE `Deleted Drafts` (either in the same page or across separate pages), deleting
/// the old Drafts UID must NOT poison `vanished_drafts`: trashing the sent message later keeps it
/// `draft = false`.
#[tokio::test(start_paused = true)]
async fn sent_arriving_before_drafts_deleted_does_not_poison_vanished_drafts() {
    let fake = Fake::new(folders());
    let normal = Flags {
        seen: true,
        draft: false,
        ..Flags::default()
    };
    let draft_flags = Flags {
        seen: true,
        draft: true,
        ..Flags::default()
    };
    let parent = new_msg(
        "INBOX/1:1",
        &["INBOX"],
        normal,
        raw_msg(
            "lina@example.com",
            "omar@example.org",
            "p@example.com",
            None,
            "",
        ),
    );
    // Draft 1: Summary Sent arrives BEFORE Deleted Drafts in the SAME sync page.
    let d1 = new_msg(
        "Drafts/1:30",
        &["Drafts"],
        draft_flags,
        raw_msg(
            "omar@example.org",
            "lina@example.com",
            "sent-before-del-same@example.com",
            Some("p@example.com"),
            "",
        ),
    );
    // Draft 2: Summary Sent arrives in page 2, Deleted Drafts arrives in page 3.
    let d2 = new_msg(
        "Drafts/1:31",
        &["Drafts"],
        draft_flags,
        raw_msg(
            "omar@example.org",
            "lina@example.com",
            "sent-before-del-cross@example.com",
            Some("p@example.com"),
            "",
        ),
    );
    // Draft 3: Vanishes with custom alias sender, then attacker sends same Message-ID to Trash
    // (must stay non-draft), then real alias copy lands in Trash (must stay draft).
    let d3 = new_msg(
        "Drafts/1:32",
        &["Drafts"],
        draft_flags,
        raw_msg(
            "Alias@Other.Example",
            "lina@example.com",
            "alias-vanished@example.com",
            Some("p@example.com"),
            "",
        ),
    );
    // Draft 4a + 4b: Two copies in Drafts; 4a vanishes (recording vanished_drafts), then 4b is
    // moved to Sent via Change::Folders + Change::Flags; a later Trash summary with the same
    // Message-ID must see the existing Sent copy in Step::Save and stay draft = false.
    let d4a = new_msg(
        "Drafts/1:33a",
        &["Drafts"],
        draft_flags,
        raw_msg(
            "omar@example.org",
            "lina@example.com",
            "two-copy-mid@example.com",
            Some("p@example.com"),
            "",
        ),
    );
    let d4b = new_msg(
        "Drafts/1:33b",
        &["Drafts"],
        draft_flags,
        raw_msg(
            "omar@example.org",
            "lina@example.com",
            "two-copy-mid@example.com",
            Some("p@example.com"),
            "",
        ),
    );
    fake.page(vec![parent, d1, d2, d3, d4a, d4b], "c1", false);
    let t = setup(imap_account(), fake.clone()).await;
    t.start();
    run_for(1).await;

    // Page 2:
    // - d1: Summary Sent BEFORE Deleted Drafts in same page.
    // - d2: Summary Sent only (Drafts UID still present until page 3).
    // - d3: Deleted Drafts (vanishes legitimately).
    fake.page(
        vec![
            summary_msg(
                "Sent/3:60",
                &["Sent"],
                normal,
                raw_msg(
                    "omar@example.org",
                    "lina@example.com",
                    "sent-before-del-same@example.com",
                    Some("p@example.com"),
                    "",
                ),
            ),
            Change::Deleted {
                remote_id: "Drafts/1:30".into(),
            },
            summary_msg(
                "Sent/3:61",
                &["Sent"],
                normal,
                raw_msg(
                    "omar@example.org",
                    "lina@example.com",
                    "sent-before-del-cross@example.com",
                    Some("p@example.com"),
                    "",
                ),
            ),
            Change::Deleted {
                remote_id: "Drafts/1:32".into(),
            },
            Change::Deleted {
                remote_id: "Drafts/1:33a".into(),
            },
        ],
        "c2",
        false,
    );
    run_for(120).await;

    // Page 3: d2's Drafts UID is expunged while Sent/3:61 is stored; d4b moves to Sent without
    // going through Step::Save (so vanished_drafts still holds two-copy-mid@example.com).
    fake.page(
        vec![
            Change::Deleted {
                remote_id: "Drafts/1:31".into(),
            },
            Change::Folders {
                remote_id: "Drafts/1:33b".into(),
                folders: vec!["Sent".into()],
            },
            Change::Flags {
                remote_id: "Drafts/1:33b".into(),
                flags: normal,
            },
        ],
        "c3",
        false,
    );
    run_for(120).await;

    // Page 4: User trashes both sent replies; also check attacker vs alias for vanished d3.
    fake.page(
        vec![
            Change::Deleted {
                remote_id: "Sent/3:60".into(),
            },
            summary_msg(
                "Trash/2:300",
                &["Trash"],
                normal,
                raw_msg(
                    "omar@example.org",
                    "lina@example.com",
                    "sent-before-del-same@example.com",
                    Some("p@example.com"),
                    "",
                ),
            ),
            Change::Deleted {
                remote_id: "Sent/3:61".into(),
            },
            summary_msg(
                "Trash/2:301",
                &["Trash"],
                normal,
                raw_msg(
                    "omar@example.org",
                    "lina@example.com",
                    "sent-before-del-cross@example.com",
                    Some("p@example.com"),
                    "",
                ),
            ),
            summary_msg(
                "Trash/2:302",
                &["Trash"],
                normal,
                raw_msg(
                    "attacker@evil.example",
                    "omar@example.org",
                    "alias-vanished@example.com",
                    Some("p@example.com"),
                    "",
                ),
            ),
            summary_msg(
                "Trash/2:303",
                &["Trash", "INBOX"],
                normal,
                raw_msg(
                    "alias@other.example",
                    "lina@example.com",
                    "alias-vanished@example.com",
                    Some("p@example.com"),
                    "",
                ),
            ),
            summary_msg(
                "Trash/2:304",
                &["Trash"],
                normal,
                raw_msg(
                    "alias@other.example",
                    "lina@example.com",
                    "alias-vanished@example.com",
                    Some("p@example.com"),
                    "",
                ),
            ),
            summary_msg(
                "Trash/2:305",
                &["Trash"],
                normal,
                raw_msg(
                    "omar@example.org",
                    "lina@example.com",
                    "two-copy-mid@example.com",
                    Some("p@example.com"),
                    "",
                ),
            ),
        ],
        "c4",
        false,
    );
    run_for(120).await;

    assert!(
        !t.find_remote("Trash/2:300").await.1.flags.draft,
        "same-page Summary Sent before Deleted Drafts must not poison vanished_drafts"
    );
    assert!(
        !t.find_remote("Trash/2:301").await.1.flags.draft,
        "cross-page Summary Sent before Deleted Drafts must not poison vanished_drafts"
    );
    assert!(
        !t.find_remote("Trash/2:302").await.1.flags.draft,
        "different sender sharing a vanished draft Message-ID must stay non-draft"
    );
    assert!(
        !t.find_remote("Trash/2:303").await.1.flags.draft,
        "message still in INBOX+Trash must stay non-draft"
    );
    assert!(
        t.find_remote("Trash/2:304").await.1.flags.draft,
        "trashed draft matching vanished draft sender case-insensitively stays draft"
    );
    assert!(
        !t.find_remote("Trash/2:305").await.1.flags.draft,
        "Step::Save must skip vanished_drafts when a non-draft Sent copy exists in the store"
    );
}
