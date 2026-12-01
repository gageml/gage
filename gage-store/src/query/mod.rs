//! DataFusion table providers bound to the Gage store: one per
//! object type the query surface exposes, and one per link file. The
//! store owns these because it knows the layout and plans every read;
//! gage-query names and registers them.
//!
//! Two kinds of provider. `session` and `note` plan their reads
//! against the index and open objects only for projected columns.
//! `dataset`, `share`, `attachment`, `scan`, `scan_log`, `scan_task`,
//! `scan_task_agent`, `issue`, `issue_event`, `tag`, and the link tables build one batch
//! under the store lock through [`batch::BatchTable`], which is enough
//! until an index serves them.

mod attachment;
mod batch;
mod dataset;
mod issue;
mod issue_report;
mod key;
mod links;
mod note;
mod note_doc;
mod related_issue;
mod scan;
mod scan_log;
mod scan_scope;
mod scan_task;
mod session;
mod share;
mod tag;
mod watermark;

pub use attachment::{attachment_file_table, attachment_table};
pub use dataset::dataset_table;
pub use issue::{issue_event_table, issue_table};
pub use issue_report::issue_report_fn;
pub use key::object_key_table;
pub use links::{LinkKind, link_table};
pub use note::StoredNoteTable;
pub use note_doc::note_doc_table;
pub use related_issue::related_issue_fn;
pub use scan::scan_table;
pub use scan_log::scan_log_table;
pub use scan_scope::{ScanSource, ScopedIssue, ScopedNote, scan_scope_tables};
pub use scan_task::{scan_task_agent_table, scan_task_table};
pub use session::StoredSessionTable;
pub use share::share_table;
pub use tag::tag_table;
pub use watermark::scan_watermark_table;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use datafusion::arrow::array::{Array, StringArray};
    use datafusion::datasource::TableProvider;
    use datafusion::prelude::SessionContext;
    use gage_core::uuid::new_uuid;

    use super::{
        StoredNoteTable, StoredSessionTable, attachment_table, dataset_table, issue_table,
        scan_table, share_table,
    };
    use crate::session::tests::{FakeDriver, fake};
    use crate::test_support::{open_store, reopen, without_site};
    use crate::{
        AttachmentSpec, AttachmentStore, DatasetStore, IssueInput, IssueStatus, IssueStore,
        NoteInput, NoteStore, NoteValue, ScanStore, SessionStore, ShareAttrs, ShareStore, Store,
    };

    const SITE: &str = "ada@engine";

    /// The `site` column of `table` by object id, over a store where
    /// `create` made two objects at [`SITE`] and the second was then
    /// rewritten as a build from before sites were recorded wrote it.
    async fn sites_of(
        create: impl Fn(&Store, &Path, &str) -> String,
        table: impl FnOnce(Arc<Mutex<Store>>) -> Arc<dyn TableProvider>,
    ) -> (HashMap<String, Option<String>>, String, String) {
        let tmp = tempfile::tempdir().unwrap();
        let (mut store, _fsck) = open_store(tmp.path());
        store.set_site_for_test(Some(SITE));
        let sited = create(&store, tmp.path(), "sited");
        let old = create(&store, tmp.path(), "old");
        without_site(&store, &old);
        let store = reopen(store);

        let ctx = SessionContext::new();
        ctx.register_table("t", table(Arc::new(Mutex::new(store))))
            .unwrap();
        let batches = ctx
            .sql("SELECT id, site FROM t")
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        let mut sites = HashMap::new();
        for batch in &batches {
            let column = |i: usize| {
                batch
                    .column(i)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
            };
            let (ids, site) = (column(0), column(1));
            for row in 0..batch.num_rows() {
                sites.insert(
                    ids.value(row).to_string(),
                    site.is_valid(row).then(|| site.value(row).to_string()),
                );
            }
        }
        (sites, sited, old)
    }

    /// `site` is the site that created the object, and null for an
    /// object that records none.
    fn assert_sites((sites, sited, old): (HashMap<String, Option<String>>, String, String)) {
        assert_eq!(
            sites,
            HashMap::from([(sited, Some(SITE.to_string())), (old, None)])
        );
    }

    #[tokio::test]
    async fn session_table_serves_the_site() {
        let create = |store: &Store, _: &Path, name: &str| {
            SessionStore::from(store)
                .add(&FakeDriver, &mut fake(name, &[("session.jsonl", "{}\n")]))
                .unwrap()
                .id
        };
        assert_sites(sites_of(create, |store| Arc::new(StoredSessionTable::new(store))).await);
    }

    #[tokio::test]
    async fn note_table_serves_the_site() {
        let create = |store: &Store, _: &Path, name: &str| {
            NoteStore::from(store)
                .create(NoteInput {
                    name,
                    value: NoteValue::Text("v".into()),
                    author: "user:test",
                    target: None,
                    metadata: None,
                    work_id: None,
                    key: None,
                })
                .unwrap()
        };
        assert_sites(sites_of(create, |store| Arc::new(StoredNoteTable::new(store))).await);
    }

    #[tokio::test]
    async fn issue_table_serves_the_site() {
        let create = |store: &Store, _: &Path, name: &str| {
            IssueStore::from(store)
                .create(IssueInput {
                    name,
                    title: "Something is off",
                    description: None,
                    author: "user:test",
                    status: IssueStatus::Open,
                    evidence: &[],
                    key: None,
                })
                .unwrap()
        };
        assert_sites(sites_of(create, issue_table).await);
    }

    #[tokio::test]
    async fn scan_table_serves_the_site() {
        let create = |store: &Store, root: &Path, _: &str| {
            let id = new_uuid();
            let scan = root.join(&id).join("scan");
            fs::create_dir_all(&scan).unwrap();
            fs::write(
                scan.join("attrs.json"),
                r#"{"runtime":"gage test","started":1000,"stopped":1500,"canceled":false,"tasks":{"total":0,"completed":0,"failed":0}}"#,
            )
            .unwrap();
            ScanStore::from(store)
                .create_from_dir(&root.join(&id))
                .unwrap();
            id
        };
        assert_sites(sites_of(create, scan_table).await);
    }

    #[tokio::test]
    async fn dataset_table_serves_the_site() {
        let create = |store: &Store, _: &Path, _: &str| DatasetStore::from(store).create().unwrap();
        assert_sites(sites_of(create, dataset_table).await);
    }

    #[tokio::test]
    async fn attachment_table_serves_the_site() {
        let create = |store: &Store, root: &Path, name: &str| {
            let root = root.join(name);
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("notes.md"), name).unwrap();
            AttachmentStore::from(store)
                .add(&AttachmentSpec {
                    name: Some(name),
                    key: Some(name),
                    targets: &[],
                    root: &root,
                    includes: &["**".to_string()],
                    excludes: &[],
                })
                .unwrap()
                .id
        };
        assert_sites(sites_of(create, attachment_table).await);
    }

    #[tokio::test]
    async fn share_table_serves_the_site() {
        let create = |store: &Store, _: &Path, name: &str| {
            let attrs = ShareAttrs {
                description: Some(name.to_string()),
                filters: Vec::new(),
            };
            ShareStore::from(store).create(&attrs, &[]).unwrap()
        };
        assert_sites(sites_of(create, share_table).await);
    }
}
