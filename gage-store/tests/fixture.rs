//! The generation 1 store fixture: a bundle of one store holding one
//! object of every type, written when a type is added and read by
//! every later build. The write side of the format is pinned by the
//! layout snapshot tests in each type module; this test pins the read
//! side against data the current build did not write.
//!
//! The restore procedure it exercises is the one a backup needs: a
//! bare repository, a fetch of `refs/gage/*`, then `gage store init`
//! to stamp the version and install the hooks.
//!
//! Regenerate the bundle only when a new generation needs one:
//!
//! ```text
//! cargo test -p gage-store --test fixture write_generation_1_fixture -- --ignored
//! ```

use std::any::Any;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use gage_session::{
    ContentSink, ContentSource, Driver, DriverError, NativeSession, SessionAttrs, Source,
    SourceOptions, StoredSession, WrittenContent,
};
use gage_store::{
    AttachmentSpec, AttachmentStore, DatasetOrigin, DatasetStore, IssueInput, IssueStatus,
    IssueStore, KeyStore, NoteInput, NoteStore, NoteValue, PublishAttrs, PublishFilter, ScanStore,
    SessionAttrsRecord, SessionDirLayout, SessionStore, ShareAttrs, ShareStore, Store, TagStore,
    TaskStatus, default_attachment_key,
};

const BUNDLE: &str = "tests/fixtures/generation-1.bundle";
const SESSION_CONTENT: &str = "{\"type\":\"user\",\"message\":\"hello\"}\n";
/// The fixture scan's id, in the shape `ScanStore::create_from_dir`
/// asserts on.
const FIXTURE_SCAN_ID: &str = "0000000000000000f1xt5can01";
/// The fixture's published session, derived from the native one.
const FIXTURE_PUBLISHED_ID: &str = "0000000000000000f1xtp8b001";

fn bundle_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(BUNDLE)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

#[derive(Clone)]
struct FakeSession {
    content: String,
}

impl SessionAttrs for FakeSession {
    fn native_mtime(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
    fn native_size(&self) -> u64 {
        self.content.len() as u64
    }
    fn is_empty(&self) -> Option<bool> {
        Some(false)
    }
    fn project_name(&self) -> Option<&str> {
        Some("fixture-project")
    }
    fn title(&self) -> Option<&str> {
        Some("Fixture session")
    }
    fn model(&self) -> Option<&str> {
        Some("fixture-model")
    }
    fn message_count(&self) -> Option<u64> {
        Some(1)
    }
    fn line_count(&self) -> Option<u64> {
        Some(1)
    }
}

impl NativeSession for FakeSession {
    fn id(&self) -> &str {
        "fixture-1"
    }
    fn session_type(&self) -> &str {
        "fake"
    }
    fn source(&self) -> &str {
        "fake:fixture-1"
    }
    fn attrs(&self) -> &dyn SessionAttrs {
        self
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct FakeDriver;

impl Driver for FakeDriver {
    fn name(&self) -> &'static str {
        "fake"
    }
    fn version(&self) -> &'static str {
        "0.1"
    }
    fn schemes(&self) -> &'static [&'static str] {
        &["fake"]
    }
    fn open_source(&self, _options: &SourceOptions) -> Result<Box<dyn Source>, DriverError> {
        Err(DriverError::Other("open_source not used".into()))
    }
    fn split_session_url(&self, _session_url: &str) -> Result<(String, String), DriverError> {
        Err(DriverError::Other("split_session_url not used".into()))
    }
    fn write_native(
        &self,
        session: &mut dyn NativeSession,
        sink: &mut dyn ContentSink,
    ) -> Result<WrittenContent, DriverError> {
        let fake = session
            .as_any()
            .downcast_ref::<FakeSession>()
            .ok_or_else(|| DriverError::Other("not a FakeSession".into()))?;
        let mut w = sink.create("session.jsonl").map_err(DriverError::Io)?;
        w.write_all(fake.content.as_bytes())
            .map_err(DriverError::Io)?;
        Ok(WrittenContent::new(
            "fake-lines 1".to_string(),
            1,
            Box::new(fake.clone()),
        ))
    }
    fn read_stored(
        &self,
        _native_id: String,
        _content_format: &str,
        _source: Box<dyn ContentSource>,
    ) -> Result<Box<dyn StoredSession>, DriverError> {
        Err(DriverError::Other("read_stored not used".into()))
    }
}

/// Write the fixture store and bundle it. Ignored: it runs by hand when
/// a generation first needs a fixture, never in the suite.
#[test]
#[ignore]
fn write_generation_1_fixture() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("store.git");
    let cache_root = tmp.path().join("cache");
    gage_store::init_with_cache_root(&path, &cache_root).unwrap();
    let store = Store::open_with_cache_root(&path, &cache_root).unwrap();

    let note_id = NoteStore::from(&store)
        .create(NoteInput {
            name: "fixture-note",
            value: NoteValue::Text("hello".into()),
            author: "user:fixture",
            target: None,
            metadata: Some(serde_json::json!({"kind": "text"})),
            work_id: Some("fixture:run:1"),
            key: None,
        })
        .unwrap();
    NoteStore::from(&store)
        .create(NoteInput {
            name: "fixture-rating",
            value: NoteValue::Json(serde_json::json!({"score": 3})),
            author: "user:fixture",
            target: Some(&format!("note:{note_id}")),
            metadata: None,
            work_id: None,
            key: None,
        })
        .unwrap();

    let session = SessionStore::from(&store)
        .add(
            &FakeDriver,
            &mut FakeSession {
                content: SESSION_CONTENT.into(),
            },
        )
        .unwrap();

    let datasets = DatasetStore::from(&store);
    let dataset_id = datasets
        .create_with_origin(&DatasetOrigin::Scan(FIXTURE_SCAN_ID.into()))
        .unwrap();
    datasets
        .sessions_link(&dataset_id, std::slice::from_ref(&session.id))
        .unwrap();
    let dataset_sha = datasets.get(&dataset_id).unwrap().commit_sha;

    let root = tmp.path().join("attach");
    write(&root.join("CLAUDE.md"), "rules\n");
    write(&root.join("settings.json"), "{\"a\":1}\n");
    let target = format!("session:{}", session.id);
    let includes = ["*".to_string()];
    AttachmentStore::from(&store)
        .add(&AttachmentSpec {
            name: Some("fixture-attachment"),
            key: Some(&default_attachment_key(
                "fixture-attachment",
                &root,
                &includes,
                &[],
            )),
            targets: std::slice::from_ref(&target),
            root: &root,
            includes: &includes,
            excludes: &[],
        })
        .unwrap();

    let issues = IssueStore::from(&store);
    let issue_id = issues
        .create(IssueInput {
            name: "fixture-issue",
            title: "Fixture issue",
            description: Some("A description.\n"),
            author: "user:fixture",
            status: IssueStatus::Pending,
            evidence: std::slice::from_ref(&note_id),
            key: Some("fixture/issue"),
        })
        .unwrap();
    issues
        .comment(&issue_id, "user:fixture", "A comment.")
        .unwrap();
    issues
        .set_status(&issue_id, IssueStatus::Open, None, "user:fixture", None)
        .unwrap();

    let scan_dir = tmp.path().join(FIXTURE_SCAN_ID);
    let scan = scan_dir.join("scan");
    write(
        &scan.join("attrs.json"),
        r#"{"runtime":"gage fixture","started":1000,"stopped":2000,"canceled":false,"tasks":{"total":1,"completed":1,"failed":0}}"#,
    );
    write(
        &scan.join("tasks/local/fixture/run/attrs.json"),
        r#"{"status":"completed","started":1000,"stopped":2000,"worked_ms":1000}"#,
    );
    write(&scan.join("logs/out"), "fixture\n");
    write(&scan.join("dataset.link"), &format!("{dataset_sha}\n"));
    let note_sha = git(
        &path,
        &["rev-parse", &format!("refs/gage/1/object/{note_id}")],
    );
    write(&scan.join("notes.link"), &note_sha);
    write(
        &scan.join(format!("watermarks/{}/fixture:run:1", session.id)),
        &format!("{} 1\n", session.commit_sha),
    );
    ScanStore::from(&store).create_from_dir(&scan_dir).unwrap();

    let original = SessionStore::from(&store)
        .at_commit(&session.commit_sha)
        .unwrap();
    let published_dir = tmp.path().join(FIXTURE_PUBLISHED_ID);
    let layout = SessionDirLayout::new(&published_dir);
    let attrs = SessionAttrsRecord {
        origin: format!("session:{}@{}", session.id, session.commit_sha),
        native_mtime: 0,
        native_size: 0,
        summary_version: None,
        publish: Some(PublishAttrs {
            filters: vec![PublishFilter {
                name: "secret".into(),
                version: Some("1.0.0".into()),
                generation: None,
            }],
        }),
        ..original.attrs
    };
    write(
        &layout.attrs_file(),
        &serde_json::to_string(&attrs).unwrap(),
    );
    write(&layout.changes_file(), "[]\n");
    write(&layout.files_dir().join("session.jsonl"), SESSION_CONTENT);
    SessionStore::from(&store)
        .create_from_dir(&published_dir)
        .unwrap();
    ShareStore::from(&store)
        .create(
            &ShareAttrs {
                description: Some("Fixture share.".into()),
                filters: vec!["secret >=1".into()],
            },
            &[FIXTURE_PUBLISHED_ID.to_string()],
        )
        .unwrap();

    TagStore::from(&store)
        .add("fixture-tag", &note_id, false)
        .unwrap();
    drop(store);

    let bundle = bundle_path();
    fs::create_dir_all(bundle.parent().unwrap()).unwrap();
    git(
        &path,
        &[
            "bundle",
            "create",
            bundle.to_str().unwrap(),
            "--glob=refs/gage/",
        ],
    );
}

/// Restore the fixture into a fresh repository and read every object.
#[test]
fn reads_the_generation_1_fixture() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("store.git");
    fs::create_dir_all(&path).unwrap();
    git(&path, &["init", "--bare", "--quiet"]);
    git(
        &path,
        &[
            "fetch",
            "--quiet",
            bundle_path().to_str().unwrap(),
            "+refs/gage/*:refs/gage/*",
        ],
    );
    let cache_root = tmp.path().join("cache");
    gage_store::init_with_cache_root(&path, &cache_root).unwrap();
    let store = Store::open_with_cache_root(&path, &cache_root).unwrap();
    store.fsck().unwrap();

    let notes = NoteStore::from(&store);
    let tagged = store.resolve_in("fixture-tag", None).unwrap();
    let note = notes.get(&tagged.id).unwrap();
    assert_eq!(note.name, "fixture-note");
    assert_eq!(note.value, NoteValue::Text("hello".into()));
    assert_eq!(note.metadata, Some(serde_json::json!({"kind": "text"})));
    assert_eq!(note.work_id.as_deref(), Some("fixture:run:1"));
    let listed: Vec<_> = notes.iter().unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(listed.len(), 2);
    let rating = listed.iter().find(|n| n.name == "fixture-rating").unwrap();
    assert_eq!(
        rating.value,
        NoteValue::Json(serde_json::json!({"score": 3}))
    );
    assert_eq!(
        rating.target.as_deref(),
        Some(format!("note:{}", note.id).as_str())
    );

    let sessions = SessionStore::from(&store);
    let session_ids: Vec<_> = sessions
        .query()
        .iter()
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(session_ids.len(), 2);
    let session = session_ids
        .iter()
        .find(|s| s.id != FIXTURE_PUBLISHED_ID)
        .unwrap();
    assert_eq!(session.attrs.native_id(), "fixture-1");
    assert_eq!(session.attrs.content_format, "fake-lines 1");
    assert_eq!(session.attrs.driver, "fake 0.1");
    assert_eq!(
        session.attrs.summary.title.as_deref(),
        Some("Fixture session")
    );
    let content = sessions.content(&session.commit_sha);
    assert_eq!(content.paths().unwrap(), ["session.jsonl"]);
    let mut bytes = String::new();
    content
        .open("session.jsonl")
        .unwrap()
        .read_to_string(&mut bytes)
        .unwrap();
    assert_eq!(bytes, SESSION_CONTENT);

    let datasets = DatasetStore::from(&store);
    let dataset_list: Vec<_> = datasets.iter().unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(dataset_list.len(), 1);
    let dataset = &dataset_list[0];
    assert_eq!(
        dataset.origin,
        Some(DatasetOrigin::Scan(FIXTURE_SCAN_ID.into()))
    );
    let members = datasets.sessions(&dataset.id).unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].id, session.id);

    let attachments = AttachmentStore::from(&store);
    let attachment_list: Vec<_> = attachments.iter().unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(attachment_list.len(), 1);
    let attachment = &attachment_list[0];
    assert_eq!(attachment.attrs.name.as_deref(), Some("fixture-attachment"));
    assert_eq!(
        attachment.attrs.targets,
        [format!("session:{}", session.id)]
    );
    let files = attachments.files(&attachment.commit_sha).unwrap();
    let names: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(names, ["CLAUDE.md", "settings.json"]);
    assert_eq!(
        attachments
            .read_file(&attachment.commit_sha, "CLAUDE.md")
            .unwrap(),
        Some(b"rules\n".to_vec())
    );

    let issues = IssueStore::from(&store);
    let issue = issues.live_under_key("fixture/issue").unwrap().unwrap();
    assert_eq!(issue.title, "Fixture issue");
    assert_eq!(issue.status, IssueStatus::Open);
    assert_eq!(issue.description.as_deref(), Some("A description.\n"));
    assert_eq!(issue.evidence.len(), 1);
    assert_eq!(store.read_header(&issue.evidence[0]).unwrap().id, note.id);
    let events: Vec<&str> = issue.changes.iter().map(|c| c.event.as_str()).collect();
    assert_eq!(events, ["create", "comment", "status"]);
    assert_eq!(issues.iter().unwrap().count(), 1);
    // The issue's key and the named attachment's default key
    let keys = KeyStore::from(&store).list().unwrap();
    assert_eq!(keys.len(), 2);
    let issue_key = keys.iter().find(|k| k.type_name == "issue").unwrap();
    assert_eq!(issue_key.key, "fixture/issue");
    assert_eq!(issue_key.id, issue.id);
    assert_eq!(
        keys.iter().filter(|k| k.type_name == "attachment").count(),
        1
    );

    let scans = ScanStore::from(&store);
    let scan = scans.get(FIXTURE_SCAN_ID).unwrap();
    assert_eq!(scan.content.attrs.runtime, "gage fixture");
    assert_eq!(scan.content.tasks.len(), 1);
    assert_eq!(scan.content.tasks[0].attrs.status, TaskStatus::Completed);
    assert_eq!(scan.content.notes.len(), 1);
    assert_eq!(
        store.read_header(&scan.content.notes[0]).unwrap().id,
        note.id
    );
    assert_eq!(
        scan.content.dataset.as_deref(),
        Some(dataset.commit_sha.as_str())
    );
    assert_eq!(scan.content.watermarks.len(), 1);
    assert_eq!(scan.content.watermarks[0].oid, session.id);
    assert_eq!(scan.content.watermarks[0].work_id, "fixture:run:1");

    let published = sessions.get(FIXTURE_PUBLISHED_ID).unwrap();
    assert_eq!(
        published.attrs.origin,
        format!("session:{}@{}", session.id, session.commit_sha)
    );
    assert_eq!(
        published.attrs.publish,
        Some(PublishAttrs {
            filters: vec![PublishFilter {
                name: "secret".into(),
                version: Some("1.0.0".into()),
                generation: None,
            }],
        })
    );
    let shares = ShareStore::from(&store);
    let share_list: Vec<_> = shares.iter().unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(share_list.len(), 1);
    let share = &share_list[0];
    assert_eq!(
        share.attrs,
        ShareAttrs {
            description: Some("Fixture share.".into()),
            filters: vec!["secret >=1".into()],
        }
    );
    let members = shares.sessions(&share.id).unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].id, FIXTURE_PUBLISHED_ID);
    assert_eq!(scan.content.watermarks[0].version, session.commit_sha);
    assert_eq!(scan.content.watermarks[0].mark, 1);
    assert_eq!(scan.content.logs, ["out"]);
}
