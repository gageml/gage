//! Dataset objects: `gage::dataset 1`, reached through [`DatasetStore`].
//!
//! Content is a `sessions.link` file listing the commit SHA of each
//! member session in insertion order; the position in that file is the
//! session number used by dataset session commands. An optional
//! `attachments.link` lists the commit SHA of each linked attachment
//! the same way. Every listed SHA is a commit parent, so pushing a
//! dataset carries its members along. Session and attachment content
//! lives in [`gage::session`](crate::session) and
//! [`gage::attachment`](crate::attachment) objects; the dataset does
//! not copy it. Tree construction, commit parents, and edits are the
//! generic object model's job; see [`crate::object`].

use std::fmt;
use std::str::FromStr;

use gage_core::uuid::new_uuid;
use gage_session::{ContentSource, Driver, NativeSession};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::attachment::{AttachmentRecord, AttachmentStore};
use crate::content::GitContentSource;
use crate::index::{ObjectQuery, Order, SelectedTip};
use crate::object::{EditOutcome, Object, ObjectTree, recognized_as, require_type};
use crate::session::{SessionAddOutcome, SessionOutcome, SessionRecord, SessionStore};
use crate::share::ShareStore;
use crate::{Store, StoreError};

pub const OBJECT_TYPE: &str = "gage::dataset";
pub(crate) const OBJECT_VERSION: &str = "1";
/// Datasets declare no indexed attributes.
pub(crate) const INDEXED_ATTRS: &[&str] = &[];
pub(crate) const SESSIONS_LINK: &str = "sessions.link";
pub(crate) const ATTACHMENTS_LINK: &str = "attachments.link";
/// The files this type writes beside `attrs.json`. An edit keeps a
/// file under any other name.
pub(crate) const CONTENT_FILES: &[&str] = &[SESSIONS_LINK, ATTACHMENTS_LINK];

/// Dataset operations over an opened store.
pub struct DatasetStore<'a> {
    store: &'a Store,
    max_session_bytes: Option<u64>,
}

impl<'a> From<&'a Store> for DatasetStore<'a> {
    fn from(store: &'a Store) -> Self {
        DatasetStore {
            store,
            max_session_bytes: None,
        }
    }
}

/// A dataset summary row for the list view.
#[derive(Debug, PartialEq, Eq)]
pub struct DatasetRecord {
    pub id: String,
    /// The dataset's current commit
    pub commit_sha: String,
    pub created_ms: i64,
    /// What created the dataset; `None` for one a user built
    pub origin: Option<DatasetOrigin>,
    /// Member sessions listed in `sessions.link`
    pub session_count: usize,
    /// Attachments listed in `attachments.link`
    pub attachment_count: usize,
}

/// Summary of one member session in a dataset, for list views.
#[derive(Debug, PartialEq, Eq)]
pub struct DatasetSessionSummary {
    pub session_num: u32,
    /// Native session id.
    pub native_id: String,
    /// Harness family (`attrs.session_type`, e.g. `"claude"`).
    pub session_type: String,
    /// The size in bytes of the native artifact, as the driver
    /// reported it
    pub native_size: u64,
}

/// Outcome of adding one session to a dataset.
#[derive(Debug, PartialEq, Eq)]
pub struct DatasetSessionAddOutcome {
    /// Position in `sessions.link` after the operation.
    pub session_num: u32,
    /// Gage object id of the session.
    pub id: String,
    pub outcome: SessionOutcome,
}

/// One step of a [`DatasetStore::sessions_add_with_progress`], as
/// it happens.
#[derive(Debug)]
pub enum AddStep<'a> {
    /// The session at `index` of the specs is about to be written
    Starting { index: usize, native_id: &'a str },
    /// A session was written and placed as a member
    Added(&'a DatasetSessionAddOutcome),
}

/// Outcome of unlinking one session from a dataset.
#[derive(Debug, PartialEq, Eq)]
pub struct DatasetSessionUnlinkOutcome {
    /// Position in `sessions.link` before the operation.
    pub session_num: u32,
    /// Gage object id of the session.
    pub id: String,
    /// Native session id, read from the member commit.
    pub native_id: String,
}

/// The current members of one dataset that belong to a queried set of
/// sessions, in member order.
#[derive(Debug, PartialEq, Eq)]
pub struct DatasetMembers {
    pub dataset_id: String,
    pub session_ids: Vec<String>,
}

/// Outcome of linking one attachment to a dataset.
#[derive(Debug, PartialEq, Eq)]
pub struct DatasetAttachmentLinkOutcome {
    pub id: String,
    /// The attachment's name, or its short id when unnamed
    pub label: String,
    pub outcome: AttachmentLinkOutcome,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AttachmentLinkOutcome {
    /// The attachment was not linked before
    Linked,
    /// The link advanced to a newer commit of the attachment
    Updated,
    /// The link already named the attachment's current commit
    Unchanged,
}

/// Outcome of unlinking one attachment from a dataset.
#[derive(Debug, PartialEq, Eq)]
pub struct DatasetAttachmentUnlinkOutcome {
    pub id: String,
    /// The attachment's name, or its short id when unnamed
    pub label: String,
}

/// The current attachments of one dataset that belong to a queried
/// set, in link order.
#[derive(Debug, PartialEq, Eq)]
pub struct DatasetAttachments {
    pub dataset_id: String,
    pub attachment_ids: Vec<String>,
}

/// Outcome of deleting a dataset together with its member sessions.
#[derive(Debug, PartialEq, Eq)]
pub struct DatasetDeleted {
    pub dataset: String,
    /// Member sessions tombstoned, in member order
    pub removed: Vec<String>,
    /// Member sessions kept because another live dataset or share
    /// holds them
    pub kept: Vec<String>,
}

/// What created a dataset, recorded in `attrs.json` as `origin` in
/// Gage URL form. A dataset a user builds carries no origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatasetOrigin {
    /// Built by `gage scan` for the run with this scan id
    Scan(String),
}

impl fmt::Display for DatasetOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DatasetOrigin::Scan(id) => write!(f, "scan:{id}"),
        }
    }
}

impl FromStr for DatasetOrigin {
    type Err = StoreError;

    fn from_str(s: &str) -> Result<Self, StoreError> {
        match s.split_once(':') {
            Some(("scan", id)) if !id.is_empty() => Ok(DatasetOrigin::Scan(id.to_string())),
            _ => Err(StoreError::BadUrl(format!("dataset origin {s}"))),
        }
    }
}

/// The dataset's `attrs.json`. Written only when a field is set, so a
/// dataset without an origin has no `attrs.json` at all.
#[derive(Debug, Default, Serialize, Deserialize)]
struct DatasetAttrs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
}

/// One session to add to a dataset. The driver drives the serialization
/// via [`Driver::write_native`]; `session` supplies the native id,
/// type, and attributes.
pub struct SessionSpec<'a> {
    pub driver: &'a dyn Driver,
    pub session: &'a mut dyn NativeSession,
}

/// Opens the session at a native id for
/// [`DatasetStore::sessions_add_opening`]; `None` stops the add before
/// that session.
pub type SessionOpener<'a> =
    dyn FnMut(&str) -> Result<Option<Box<dyn NativeSession>>, StoreError> + 'a;

/// One step of a dataset add: writes the session at an index through
/// the given store, reporting its own [`AddStep::Starting`]. `None`
/// ends the add before that session.
type AddOne<'a> = dyn FnMut(
        usize,
        &SessionStore<'_>,
        &mut dyn FnMut(AddStep<'_>),
    ) -> Result<Option<SessionAddOutcome>, StoreError>
    + 'a;

impl DatasetStore<'_> {
    /// Cap the total content each session added through this store may
    /// write, as [`SessionStore::with_max_session_size`] does for a
    /// direct add. Applies to every session in a `sessions_add` call.
    pub fn with_max_session_size(mut self, max: u64) -> Self {
        self.max_session_bytes = Some(max);
        self
    }

    /// Create an empty dataset with no origin. Returns the new id.
    pub fn create(&self) -> Result<String, StoreError> {
        self.create_with_tree(&ObjectTree::default())
    }

    /// Create an empty dataset recording what created it. Returns the
    /// new id.
    pub fn create_with_origin(&self, origin: &DatasetOrigin) -> Result<String, StoreError> {
        let attrs = DatasetAttrs {
            origin: Some(origin.to_string()),
        };
        let tree = ObjectTree {
            attrs: Some(
                serde_json::to_value(&attrs)
                    .map_err(|e| StoreError::Parse(format!("dataset attrs encode: {e}")))?,
            ),
            ..ObjectTree::default()
        };
        self.create_with_tree(&tree)
    }

    fn create_with_tree(&self, tree: &ObjectTree) -> Result<String, StoreError> {
        let id = new_uuid();
        self.store
            .create(OBJECT_TYPE, OBJECT_VERSION, &id, tree, "dataset")?;
        Ok(id)
    }

    /// Every live dataset, newest created first, read lazily.
    pub fn iter(
        &self,
    ) -> Result<impl Iterator<Item = Result<DatasetRecord, StoreError>> + '_, StoreError> {
        self.query().iter()
    }

    /// Start a selection over datasets.
    pub fn query(&self) -> DatasetQuery<'_> {
        DatasetQuery {
            store: self.store,
            query: ObjectQuery::new(OBJECT_TYPE),
        }
    }

    /// Resolve a full id or unique prefix to the dataset's full id.
    pub fn resolve_id(&self, id_or_prefix: &str) -> Result<String, StoreError> {
        Ok(self.current(id_or_prefix)?.header.id)
    }

    /// Look up one dataset by full id or unique prefix.
    ///
    /// Returns [`StoreError::ObjectNotFound`] when no object matches,
    /// [`StoreError::AmbiguousId`] when more than one does, and
    /// [`StoreError::WrongType`] when the match is not a dataset.
    pub fn get(&self, id_or_prefix: &str) -> Result<DatasetRecord, StoreError> {
        record(&self.current(id_or_prefix)?)
    }

    /// Read the dataset at the given commit SHA, which need not be the
    /// dataset's current commit.
    pub fn at_commit(&self, commit_sha: &str) -> Result<DatasetRecord, StoreError> {
        let object = self.store.read_object(commit_sha)?;
        require_type(&object, OBJECT_TYPE)?;
        record(&object)
    }

    /// Delete a dataset by writing a parentless tombstone commit. The
    /// member sessions and the scans that reference the dataset stay.
    /// Returns the resolved id.
    pub fn delete(&self, id_or_prefix: &str) -> Result<String, StoreError> {
        let object = self.current(id_or_prefix)?;
        self.store.delete(&object, "dataset delete")?;
        Ok(object.header.id)
    }

    /// Delete a dataset and the member sessions no other live dataset
    /// or share holds. A member held elsewhere is kept and reported. A
    /// member removed since the dataset linked it is skipped. The
    /// sessions go first, so a failure among them leaves the dataset
    /// in place.
    pub fn delete_cascade(&self, id_or_prefix: &str) -> Result<DatasetDeleted, StoreError> {
        let object = self.current(id_or_prefix)?;
        let mut member_ids: Vec<String> = Vec::new();
        for sha in members(&object) {
            member_ids.push(self.store.read_header(&sha)?.id);
        }
        let mut held_elsewhere: Vec<String> = self
            .containing(&member_ids)?
            .into_iter()
            .filter(|m| m.dataset_id != object.header.id)
            .flat_map(|m| m.session_ids)
            .collect();
        held_elsewhere.extend(
            ShareStore::from(self.store)
                .containing(&member_ids)?
                .into_iter()
                .flat_map(|m| m.session_ids),
        );

        let mut deleted = DatasetDeleted {
            dataset: object.header.id.clone(),
            removed: Vec::new(),
            kept: Vec::new(),
        };
        let sessions = SessionStore::from(self.store);
        for id in member_ids {
            if held_elsewhere.contains(&id) {
                deleted.kept.push(id);
                continue;
            }
            match sessions.get(&id) {
                Ok(record) => {
                    sessions.tombstone(&record)?;
                    deleted.removed.push(id);
                }
                // Already removed since the dataset linked it
                Err(StoreError::ObjectDeleted(_)) => {}
                Err(e) => return Err(e),
            }
        }
        self.store.delete(&object, "dataset delete")?;
        Ok(deleted)
    }

    fn current(&self, id_or_prefix: &str) -> Result<Object, StoreError> {
        self.store.resolve_typed(id_or_prefix, OBJECT_TYPE)
    }

    /// Read a member session's metadata, resolving `session_ref` as
    /// either a decimal `<n>` or a native session id.
    /// Build a [`ContentSource`] backed by git for the session at
    /// position `session_num` in the given dataset.
    pub fn session_content(
        &self,
        dataset_id: &str,
        session_num: u32,
    ) -> Result<Box<dyn ContentSource>, StoreError> {
        let members = members(&self.current(dataset_id)?);
        if session_num == 0 || (session_num as usize) > members.len() {
            return Err(StoreError::SessionNotFound(session_num.to_string()));
        }
        let session_commit = members
            .get((session_num - 1) as usize)
            .expect("bounds checked above")
            .clone();
        Ok(Box::new(GitContentSource::new(
            self.store.path().to_path_buf(),
            session_commit,
        )))
    }

    /// List sessions in the given dataset, ordered by ascending
    /// `session_num`.
    pub fn sessions_list(
        &self,
        dataset_id: &str,
    ) -> Result<Vec<DatasetSessionSummary>, StoreError> {
        Ok(self
            .sessions(dataset_id)?
            .into_iter()
            .enumerate()
            .map(|(idx, record)| DatasetSessionSummary {
                session_num: (idx + 1) as u32,
                native_id: record.attrs.native_id().to_string(),
                session_type: record.attrs.session_type,
                native_size: record.attrs.native_size,
            })
            .collect())
    }

    /// The member sessions of a dataset in member order, each read at
    /// the commit the dataset links, which is the version a scan of
    /// the dataset reads.
    pub fn sessions(&self, dataset_id: &str) -> Result<Vec<SessionRecord>, StoreError> {
        self.read_members(&self.current(dataset_id)?)
    }

    /// The member sessions of the dataset at the given commit, which
    /// need not be the dataset's current commit, in member order. A
    /// scan reads its dataset this way.
    pub fn sessions_at(&self, commit_sha: &str) -> Result<Vec<SessionRecord>, StoreError> {
        let object = self.store.read_object(commit_sha)?;
        require_type(&object, OBJECT_TYPE)?;
        self.read_members(&object)
    }

    fn read_members(&self, dataset: &Object) -> Result<Vec<SessionRecord>, StoreError> {
        let sessions = SessionStore::from(self.store);
        members(dataset)
            .iter()
            .map(|sha| sessions.at_commit(sha))
            .collect()
    }

    /// The attachments a dataset links, in link order, each read at
    /// the commit the dataset links.
    pub fn attachments(&self, dataset_id: &str) -> Result<Vec<AttachmentRecord>, StoreError> {
        self.read_attachments(&self.current(dataset_id)?)
    }

    /// The attachments of the dataset at the given commit, which need
    /// not be the dataset's current commit, in link order. A scan
    /// reads its dataset this way.
    pub fn attachments_at(&self, commit_sha: &str) -> Result<Vec<AttachmentRecord>, StoreError> {
        let object = self.store.read_object(commit_sha)?;
        require_type(&object, OBJECT_TYPE)?;
        self.read_attachments(&object)
    }

    fn read_attachments(&self, dataset: &Object) -> Result<Vec<AttachmentRecord>, StoreError> {
        let attachments = AttachmentStore::from(self.store);
        linked_attachments(dataset)
            .iter()
            .map(|sha| attachments.at_commit(sha))
            .collect()
    }

    /// Link stored attachments to the given dataset in a single
    /// commit. Each id or prefix resolves to a live attachment whose
    /// current commit takes its slot: a new slot is
    /// [`AttachmentLinkOutcome::Linked`], an existing slot advanced to
    /// a newer commit is [`AttachmentLinkOutcome::Updated`], and a
    /// slot already at the current commit is
    /// [`AttachmentLinkOutcome::Unchanged`]. When no SHA changes, no
    /// dataset commit is written.
    pub fn attachments_link(
        &self,
        dataset_id: &str,
        ids: &[String],
    ) -> Result<Vec<DatasetAttachmentLinkOutcome>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let dataset = self.current(dataset_id)?;
        let mut linked = linked_attachments(&dataset);
        let mut linked_ids: Vec<String> = Vec::with_capacity(linked.len());
        for sha in &linked {
            linked_ids.push(self.store.read_header(sha)?.id);
        }

        let attachments = AttachmentStore::from(self.store);
        let mut outcomes: Vec<DatasetAttachmentLinkOutcome> = Vec::with_capacity(ids.len());
        for id_or_prefix in ids {
            let record = attachments.get(id_or_prefix)?;
            let outcome = match linked_ids
                .iter()
                .position(|m| m == &record.id)
                .and_then(|idx| linked.get(idx))
            {
                Some(sha) if *sha == record.commit_sha => AttachmentLinkOutcome::Unchanged,
                Some(_) => AttachmentLinkOutcome::Updated,
                None => AttachmentLinkOutcome::Linked,
            };
            let label = record.label().to_string();
            place_member(&mut linked, &mut linked_ids, &record.id, record.commit_sha);
            outcomes.push(DatasetAttachmentLinkOutcome {
                id: record.id,
                label,
                outcome,
            });
        }
        let labels: Vec<&str> = outcomes
            .iter()
            .filter(|o| o.outcome != AttachmentLinkOutcome::Unchanged)
            .map(|o| o.label.as_str())
            .collect();
        let message = format!("attachments: link {}", labels.join(", "));
        self.write_attachments(&dataset, linked, &message)?;
        Ok(outcomes)
    }

    /// Unlink attachments from the given dataset in a single commit.
    /// Each id or prefix resolves to an attachment object, live or
    /// removed, that the dataset currently links; one that is not
    /// linked is [`StoreError::ObjectNotFound`] and nothing is
    /// written. The attachment objects are not touched.
    pub fn attachments_unlink(
        &self,
        dataset_id: &str,
        ids: &[String],
    ) -> Result<Vec<DatasetAttachmentUnlinkOutcome>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let dataset = self.current(dataset_id)?;
        let linked = linked_attachments(&dataset);
        let mut linked_ids: Vec<String> = Vec::with_capacity(linked.len());
        for sha in &linked {
            linked_ids.push(self.store.read_header(sha)?.id);
        }

        let attachments = AttachmentStore::from(self.store);
        let mut drop: Vec<usize> = Vec::with_capacity(ids.len());
        let mut outcomes: Vec<DatasetAttachmentUnlinkOutcome> = Vec::with_capacity(ids.len());
        for id_or_prefix in ids {
            let (id, _) = self.store.resolve_id(id_or_prefix)?;
            let idx = linked_ids
                .iter()
                .position(|m| *m == id)
                .ok_or_else(|| StoreError::ObjectNotFound(id_or_prefix.clone()))?;
            if drop.contains(&idx) {
                continue;
            }
            let sha = linked
                .get(idx)
                .expect("idx came from linked_ids, which parallels linked");
            let record = attachments.at_commit(sha)?;
            drop.push(idx);
            outcomes.push(DatasetAttachmentUnlinkOutcome {
                id,
                label: record.label().to_string(),
            });
        }

        let kept: Vec<String> = linked
            .into_iter()
            .enumerate()
            .filter(|(idx, _)| !drop.contains(idx))
            .map(|(_, sha)| sha)
            .collect();
        let labels: Vec<&str> = outcomes.iter().map(|o| o.label.as_str()).collect();
        let message = format!("attachments: unlink {}", labels.join(", "));
        self.write_attachments(&dataset, kept, &message)?;
        Ok(outcomes)
    }

    /// The datasets whose current attachments include any of
    /// `attachment_ids`, each with the subset it links in link order.
    /// Datasets linking none are omitted.
    pub fn containing_attachments(
        &self,
        attachment_ids: &[String],
    ) -> Result<Vec<DatasetAttachments>, StoreError> {
        let mut out = Vec::new();
        for tip in self.store.select(&ObjectQuery::new(OBJECT_TYPE))? {
            let dataset = self.store.read_object(&tip.sha)?;
            let mut held = Vec::new();
            for sha in linked_attachments(&dataset) {
                let id = self.store.read_header(&sha)?.id;
                if attachment_ids.contains(&id) && !held.contains(&id) {
                    held.push(id);
                }
            }
            if !held.is_empty() {
                out.push(DatasetAttachments {
                    dataset_id: dataset.header.id,
                    attachment_ids: held,
                });
            }
        }
        Ok(out)
    }

    /// Write `linked` as the dataset's `attachments.link` in one edit
    /// commit, keeping every other link file. Unchanged content writes
    /// nothing; an empty list drops the file.
    fn write_attachments(
        &self,
        dataset: &Object,
        linked: Vec<String>,
        message: &str,
    ) -> Result<(), StoreError> {
        let mut tree = ObjectTree {
            attrs: dataset.tree.attrs.clone(),
            links: dataset.tree.links.clone(),
            ..ObjectTree::default()
        };
        if linked.is_empty() {
            tree.links.remove(ATTACHMENTS_LINK);
        } else {
            tree.links.insert(ATTACHMENTS_LINK.to_string(), linked);
        }
        match self.store.edit(dataset, &tree, message)? {
            EditOutcome::Unchanged | EditOutcome::Written(_) => Ok(()),
        }
    }

    /// Add or update one or more sessions in the given dataset in a
    /// single commit. Each spec is written as a session object
    /// (created, updated, or unchanged); the dataset's `sessions.link`
    /// file is rewritten to reference the resulting commit SHAs. When
    /// no member SHA changes, no dataset commit is written.
    pub fn sessions_add(
        &self,
        dataset_id: &str,
        specs: Vec<SessionSpec<'_>>,
    ) -> Result<Vec<DatasetSessionAddOutcome>, StoreError> {
        self.sessions_add_with_progress(dataset_id, specs, &mut |_| {})
    }

    /// [`Self::sessions_add`], reporting each session to `progress`
    /// as it is written: a [`AddStep::Starting`] before, with the
    /// session's position and native id, and an [`AddStep::Added`]
    /// after, with its outcome.
    pub fn sessions_add_with_progress(
        &self,
        dataset_id: &str,
        mut specs: Vec<SessionSpec<'_>>,
        progress: &mut dyn FnMut(AddStep<'_>),
    ) -> Result<Vec<DatasetSessionAddOutcome>, StoreError> {
        self.sessions_add_each(
            dataset_id,
            specs.len(),
            &mut |index, sessions, progress| {
                let spec = specs.get_mut(index).expect("index is below the spec count");
                progress(AddStep::Starting {
                    index,
                    native_id: spec.session.id(),
                });
                sessions.add(spec.driver, spec.session).map(Some)
            },
            progress,
        )
    }

    /// [`Self::sessions_add_with_progress`] for sessions `open` opens
    /// as the add reaches them, so a slow open shows under the same
    /// progress as the write. `open` returning `None` stops the add
    /// before that session; the members placed so far are committed
    /// and returned, and the caller sees the shortfall in the outcome
    /// count.
    pub fn sessions_add_opening(
        &self,
        dataset_id: &str,
        driver: &dyn Driver,
        native_ids: &[String],
        open: &mut SessionOpener<'_>,
        progress: &mut dyn FnMut(AddStep<'_>),
    ) -> Result<Vec<DatasetSessionAddOutcome>, StoreError> {
        self.sessions_add_each(
            dataset_id,
            native_ids.len(),
            &mut |index, sessions, progress| {
                let native_id = native_ids
                    .get(index)
                    .expect("index is below the native id count");
                progress(AddStep::Starting { index, native_id });
                match open(native_id)? {
                    Some(mut session) => sessions.add(driver, session.as_mut()).map(Some),
                    None => Ok(None),
                }
            },
            progress,
        )
    }

    /// Write `count` sessions through `add`, one call per index, and
    /// link the outcomes as members in one dataset commit.
    fn sessions_add_each(
        &self,
        dataset_id: &str,
        count: usize,
        add: &mut AddOne<'_>,
        progress: &mut dyn FnMut(AddStep<'_>),
    ) -> Result<Vec<DatasetSessionAddOutcome>, StoreError> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let dataset = self.current(dataset_id)?;
        let mut members = members(&dataset);

        // Object ids of existing members, so an update to a session
        // already in the dataset replaces its slot instead of appending.
        let mut member_ids: Vec<String> = Vec::with_capacity(members.len());
        for sha in &members {
            member_ids.push(self.store.read_object(sha)?.header.id);
        }

        let sessions = match self.max_session_bytes {
            Some(max) => SessionStore::from(self.store).with_max_session_size(max),
            None => SessionStore::from(self.store),
        };
        let mut outcomes: Vec<DatasetSessionAddOutcome> = Vec::with_capacity(count);
        for index in 0..count {
            let Some(SessionAddOutcome {
                id,
                commit_sha,
                outcome,
            }) = add(index, &sessions, progress)?
            else {
                break;
            };
            let session_num = place_member(&mut members, &mut member_ids, &id, commit_sha);
            outcomes.push(DatasetSessionAddOutcome {
                session_num,
                id,
                outcome,
            });
            progress(AddStep::Added(
                outcomes.last().expect("the outcome was just pushed"),
            ));
        }
        let message = format_session_commit_message(&outcomes);
        self.write_members(&dataset, members, &message)?;
        Ok(outcomes)
    }

    /// Link already-stored sessions as members of the given dataset in
    /// a single commit. Each id or prefix resolves to a live session
    /// whose current commit takes the member's slot: a new slot is
    /// [`SessionOutcome::Added`], an existing slot advanced to a newer
    /// commit is [`SessionOutcome::Updated`], and a slot already at the
    /// current commit is [`SessionOutcome::Unchanged`]. No session
    /// object is written. When no member SHA changes, no dataset commit
    /// is written.
    pub fn sessions_link(
        &self,
        dataset_id: &str,
        ids: &[String],
    ) -> Result<Vec<DatasetSessionAddOutcome>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let dataset = self.current(dataset_id)?;
        let mut members = members(&dataset);
        let mut member_ids: Vec<String> = Vec::with_capacity(members.len());
        for sha in &members {
            member_ids.push(self.store.read_object(sha)?.header.id);
        }

        let sessions = SessionStore::from(self.store);
        let mut outcomes: Vec<DatasetSessionAddOutcome> = Vec::with_capacity(ids.len());
        for id_or_prefix in ids {
            let record = sessions.get(id_or_prefix)?;
            let outcome = match member_ids
                .iter()
                .position(|m| m == &record.id)
                .and_then(|idx| members.get(idx))
            {
                Some(sha) if *sha == record.commit_sha => SessionOutcome::Unchanged,
                Some(_) => SessionOutcome::Updated,
                None => SessionOutcome::Added,
            };
            let session_num =
                place_member(&mut members, &mut member_ids, &record.id, record.commit_sha);
            outcomes.push(DatasetSessionAddOutcome {
                session_num,
                id: record.id,
                outcome,
            });
        }
        let message = format_session_commit_message(&outcomes);
        self.write_members(&dataset, members, &message)?;
        Ok(outcomes)
    }

    /// Link sessions at the given commits as members of the given
    /// dataset in a single commit. Each commit is a live session's,
    /// and need not be one this store holds a ref for: a session
    /// fetched from a remote is linked at the commit its tracking ref
    /// names. Outcomes are as on [`DatasetStore::sessions_link`], in
    /// `commits` order. A dataset linking a session the store holds
    /// only as fetched is withheld from push and backup.
    pub fn sessions_link_commits(
        &self,
        dataset_id: &str,
        commits: &[String],
    ) -> Result<Vec<DatasetSessionAddOutcome>, StoreError> {
        if commits.is_empty() {
            return Ok(Vec::new());
        }
        let dataset = self.current(dataset_id)?;
        let mut members = members(&dataset);
        let mut member_ids: Vec<String> = Vec::with_capacity(members.len());
        for sha in &members {
            member_ids.push(self.store.read_object(sha)?.header.id);
        }

        let sessions = SessionStore::from(self.store);
        let mut outcomes: Vec<DatasetSessionAddOutcome> = Vec::with_capacity(commits.len());
        for commit in commits {
            let header = self.store.read_header(commit)?;
            if header.is_tombstone() {
                return Err(StoreError::ObjectDeleted(header.id));
            }
            let record = sessions.at_commit(commit)?;
            let outcome = match member_ids
                .iter()
                .position(|m| m == &record.id)
                .and_then(|idx| members.get(idx))
            {
                Some(sha) if *sha == record.commit_sha => SessionOutcome::Unchanged,
                Some(_) => SessionOutcome::Updated,
                None => SessionOutcome::Added,
            };
            let session_num =
                place_member(&mut members, &mut member_ids, &record.id, record.commit_sha);
            outcomes.push(DatasetSessionAddOutcome {
                session_num,
                id: record.id,
                outcome,
            });
        }
        let message = format_session_commit_message(&outcomes);
        self.write_members(&dataset, members, &message)?;
        Ok(outcomes)
    }

    /// Unlink sessions from the given dataset in a single commit. Each
    /// id or prefix resolves to a session object, live or removed,
    /// that is a current member; a non-member is
    /// [`StoreError::SessionNotFound`] and nothing is written. Later
    /// members move up to fill the vacated positions. The session
    /// objects are not touched, and the previous dataset commit keeps
    /// the unlinked commits reachable.
    pub fn sessions_unlink(
        &self,
        dataset_id: &str,
        ids: &[String],
    ) -> Result<Vec<DatasetSessionUnlinkOutcome>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let dataset = self.current(dataset_id)?;
        let members = members(&dataset);
        let mut member_ids: Vec<String> = Vec::with_capacity(members.len());
        for sha in &members {
            member_ids.push(self.store.read_header(sha)?.id);
        }

        let sessions = SessionStore::from(self.store);
        let mut drop: Vec<usize> = Vec::with_capacity(ids.len());
        let mut outcomes: Vec<DatasetSessionUnlinkOutcome> = Vec::with_capacity(ids.len());
        for id_or_prefix in ids {
            let (id, _) = self.store.resolve_id(id_or_prefix)?;
            let idx = member_ids
                .iter()
                .position(|m| *m == id)
                .ok_or_else(|| StoreError::SessionNotFound(id_or_prefix.clone()))?;
            if drop.contains(&idx) {
                continue;
            }
            let sha = members
                .get(idx)
                .expect("idx came from member_ids, which parallels members");
            let record = sessions.at_commit(sha)?;
            drop.push(idx);
            outcomes.push(DatasetSessionUnlinkOutcome {
                session_num: (idx + 1) as u32,
                id,
                native_id: record.attrs.native_id().to_string(),
            });
        }

        let kept: Vec<String> = members
            .into_iter()
            .enumerate()
            .filter(|(idx, _)| !drop.contains(idx))
            .map(|(_, sha)| sha)
            .collect();
        let mut nums: Vec<u32> = outcomes.iter().map(|o| o.session_num).collect();
        nums.sort();
        let message = format!("sessions: remove {}", join_nums(&nums));
        self.write_members(&dataset, kept, &message)?;
        Ok(outcomes)
    }

    /// The datasets whose current members include any of
    /// `session_ids`, each with the subset it holds in member order.
    /// Datasets holding none are omitted.
    pub fn containing(&self, session_ids: &[String]) -> Result<Vec<DatasetMembers>, StoreError> {
        let mut out = Vec::new();
        for tip in self.store.select(&ObjectQuery::new(OBJECT_TYPE))? {
            let dataset = self.store.read_object(&tip.sha)?;
            let mut held = Vec::new();
            for sha in members(&dataset) {
                let id = self.store.read_header(&sha)?.id;
                if session_ids.contains(&id) && !held.contains(&id) {
                    held.push(id);
                }
            }
            if !held.is_empty() {
                out.push(DatasetMembers {
                    dataset_id: dataset.header.id,
                    session_ids: held,
                });
            }
        }
        Ok(out)
    }

    /// Write `members` as the dataset's `sessions.link` in one edit
    /// commit, keeping every other link file. Unchanged content writes
    /// nothing.
    fn write_members(
        &self,
        dataset: &Object,
        members: Vec<String>,
        message: &str,
    ) -> Result<(), StoreError> {
        let mut tree = ObjectTree {
            attrs: dataset.tree.attrs.clone(),
            links: dataset.tree.links.clone(),
            ..ObjectTree::default()
        };
        tree.links.insert(SESSIONS_LINK.to_string(), members);
        match self.store.edit(dataset, &tree, message)? {
            EditOutcome::Unchanged | EditOutcome::Written(_) => Ok(()),
        }
    }
}

/// Put `commit_sha` in the slot of member `id`, replacing the slot
/// when the session is already a member and appending otherwise.
/// `member_ids` parallels `members`. Returns the 1-based slot.
fn place_member(
    members: &mut Vec<String>,
    member_ids: &mut Vec<String>,
    id: &str,
    commit_sha: String,
) -> u32 {
    match member_ids.iter().position(|m| m == id) {
        Some(idx) => {
            *members
                .get_mut(idx)
                .expect("idx came from member_ids, which parallels members") = commit_sha;
            (idx + 1) as u32
        }
        None => {
            members.push(commit_sha);
            member_ids.push(id.to_string());
            members.len() as u32
        }
    }
}

/// A selection over datasets: an order and a limit. `iter` reads
/// matching datasets one at a time.
pub struct DatasetQuery<'a> {
    store: &'a Store,
    query: ObjectQuery,
}

impl<'a> DatasetQuery<'a> {
    pub fn order(mut self, order: Order) -> Self {
        self.query.order = order;
        self
    }

    pub fn limit(mut self, limit: usize) -> Self {
        self.query.limit = Some(limit);
        self
    }

    /// The number of datasets the selection matches, ignoring any
    /// limit. Served by the index; no object is read.
    pub fn count(&self) -> Result<usize, StoreError> {
        let unlimited = ObjectQuery {
            limit: None,
            ..self.query.clone()
        };
        Ok(self.store.select(&unlimited)?.len())
    }

    /// The matching tips, in query order, without reading any object.
    pub fn tips(self) -> Result<Vec<SelectedTip>, StoreError> {
        self.store.select(&self.query)
    }

    /// Run the selection.
    pub fn iter(
        self,
    ) -> Result<impl Iterator<Item = Result<DatasetRecord, StoreError>> + 'a, StoreError> {
        let store = self.store;
        let tips = store.select(&self.query)?;
        Ok(tips
            .into_iter()
            .map(move |tip| record(&store.read_object(&tip.sha)?)))
    }
}

fn record(object: &Object) -> Result<DatasetRecord, StoreError> {
    let created_ms = object.header.created_ms.ok_or_else(|| {
        StoreError::Parse(format!("dataset {}: missing created", object.header.id))
    })?;
    Ok(DatasetRecord {
        id: object.header.id.clone(),
        commit_sha: object.commit_sha.clone(),
        created_ms,
        origin: origin(object)?,
        session_count: members(object).len(),
        attachment_count: linked_attachments(object).len(),
    })
}

/// `value` reduced to the members `DatasetAttrs` names.
pub(crate) fn recognized_attrs(value: &JsonValue) -> Option<JsonValue> {
    recognized_as::<DatasetAttrs>(value)
}

fn origin(object: &Object) -> Result<Option<DatasetOrigin>, StoreError> {
    let Some(value) = &object.tree.attrs else {
        return Ok(None);
    };
    let attrs: DatasetAttrs = serde_json::from_value(value.clone())
        .map_err(|e| StoreError::Parse(format!("dataset attrs {}: {e}", object.commit_sha)))?;
    attrs.origin.as_deref().map(str::parse).transpose()
}

fn members(object: &Object) -> Vec<String> {
    object
        .tree
        .links
        .get(SESSIONS_LINK)
        .cloned()
        .unwrap_or_default()
}

fn linked_attachments(object: &Object) -> Vec<String> {
    object
        .tree
        .links
        .get(ATTACHMENTS_LINK)
        .cloned()
        .unwrap_or_default()
}

fn format_session_commit_message(outcomes: &[DatasetSessionAddOutcome]) -> String {
    let mut added: Vec<u32> = Vec::new();
    let mut updated: Vec<u32> = Vec::new();
    for o in outcomes {
        match o.outcome {
            SessionOutcome::Added => added.push(o.session_num),
            SessionOutcome::Updated => updated.push(o.session_num),
            SessionOutcome::Unchanged | SessionOutcome::Older => {}
        }
    }
    added.sort();
    updated.sort();
    let mut parts: Vec<String> = Vec::new();
    if !added.is_empty() {
        parts.push(format!("add {}", join_nums(&added)));
    }
    if !updated.is_empty() {
        parts.push(format!("update {}", join_nums(&updated)));
    }
    if parts.is_empty() {
        return "sessions: <none>".to_string();
    }
    format!("sessions: {}", parts.join("; "))
}

fn join_nums(nums: &[u32]) -> String {
    nums.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{git_in, run};
    use crate::object::object_ref;
    use crate::test_support::{init_for_test, open, open_store};
    use crate::{NoteInput, NoteStore, NoteValue, RemoteStore, Repository, TagStore};
    use gage_session::{
        ContentSink, DriverError, SessionAttrs, Source, SourceOptions, StoredSession,
        WrittenContent,
    };
    use std::any::Any;
    use std::io::{Cursor, Write as _};
    use std::slice;
    use std::time::SystemTime;

    struct FakeSession {
        id: String,
        source: String,
        files: Vec<(String, String)>,
        attrs: FakeAttrs,
    }

    #[derive(Clone)]
    struct FakeAttrs {
        size: u64,
    }

    impl SessionAttrs for FakeAttrs {
        fn native_mtime(&self) -> SystemTime {
            SystemTime::UNIX_EPOCH
        }
        fn native_size(&self) -> u64 {
            self.size
        }
        fn is_empty(&self) -> Option<bool> {
            Some(false)
        }
        fn project_name(&self) -> Option<&str> {
            None
        }
        fn title(&self) -> Option<&str> {
            None
        }
        fn model(&self) -> Option<&str> {
            None
        }
        fn message_count(&self) -> Option<u64> {
            None
        }
        fn line_count(&self) -> Option<u64> {
            None
        }
    }

    impl NativeSession for FakeSession {
        fn id(&self) -> &str {
            &self.id
        }

        fn session_type(&self) -> &str {
            "fake"
        }

        fn source(&self) -> &str {
            &self.source
        }

        fn attrs(&self) -> &dyn SessionAttrs {
            &self.attrs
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
            for (path, content) in &fake.files {
                let mut w = sink.create(path).map_err(DriverError::Io)?;
                w.write_all(content.as_bytes()).map_err(DriverError::Io)?;
            }
            Ok(WrittenContent::new(
                "fake-lines 1".to_string(),
                1,
                Box::new(fake.attrs.clone()),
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

    fn fake(id: &str, content: &str) -> FakeSession {
        fake_files(id, &[("session.jsonl", content)])
    }

    fn fake_files(id: &str, files: &[(&str, &str)]) -> FakeSession {
        let entries: Vec<(String, String)> = files
            .iter()
            .map(|(p, c)| (p.to_string(), c.to_string()))
            .collect();
        let size = entries.iter().map(|(_, c)| c.len() as u64).sum();
        FakeSession {
            id: id.to_string(),
            source: format!("fake:{id}"),
            files: entries,
            attrs: FakeAttrs { size },
        }
    }

    fn add(
        store: &Store,
        dataset: &str,
        sessions: &mut [FakeSession],
    ) -> Vec<DatasetSessionAddOutcome> {
        let driver = FakeDriver;
        let specs = sessions
            .iter_mut()
            .map(|s| SessionSpec {
                driver: &driver,
                session: s,
            })
            .collect();
        DatasetStore::from(store)
            .sessions_add(dataset, specs)
            .unwrap()
    }

    // Silence unused-import warning; Cursor is used in the store's own
    // tests, not here.
    #[allow(dead_code)]
    const _: fn() = || {
        let _ = Cursor::new(Vec::<u8>::new());
    };

    fn rev_parse(store: &Store, id: &str) -> String {
        store.rev_parse(&object_ref(id)).unwrap().unwrap()
    }

    fn note(store: &Store) -> String {
        NoteStore::from(store)
            .create(NoteInput {
                name: "n",
                value: NoteValue::Text("v".into()),
                author: "user:test",
                target: None,
                metadata: None,
                work_id: None,
                key: None,
            })
            .unwrap()
    }

    #[test]
    fn create_writes_ref_and_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());

        let id = DatasetStore::from(&store).create().unwrap();
        assert_eq!(id.len(), 26);

        let ref_path = object_ref(&id);
        let listing = run(git_in(store.path(), ["ls-tree", "--name-only", &ref_path])).unwrap();
        assert_eq!(
            listing.lines().collect::<Vec<_>>(),
            vec!["created", "id", "modified", "site", "type"]
        );
        let type_content = run(git_in(
            store.path(),
            ["cat-file", "-p", &format!("{ref_path}:type")],
        ))
        .unwrap();
        assert_eq!(type_content, "gage::dataset 1\n");
        let id_content = run(git_in(
            store.path(),
            ["cat-file", "-p", &format!("{ref_path}:id")],
        ))
        .unwrap();
        assert_eq!(id_content, format!("{id}\n"));
    }

    #[test]
    fn list_reports_datasets_only() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);

        let a = datasets.create().unwrap();
        let b = datasets.create().unwrap();
        note(&store);

        let records: Vec<DatasetRecord> =
            datasets.iter().unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(records.len(), 2);
        let ids: Vec<&str> = records.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&a.as_str()));
        assert!(ids.contains(&b.as_str()));
        for r in &records {
            assert!(r.created_ms > 0);
            assert_eq!(r.session_count, 0);
        }
    }

    #[test]
    fn iter_of_empty_store_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        assert_eq!(DatasetStore::from(&store).iter().unwrap().count(), 0);
        assert_eq!(DatasetStore::from(&store).query().count().unwrap(), 0);
    }

    #[test]
    fn count_ignores_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        for _ in 0..3 {
            datasets.create().unwrap();
        }
        note(&store);

        let query = datasets.query().limit(1);
        assert_eq!(query.count().unwrap(), 3);
        assert_eq!(query.iter().unwrap().count(), 1);
    }

    #[test]
    fn resolve_id_rejects_other_types() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let note = note(&store);
        assert!(matches!(
            DatasetStore::from(&store).resolve_id(&note).unwrap_err(),
            StoreError::WrongType { actual, .. } if actual == "gage::note"
        ));
    }

    #[test]
    fn create_has_no_origin_and_no_attrs() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);

        let id = datasets.create().unwrap();
        assert_eq!(datasets.get(&id).unwrap().origin, None);
        let listing = run(git_in(
            store.path(),
            ["ls-tree", "--name-only", &object_ref(&id)],
        ))
        .unwrap();
        assert!(!listing.contains("attrs.json"), "{listing}");
    }

    #[test]
    fn create_with_origin_records_scan_and_edits_keep_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let origin = DatasetOrigin::Scan("01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string());

        let id = datasets.create_with_origin(&origin).unwrap();
        assert_eq!(datasets.get(&id).unwrap().origin, Some(origin.clone()));
        let attrs = run(git_in(
            store.path(),
            ["cat-file", "-p", &format!("{}:attrs.json", object_ref(&id))],
        ))
        .unwrap();
        assert_eq!(
            attrs.trim(),
            "{\"origin\":\"scan:01ARZ3NDEKTSV4RRFFQ69G5FAV\"}"
        );

        // A member edit rewrites the tree and must carry the attrs
        add(&store, &id, &mut [fake("s1", "a\n")]);
        let record = datasets.get(&id).unwrap();
        assert_eq!(record.session_count, 1);
        assert_eq!(record.origin, Some(origin));
    }

    #[test]
    fn dataset_origin_round_trips_through_str() {
        let origin = DatasetOrigin::Scan("abc".to_string());
        assert_eq!(origin.to_string(), "scan:abc");
        assert_eq!(origin.to_string().parse::<DatasetOrigin>().unwrap(), origin);
        assert!(matches!(
            "note:abc".parse::<DatasetOrigin>(),
            Err(StoreError::BadUrl(_))
        ));
        assert!(matches!(
            "scan:".parse::<DatasetOrigin>(),
            Err(StoreError::BadUrl(_))
        ));
    }

    #[test]
    fn sessions_add_links_members_as_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let dataset = datasets.create().unwrap();
        let before = rev_parse(&store, &dataset);

        let outcomes = add(
            &store,
            &dataset,
            &mut [fake("s1", "a\n"), fake("s2", "b\n")],
        );
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].session_num, 1);
        assert_eq!(outcomes[1].session_num, 2);
        assert!(outcomes.iter().all(|o| o.outcome == SessionOutcome::Added));

        let tip = rev_parse(&store, &dataset);
        let meta = store.read_commit(&tip).unwrap();
        let s1 = rev_parse(&store, &outcomes[0].id);
        let s2 = rev_parse(&store, &outcomes[1].id);
        assert_eq!(meta.parents, vec![before.clone(), s1.clone(), s2.clone()]);
        assert!(
            meta.message.starts_with("sessions: add 1, 2"),
            "{}",
            meta.message
        );

        let link = run(git_in(
            store.path(),
            [
                "cat-file",
                "-p",
                &format!("{}:sessions.link", object_ref(&dataset)),
            ],
        ))
        .unwrap();
        assert_eq!(link, format!("{s1}\n{s2}\n"));

        let listed = datasets.sessions_list(&dataset).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].native_id, "s1");
        assert_eq!(listed[1].native_id, "s2");
        assert_eq!(listed[0].session_type, "fake");

        let records: Vec<DatasetRecord> =
            datasets.iter().unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].session_count, 2);
    }

    #[test]
    fn sessions_add_unchanged_writes_no_dataset_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let dataset = DatasetStore::from(&store).create().unwrap();
        add(&store, &dataset, &mut [fake("s1", "a\n")]);
        let tip = rev_parse(&store, &dataset);

        let outcomes = add(&store, &dataset, &mut [fake("s1", "a\n")]);
        assert_eq!(outcomes[0].outcome, SessionOutcome::Unchanged);
        assert_eq!(rev_parse(&store, &dataset), tip);
    }

    #[test]
    fn sessions_add_opening_stops_where_open_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let dataset = datasets.create().unwrap();
        let ids: Vec<String> = ["s1", "s2", "s3"].map(String::from).to_vec();

        let mut started = Vec::new();
        let outcomes = datasets
            .sessions_add_opening(
                &dataset,
                &FakeDriver,
                &ids,
                &mut |native_id| {
                    Ok((native_id != "s3")
                        .then(|| Box::new(fake(native_id, "x\n")) as Box<dyn NativeSession>))
                },
                &mut |step| {
                    if let AddStep::Starting { index, .. } = step {
                        started.push(index);
                    }
                },
            )
            .unwrap();
        assert_eq!(started, vec![0, 1, 2]);
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes.iter().all(|o| o.outcome == SessionOutcome::Added));

        let listed = datasets.sessions_list(&dataset).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[1].native_id, "s2");
    }

    #[test]
    fn sessions_add_updates_slot_of_grown_member() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let dataset = datasets.create().unwrap();
        add(
            &store,
            &dataset,
            &mut [fake("s1", "a\n"), fake("s2", "b\n")],
        );

        let outcomes = add(&store, &dataset, &mut [fake("s1", "a\nmore\n")]);
        assert_eq!(outcomes[0].outcome, SessionOutcome::Updated);
        assert_eq!(outcomes[0].session_num, 1);

        let listed = datasets.sessions_list(&dataset).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].session_num, 1);
        assert_eq!(listed[0].native_id, "s1");
        assert_eq!(listed[0].native_size, 7);
    }

    #[test]
    fn sessions_link_links_stored_sessions_by_id() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let sessions = SessionStore::from(&store);
        let driver = FakeDriver;
        let s1 = sessions.add(&driver, &mut fake("s1", "a\n")).unwrap();
        let s2 = sessions.add(&driver, &mut fake("s2", "b\n")).unwrap();
        let dataset = datasets.create().unwrap();
        let before = rev_parse(&store, &dataset);

        let outcomes = datasets
            .sessions_link(&dataset, &[s1.id[..8].to_string(), s2.id.clone()])
            .unwrap();
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].id, s1.id);
        assert_eq!(outcomes[0].session_num, 1);
        assert_eq!(outcomes[1].id, s2.id);
        assert_eq!(outcomes[1].session_num, 2);
        assert!(outcomes.iter().all(|o| o.outcome == SessionOutcome::Added));

        let tip = rev_parse(&store, &dataset);
        let meta = store.read_commit(&tip).unwrap();
        assert_eq!(
            meta.parents,
            vec![before, s1.commit_sha.clone(), s2.commit_sha.clone()]
        );
        assert!(
            meta.message.starts_with("sessions: add 1, 2"),
            "{}",
            meta.message
        );
        let listed = datasets.sessions_list(&dataset).unwrap();
        assert_eq!(listed[0].native_id, "s1");
        assert_eq!(listed[1].native_id, "s2");

        // Linking again at the same commits writes nothing
        let again = datasets
            .sessions_link(&dataset, slice::from_ref(&s1.id))
            .unwrap();
        assert_eq!(again[0].outcome, SessionOutcome::Unchanged);
        assert_eq!(rev_parse(&store, &dataset), tip);

        // A grown session advances its slot to the current commit
        let grown = sessions.add(&driver, &mut fake("s1", "a\nmore\n")).unwrap();
        assert_eq!(grown.outcome, SessionOutcome::Updated);
        let advanced = datasets
            .sessions_link(&dataset, slice::from_ref(&s1.id))
            .unwrap();
        assert_eq!(advanced[0].outcome, SessionOutcome::Updated);
        assert_eq!(advanced[0].session_num, 1);
        assert_ne!(rev_parse(&store, &dataset), tip);
        let listed = datasets.sessions_list(&dataset).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].native_size, 7);
    }

    /// A session held only under a remote's tracking refs is linked at
    /// its commit and read back through the dataset. The dataset, and
    /// a scan note pinned to the session, are withheld from push and
    /// backup until the store holds a ref of its own for the session.
    #[test]
    fn sessions_link_commits_links_a_fetched_session_and_withholds_what_links_it() {
        let tmp = tempfile::tempdir().unwrap();
        let theirs = tmp.path().join("theirs.git");
        init_for_test(&theirs);
        let fetched = SessionStore::from(&open(&theirs).unwrap())
            .add(&FakeDriver, &mut fake("s1", "a\n"))
            .unwrap();

        let (store, _fsck) = open_store(tmp.path());
        RemoteStore::from(&store)
            .add("acme", theirs.to_str().unwrap(), false)
            .unwrap();
        run(git_in(store.path(), ["fetch", "--quiet", "acme"])).unwrap();
        let store = store.reopen().unwrap();
        let datasets = DatasetStore::from(&store);
        let own = datasets.create().unwrap();
        let dataset = datasets.create().unwrap();
        assert!(store.withheld_ids().unwrap().is_empty());

        let outcomes = datasets
            .sessions_link_commits(&dataset, slice::from_ref(&fetched.commit_sha))
            .unwrap();
        assert_eq!(outcomes[0].id, fetched.id);
        assert_eq!(outcomes[0].outcome, SessionOutcome::Added);
        assert!(matches!(
            store.resolve_id(&fetched.id),
            Err(StoreError::ObjectNotFound(_))
        ));
        let members = datasets.sessions(&dataset).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].commit_sha, fetched.commit_sha);
        let again = datasets
            .sessions_link_commits(&dataset, slice::from_ref(&fetched.commit_sha))
            .unwrap();
        assert_eq!(again[0].outcome, SessionOutcome::Unchanged);

        let notes = NoteStore::from(&store);
        let url = format!("session:{}", fetched.id);
        let input = NoteInput {
            name: "finding",
            value: NoteValue::Text("v".into()),
            author: "task:s:t",
            target: Some(&url),
            metadata: None,
            work_id: None,
            key: None,
        };
        let dir = tmp.path().join("notes");
        let unpinned = notes.write_to_dir(&dir.join("a"), "notea", &input, "SCAN1", None);
        assert!(matches!(unpinned, Err(StoreError::TargetNotFound(_))));
        let dataset_tip = rev_parse(&store, &dataset);
        let mispinned =
            notes.write_to_dir(&dir.join("b"), "noteb", &input, "SCAN1", Some(&dataset_tip));
        assert!(matches!(mispinned, Err(StoreError::TargetNotFound(_))));
        let id = "notecnotecnotecnotecnotec0";
        notes
            .write_to_dir(
                &dir.join(id),
                id,
                &input,
                "SCAN1",
                Some(&fetched.commit_sha),
            )
            .unwrap();
        notes.apply_from_dir(&dir.join(id)).unwrap();
        assert_eq!(
            notes.get(id).unwrap().target_commit,
            Some(fetched.commit_sha.clone())
        );

        let withheld: Vec<String> = store.withheld_ids().unwrap().into_iter().collect();
        let mut expected = vec![dataset.clone(), id.to_string()];
        expected.sort();
        assert_eq!(withheld, expected);
        assert!(!withheld.contains(&own));

        // A backup sends neither the withheld objects nor a tag naming
        // one, and counts what it left out
        TagStore::from(&store).add("held", &dataset, false).unwrap();
        let diff = RemoteStore::from(&store)
            .diff_remote(&Repository::from_remote("acme"))
            .unwrap();
        assert_eq!(diff.withheld, 3);
        assert_eq!(diff.new, vec![object_ref(&own)]);

        // A push of a withheld object is refused, and of another is not
        let refused = store.sendable_closure(slice::from_ref(&dataset));
        assert!(matches!(refused, Err(StoreError::Withheld(id)) if id == dataset));
        let sendable = store.sendable_closure(slice::from_ref(&own)).unwrap();
        assert_eq!(sendable.len(), 1);

        run(git_in(
            store.path(),
            ["update-ref", &object_ref(&fetched.id), &fetched.commit_sha],
        ))
        .unwrap();
        let store = store.reopen().unwrap();
        assert!(store.withheld_ids().unwrap().is_empty());
    }

    #[test]
    fn sessions_link_rejects_removed_and_unknown_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let sessions = SessionStore::from(&store);
        let s1 = sessions.add(&FakeDriver, &mut fake("s1", "a\n")).unwrap();
        sessions.remove(slice::from_ref(&s1.id)).unwrap();
        let dataset = datasets.create().unwrap();
        let tip = rev_parse(&store, &dataset);

        assert!(matches!(
            datasets.sessions_link(&dataset, slice::from_ref(&s1.id)).unwrap_err(),
            StoreError::ObjectDeleted(id) if id == s1.id
        ));
        assert!(matches!(
            datasets.sessions_link(&dataset, &["zzz".to_string()]).unwrap_err(),
            StoreError::ObjectNotFound(p) if p == "zzz"
        ));
        assert!(matches!(
            datasets
                .sessions_link(&dataset, slice::from_ref(&dataset))
                .unwrap_err(),
            StoreError::WrongType { .. }
        ));
        assert_eq!(rev_parse(&store, &dataset), tip);
    }

    #[test]
    fn sessions_unlink_drops_members_in_one_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let dataset = datasets.create().unwrap();
        let added = add(
            &store,
            &dataset,
            &mut [fake("s1", "a\n"), fake("s2", "b\n"), fake("s3", "c\n")],
        );
        let before = rev_parse(&store, &dataset);
        let s1 = rev_parse(&store, &added[0].id);
        let s2 = rev_parse(&store, &added[1].id);

        let outcomes = datasets
            .sessions_unlink(
                &dataset,
                &[added[2].id.clone(), added[0].id[..8].to_string()],
            )
            .unwrap();
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].session_num, 3);
        assert_eq!(outcomes[0].native_id, "s3");
        assert_eq!(outcomes[1].session_num, 1);
        assert_eq!(outcomes[1].id, added[0].id);
        assert_eq!(outcomes[1].native_id, "s1");

        let tip = rev_parse(&store, &dataset);
        let meta = store.read_commit(&tip).unwrap();
        assert_eq!(meta.parents, vec![before.clone(), s2]);
        assert_eq!(meta.message.trim(), "sessions: remove 1, 3");
        let listed = datasets.sessions_list(&dataset).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].session_num, 1);
        assert_eq!(listed[0].native_id, "s2");

        // The previous dataset commit keeps the unlinked commit reachable
        let reachable = run(git_in(store.path(), ["rev-list", &tip])).unwrap();
        assert!(reachable.lines().any(|l| l == s1), "{reachable}");

        // A non-member, live or not, is refused and nothing is written
        assert!(matches!(
            datasets
                .sessions_unlink(&dataset, &[added[0].id.clone()])
                .unwrap_err(),
            StoreError::SessionNotFound(p) if p == added[0].id
        ));
        assert_eq!(rev_parse(&store, &dataset), tip);
    }

    #[test]
    fn sessions_unlink_accepts_removed_member() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let dataset = datasets.create().unwrap();
        let added = add(&store, &dataset, &mut [fake("s1", "a\n")]);
        store
            .delete(
                &store.read_object(&rev_parse(&store, &added[0].id)).unwrap(),
                "x",
            )
            .unwrap();

        let outcomes = datasets
            .sessions_unlink(&dataset, &[added[0].id.clone()])
            .unwrap();
        assert_eq!(outcomes[0].native_id, "s1");
        assert!(datasets.sessions_list(&dataset).unwrap().is_empty());
    }

    #[test]
    fn delete_tombstones_dataset_and_keeps_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let dataset = datasets.create().unwrap();
        let added = add(&store, &dataset, &mut [fake("s1", "a\n")]);
        let before = datasets.get(&dataset).unwrap();

        assert_eq!(datasets.delete(&dataset).unwrap(), dataset);

        assert!(matches!(
            datasets.get(&dataset).unwrap_err(),
            StoreError::ObjectDeleted(id) if id == dataset
        ));
        assert_eq!(datasets.query().count().unwrap(), 0);
        SessionStore::from(&store).get(&added[0].id).unwrap();
        // The pre-delete commit still reads, as a scan linking it does
        let at = datasets.sessions_at(&before.commit_sha).unwrap();
        assert_eq!(at[0].id, added[0].id);
        assert!(matches!(
            datasets.delete(&dataset).unwrap_err(),
            StoreError::ObjectDeleted(id) if id == dataset
        ));
    }

    #[test]
    fn delete_cascade_removes_unshared_sessions_and_keeps_shared() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let a = datasets.create().unwrap();
        let b = datasets.create().unwrap();
        let in_a = add(&store, &a, &mut [fake("s1", "a\n"), fake("s2", "b\n")]);
        add(&store, &b, &mut [fake("s2", "b\n")]);
        let (s1, s2) = (in_a[0].id.clone(), in_a[1].id.clone());
        let b_tip = rev_parse(&store, &b);

        let deleted = datasets.delete_cascade(&a).unwrap();

        assert_eq!(
            deleted,
            DatasetDeleted {
                dataset: a.clone(),
                removed: vec![s1.clone()],
                kept: vec![s2.clone()],
            }
        );
        let sessions = SessionStore::from(&store);
        assert!(matches!(
            sessions.get(&s1).unwrap_err(),
            StoreError::ObjectDeleted(id) if id == s1
        ));
        sessions.get(&s2).unwrap();
        assert!(matches!(
            datasets.get(&a).unwrap_err(),
            StoreError::ObjectDeleted(id) if id == a
        ));
        // The other dataset is not edited
        assert_eq!(rev_parse(&store, &b), b_tip);
        assert_eq!(datasets.sessions_list(&b).unwrap()[0].native_id, "s2");
    }

    #[test]
    fn delete_cascade_skips_already_removed_member() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let dataset = datasets.create().unwrap();
        let added = add(
            &store,
            &dataset,
            &mut [fake("s1", "a\n"), fake("s2", "b\n")],
        );
        let (s1, s2) = (added[0].id.clone(), added[1].id.clone());
        // Tombstone s1 directly so it stays linked as a member
        store
            .delete(&store.read_object(&rev_parse(&store, &s1)).unwrap(), "x")
            .unwrap();

        let deleted = datasets.delete_cascade(&dataset).unwrap();

        assert_eq!(
            deleted,
            DatasetDeleted {
                dataset: dataset.clone(),
                removed: vec![s2],
                kept: Vec::new(),
            }
        );
        assert_eq!(datasets.query().count().unwrap(), 0);
    }

    #[test]
    fn containing_reports_datasets_holding_the_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let a = datasets.create().unwrap();
        let b = datasets.create().unwrap();
        let _empty = datasets.create().unwrap();
        let in_a = add(&store, &a, &mut [fake("s1", "a\n"), fake("s2", "b\n")]);
        add(&store, &b, &mut [fake("s2", "b\n")]);
        let (s1, s2) = (in_a[0].id.clone(), in_a[1].id.clone());

        let mut found = datasets.containing(&[s1.clone(), s2.clone()]).unwrap();
        found.sort_by(|x, y| x.dataset_id.cmp(&y.dataset_id));
        let mut expected = vec![
            DatasetMembers {
                dataset_id: a.clone(),
                session_ids: vec![s1.clone(), s2.clone()],
            },
            DatasetMembers {
                dataset_id: b.clone(),
                session_ids: vec![s2.clone()],
            },
        ];
        expected.sort_by(|x, y| x.dataset_id.cmp(&y.dataset_id));
        assert_eq!(found, expected);

        let only_s1 = datasets.containing(slice::from_ref(&s1)).unwrap();
        assert_eq!(only_s1.len(), 1);
        assert_eq!(only_s1[0].dataset_id, a);
        assert!(
            datasets
                .containing(&["nope".to_string()])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn sessions_reads_members_at_linked_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let dataset = datasets.create().unwrap();
        let added = add(
            &store,
            &dataset,
            &mut [fake("s1", "a\n"), fake("s2", "b\n")],
        );

        // s1 grows outside the dataset: the member stays at the linked
        // commit
        SessionStore::from(&store)
            .add(&FakeDriver, &mut fake("s1", "a\nmore\n"))
            .unwrap();

        let records = datasets.sessions(&dataset).unwrap();
        let ids: Vec<&str> = records.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec![added[0].id.as_str(), added[1].id.as_str()]);
        assert_eq!(records[0].attrs.native_size, 2);
        assert!(records[0].created_ms.is_some());
        assert_eq!(records[1].attrs.native_id(), "s2");
        assert!(
            datasets
                .sessions(&datasets.create().unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn session_content_reads_files() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let dataset = datasets.create().unwrap();
        add(&store, &dataset, &mut [fake("s1", "hello\n")]);

        let access = datasets.session_content(&dataset, 1).unwrap();
        assert_eq!(access.paths().unwrap(), vec!["session.jsonl"]);
        let mut text = String::new();
        access
            .open("session.jsonl")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "hello\n");
    }

    #[test]
    fn session_content_paths_are_raw_names() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let dataset = datasets.create().unwrap();
        // Each of these is C-quoted by ls-tree without -z
        let files = [
            ("subagents/agent-\u{e9}.jsonl", "e"),
            ("subagents/back\\slash.txt", "b"),
            ("tab\there.txt", "t"),
            ("quo\"te.txt", "q"),
        ];
        add(&store, &dataset, &mut [fake_files("s1", &files)]);

        let access = datasets.session_content(&dataset, 1).unwrap();
        let mut paths = access.paths().unwrap();
        paths.sort();
        let mut expected: Vec<&str> = files.iter().map(|(p, _)| *p).collect();
        expected.sort();
        assert_eq!(paths, expected);
        for (path, content) in files {
            let mut text = String::new();
            access
                .open(path)
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            assert_eq!(text, content, "{path:?}");
        }
    }

    /// The exact tree a dataset writes: no `attrs.json` without an
    /// origin, one with. A change here is a change to the stored
    /// format and is reviewed as one.
    #[test]
    fn layout_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _fsck) = open_store(tmp.path());
        let datasets = DatasetStore::from(&store);
        let names = |sha: &str| -> Vec<String> {
            store.ls(sha).unwrap().into_iter().map(|e| e.name).collect()
        };
        let cat_file = |spec: &str| run(git_in(store.path(), ["cat-file", "-p", spec])).unwrap();

        let plain = datasets.create().unwrap();
        let plain_sha = rev_parse(&store, &plain);
        assert_eq!(
            names(&plain_sha),
            ["created", "id", "modified", "site", "type"]
        );
        assert_eq!(cat_file(&format!("{plain_sha}:type")), "gage::dataset 1\n");

        let id = datasets
            .create_with_origin(&DatasetOrigin::Scan("SCANX".into()))
            .unwrap();
        let s1 = SessionStore::from(&store)
            .add(&FakeDriver, &mut fake("s1", "a\n"))
            .unwrap()
            .id;
        let s1_sha = rev_parse(&store, &s1);
        datasets.sessions_link(&id, slice::from_ref(&s1)).unwrap();
        let sha = rev_parse(&store, &id);
        assert_eq!(
            names(&sha),
            [
                "attrs.json",
                "created",
                "first-parent",
                "id",
                "modified",
                "sessions.link",
                "site",
                "type"
            ]
        );
        assert_eq!(
            cat_file(&format!("{sha}:attrs.json")),
            "{\"origin\":\"scan:SCANX\"}\n"
        );
        assert_eq!(
            cat_file(&format!("{sha}:sessions.link")),
            format!("{s1_sha}\n")
        );
    }
}
