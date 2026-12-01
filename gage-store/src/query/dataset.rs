//! The `dataset` table: one row per live dataset object. The tips come
//! from the index; `origin` is read from each tip's `attrs.json`.
//! Membership is the `dataset_session_link` table.

use std::sync::{Arc, Mutex};

use datafusion::arrow::array::{StringBuilder, TimestampMillisecondBuilder};
use datafusion::arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::datasource::TableProvider;
use datafusion::error::Result;
use gage_core::uuid::short_uuid;
use gage_session::system;

use super::batch::{BatchSource, BatchTable, external, marker, readable, unique_prefix_lens};
use crate::{DATASET_TYPE, DatasetStore, Order, Store};

pub(crate) fn dataset_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Utf8, false),
        // The commit's `modified` marker
        Field::new(
            "modified",
            DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
            false,
        ),
        Field::new(
            "created",
            DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
            false,
        ),
        // The site that created the object; null when it records none
        Field::new("site", DataType::Utf8, true),
        // What created the dataset as a Gage URL, e.g. `scan:<id>`;
        // null for one a user built
        Field::new("origin", DataType::Utf8, true),
        // System
        system(Field::new("id_display", DataType::Utf8, false)),
        system(Field::new("id_prefix", DataType::Utf8, false)),
        system(Field::new("locator", DataType::Utf8, false)),
        // The current commit, which `dataset_session_link` keys on
        system(Field::new("commit", DataType::Utf8, false)),
    ]))
}

#[derive(Debug)]
struct Source;

impl BatchSource for Source {
    fn schema(&self) -> SchemaRef {
        dataset_schema()
    }

    fn build(&self, store: &Store) -> Result<RecordBatch> {
        let tips = DatasetStore::from(store)
            .query()
            .order(Order::ModifiedDesc)
            .tips()
            .map_err(external)?;
        let prefix_len = unique_prefix_lens(
            store
                .short_prefix_ids(Some(DATASET_TYPE))
                .map_err(external)?,
        );
        let datasets = DatasetStore::from(store);
        let mut rows = Vec::with_capacity(tips.len());
        for tip in &tips {
            let Some(record) = readable(datasets.at_commit(&tip.sha))? else {
                continue;
            };
            let n = prefix_len.get(&tip.id).copied().unwrap_or(tip.id.len());
            let origin = record.origin;
            rows.push(DatasetRow {
                id: tip.id.clone(),
                modified_ms: marker(&tip.id, "modified", tip.modified_ms)?,
                created_ms: marker(&tip.id, "created", tip.created_ms)?,
                site: tip.site.clone(),
                origin: origin.map(|o| o.to_string()),
                id_prefix: tip.id.chars().take(n).collect(),
                commit: tip.sha.clone(),
            });
        }
        dataset_rows(&rows)
    }
}

/// One `dataset` row from either scope.
pub(crate) struct DatasetRow {
    pub id: String,
    pub modified_ms: i64,
    pub created_ms: i64,
    pub site: Option<String>,
    /// The origin in Gage URL form, when set
    pub origin: Option<String>,
    pub id_prefix: String,
    pub commit: String,
}

/// The `dataset` batch for `rows`.
pub(crate) fn dataset_rows(rows: &[DatasetRow]) -> Result<RecordBatch> {
    let len = rows.len();
    let mut ids = StringBuilder::with_capacity(len, len * 26);
    let mut modifieds = TimestampMillisecondBuilder::with_capacity(len);
    let mut createds = TimestampMillisecondBuilder::with_capacity(len);
    let mut sites = StringBuilder::new();
    let mut origins = StringBuilder::with_capacity(len, len * 31);
    let mut id_displays = StringBuilder::with_capacity(len, len * 8);
    let mut id_prefixes = StringBuilder::with_capacity(len, len * 4);
    let mut locators = StringBuilder::with_capacity(len, len * 44);
    let mut commits = StringBuilder::with_capacity(len, len * 40);
    for row in rows {
        ids.append_value(&row.id);
        modifieds.append_value(row.modified_ms);
        createds.append_value(row.created_ms);
        sites.append_option(row.site.as_deref());
        origins.append_option(row.origin.as_deref());
        id_displays.append_value(short_uuid(&row.id));
        id_prefixes.append_value(&row.id_prefix);
        locators.append_value(format!("git:{}", row.commit));
        commits.append_value(&row.commit);
    }
    Ok(RecordBatch::try_new(
        dataset_schema(),
        vec![
            Arc::new(ids.finish()),
            Arc::new(modifieds.finish().with_timezone("UTC")),
            Arc::new(createds.finish().with_timezone("UTC")),
            Arc::new(sites.finish()),
            Arc::new(origins.finish()),
            Arc::new(id_displays.finish()),
            Arc::new(id_prefixes.finish()),
            Arc::new(locators.finish()),
            Arc::new(commits.finish()),
        ],
    )?)
}

/// The store-bound `dataset` table.
pub fn dataset_table(store: Arc<Mutex<Store>>) -> Arc<dyn TableProvider> {
    Arc::new(BatchTable::new(store, Arc::new(Source)))
}
