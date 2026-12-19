//! SQLite read model: schema, migrations, and every read/write the host
//! performs. The ingestor (`crate::ingestor`) drives transactions through
//! [`Store::with_tx`] and is the sole caller allowed to assign
//! [`ItemRow::version`]; everything else goes through focused helpers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, SecondsFormat, Utc};
use one_place_sdk::cursor::Cursor;
use one_place_sdk::item::{Attachment, EventKind, Item, ItemKey};
use one_place_sdk::{SyncState, MAX_BATCH_ITEMS};
use rusqlite::{Connection, OptionalExtension, Transaction};

/// Applied migrations, in order. `include_str!` pins each at build time.
/// Version 2 is intentionally absent: the conversations migration number
/// is reserved for the feature that ships it (the columns were dead
/// schema in this PR), so 0003 keeps its base-aligned number and the
/// gap at 2 is deliberate.
const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("../migrations/0001_init.sql")),
    (3, include_str!("../migrations/0003_item_mail_fields.sql")),
];

const SERVICE_SUBDIR: &str = "one-place";
const DB_FILE: &str = "one-place.sqlite3";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("cursor json: {0}")]
    Cursor(#[from] serde_json::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("bad stored value: {0}")]
    BadValue(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// A stored item plus its triage overlay, as the UI queries see it.
#[derive(Debug, Clone)]
pub struct ItemRow {
    pub instance: String,
    pub native_id: String,
    pub kind: EventKind,
    pub actor: String,
    pub title_md: String,
    pub body_md: String,
    pub url: Option<String>,
    pub thread_id: Option<String>,
    pub thread_order: Option<i64>,
    /// Host-assigned read-state counter. Unread iff
    /// `version > read_below_version`.
    pub version: i64,
    pub source_unread: bool,
    pub attention: bool,
    pub occurred_at: DateTime<Utc>,
    pub first_seen_at: DateTime<Utc>,
    /// 0 when no triage row exists yet.
    pub read_below_version: i64,
    /// `Some` moment when the user dismissed it.
    pub dismissed_at: Option<DateTime<Utc>>,
    /// Provider folder label for mail items; `None` for everything else.
    pub folder: Option<String>,
    /// Recipient display strings (to then cc).
    pub recipients: Vec<String>,
    /// Attachment metadata (never the content bytes).
    pub attachments: Vec<Attachment>,
}

impl ItemRow {
    /// The displayed unread rule, one definition for the whole app.
    pub fn unread(&self) -> bool {
        self.version > self.read_below_version
    }
}

impl From<&ItemRow> for Item {
    fn from(row: &ItemRow) -> Self {
        Item {
            key: ItemKey::new(&row.instance, &row.native_id),
            kind: row.kind,
            actor: row.actor.clone(),
            title: row.title_md.clone(),
            body: one_place_sdk::item::Body::Markdown(row.body_md.clone()),
            url: row.url.clone(),
            thread_id: row.thread_id.clone(),
            thread_order: row.thread_order,
            occurred_at: row.occurred_at,
            source_unread: row.source_unread,
            attention: row.attention,
            folder: row.folder.clone(),
            recipients: row.recipients.clone(),
            attachments: row.attachments.clone(),
        }
    }
}

/// Keyset position: (occurred_at, instance, native_id). The next page
/// returns rows strictly after this triple in inbox order
/// (`occurred_at DESC, instance DESC, native_id DESC`).
#[derive(Debug, Clone, PartialEq)]
pub struct Keyset {
    pub occurred_at: String,
    pub instance: String,
    pub native_id: String,
}

/// What a lookup found before writing an item. The ingestor uses this to
/// assign the next version (bump where `content_changed`, hold otherwise)
/// inside the same batch transaction.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemDiff {
    pub key: ItemKey,
    pub existed: bool,
    /// All content columns equal (kind, actor, title, body, url, thread
    /// grouping, occurred_at, source_unread, attention, folder,
    /// recipients, attachments).
    pub content_changed: bool,
    pub prior_version: i64,
    /// The provider previously reported this item unread and now reports
    /// it read (`source_unread` true -> false flip).
    pub unread_flipped_to_read: bool,
}

/// The open database. Cloning is not: pass `Arc<Store>` instead. All
/// methods are synchronous; async callers use `spawn_blocking` (the
/// ingestor owns that convention).
pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    /// Open (creating parent directories as needed) and migrate the
    /// database. `None` selects the default location:
    /// `dirs::data_dir()/one-place/one-place.sqlite3`.
    pub fn open(path: Option<&Path>) -> Result<Self> {
        let path: PathBuf = match path {
            Some(p) => p.to_path_buf(),
            None => default_db_path()?,
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&path)?;
        Self::configure(&conn)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.run_migrations()?;
        Ok(store)
    }

    /// Location the app will actually use, for logging/diagnostics.
    pub fn default_path() -> Result<PathBuf> {
        default_db_path()
    }

    fn configure(conn: &Connection) -> Result<()> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(())
    }

    fn run_migrations(&self) -> Result<()> {
        let mut conn = self.conn.lock().expect("store connection poisoned");
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                 version    INTEGER PRIMARY KEY,
                 applied_at TEXT NOT NULL
             )",
        )?;
        for (version, sql) in MIGRATIONS {
            let applied: bool = conn
                .query_row(
                    "SELECT COUNT(*) FROM schema_migrations WHERE version = ?1",
                    [version],
                    |row| row.get::<_, i64>(0),
                )
                .map(|c| c > 0)?;
            if applied {
                continue;
            }
            let tx = conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
                rusqlite::params![version, now_rfc3339()],
            )?;
            tx.commit()?;
            tracing::info!(version, "applied migration");
        }
        Ok(())
    }

    /// Run `f` inside one write transaction. This is the boundary the
    /// ingestor uses so a batch's items, staging, and cursor commit
    /// together or not at all.
    pub fn with_tx<R>(&self, f: impl FnOnce(&Transaction) -> Result<R>) -> Result<R> {
        let mut conn = self.conn.lock().expect("store connection poisoned");
        let tx = conn.transaction()?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Run `f` for plain reads, holding the connection lock.
    pub fn with_read<R>(&self, f: impl FnOnce(&Connection) -> Result<R>) -> Result<R> {
        let conn = self.conn.lock().expect("store connection poisoned");
        f(&conn)
    }
}

fn default_db_path() -> Result<PathBuf> {
    let dir = dirs::data_dir()
        .ok_or_else(|| Error::Io(std::io::Error::other("no data dir on this platform")))?;
    Ok(dir.join(SERVICE_SUBDIR).join(DB_FILE))
}

/// Fixed-precision RFC3339 UTC: lexicographic order == chronological.
pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn to_rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn from_rfc3339(s: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| Error::BadValue(format!("bad timestamp {s:?}")))
}

// ---------------------------------------------------------------------------
// Row marshalling
// ---------------------------------------------------------------------------

const ITEM_SELECT: &str =
    "i.instance, i.native_id, i.kind, i.actor, i.title_md, i.body_md, i.url, \
     i.thread_id, i.thread_order, i.version, i.source_unread, i.attention, \
     i.occurred_at, i.first_seen_at, i.folder, i.recipients_json, i.attachments_json";

const TRIAGE_SELECT: &str = "t.read_below_version, t.dismissed_at";

/// Convert a marshalling failure into the rusqlite-flavoured error the
/// row-mapping callbacks must return (parse failures signal corruption).
fn sql_err(err: Error) -> rusqlite::Error {
    match err {
        Error::Sqlite(e) => e,
        Error::BadValue(msg) => rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::other(msg)),
        ),
        other => rusqlite::Error::ToSqlConversionFailure(Box::new(other)),
    }
}

fn row_to_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<ItemRow> {
    let kind_raw: String = row.get("kind")?;
    let kind = serde_json::from_value::<EventKind>(serde_json::Value::String(kind_raw.clone()))
        .map_err(|_| sql_err(Error::BadValue(format!("unknown kind {kind_raw:?}"))))?;
    // Corrupt JSON in the mail columns is a stored-value failure, exactly
    // like an unknown kind or a bad timestamp — never silently empty.
    let recipients_raw: String = row.get("recipients_json")?;
    let recipients: Vec<String> = serde_json::from_str(&recipients_raw).map_err(|e| {
        sql_err(Error::BadValue(format!(
            "bad recipients_json {recipients_raw:?}: {e}"
        )))
    })?;
    let attachments_raw: String = row.get("attachments_json")?;
    let attachments: Vec<Attachment> = serde_json::from_str(&attachments_raw).map_err(|e| {
        sql_err(Error::BadValue(format!(
            "bad attachments_json {attachments_raw:?}: {e}"
        )))
    })?;
    Ok(ItemRow {
        instance: row.get("instance")?,
        native_id: row.get("native_id")?,
        kind,
        actor: row.get("actor")?,
        title_md: row.get("title_md")?,
        body_md: row.get("body_md")?,
        url: row.get("url")?,
        thread_id: row.get("thread_id")?,
        thread_order: row.get("thread_order")?,
        version: row.get("version")?,
        source_unread: row.get::<_, i64>("source_unread")? != 0,
        attention: row.get::<_, i64>("attention")? != 0,
        occurred_at: from_rfc3339(&row.get::<_, String>("occurred_at")?).map_err(sql_err)?,
        first_seen_at: from_rfc3339(&row.get::<_, String>("first_seen_at")?).map_err(sql_err)?,
        read_below_version: 0,
        dismissed_at: None,
        folder: row.get("folder")?,
        recipients,
        attachments,
    })
}

fn row_full(row: &rusqlite::Row<'_>) -> rusqlite::Result<ItemRow> {
    let mut item = row_to_item(row)?;
    let read_below: Option<i64> = row.get("read_below_version")?;
    let dismissed: Option<String> = row.get("dismissed_at")?;
    item.read_below_version = read_below.unwrap_or(0);
    if let Some(ts) = dismissed {
        item.dismissed_at = Some(from_rfc3339(&ts).map_err(sql_err)?);
    }
    Ok(item)
}

fn kind_to_str(kind: EventKind) -> String {
    serde_json::to_value(kind)
        .expect("EventKind serializes")
        .as_str()
        .expect("EventKind serializes to a JSON string")
        .to_owned()
}

// ---------------------------------------------------------------------------
// Write-side primitives (transaction-scoped; the ingestor composes them)
// ---------------------------------------------------------------------------

/// Inspect an item's previous stored content. The ingestor decides the
/// next version from this report before writing.
pub fn diff_item(tx: &Transaction, item: &Item) -> Result<ItemDiff> {
    let existing = tx
        .query_row(
            &format!(
                "SELECT {ITEM_SELECT} FROM items i
                 WHERE i.instance = ?1 AND i.native_id = ?2"
            ),
            rusqlite::params![item.key.instance, item.key.native_id],
            row_to_item,
        )
        .optional()?;

    let Some(prev) = existing else {
        return Ok(ItemDiff {
            key: item.key.clone(),
            existed: false,
            content_changed: true,
            prior_version: 0,
            unread_flipped_to_read: false,
        });
    };

    let content_changed = prev.kind != item.kind
        || prev.actor != item.actor
        || prev.title_md != item.title
        || prev.body_md != item.body.as_str()
        || prev.url != item.url
        || prev.thread_id != item.thread_id
        || prev.thread_order != item.thread_order
        || prev.occurred_at != norm_ts(item.occurred_at)
        || prev.source_unread != item.source_unread
        || prev.attention != item.attention
        || prev.folder != item.folder
        || prev.recipients != item.recipients
        || prev.attachments != item.attachments;

    Ok(ItemDiff {
        key: item.key.clone(),
        existed: true,
        content_changed,
        prior_version: prev.version,
        unread_flipped_to_read: prev.source_unread && !item.source_unread,
    })
}

/// Normalize timestamps to the stored millisecond precision, so comparing
/// an incoming (possibly sub-millisecond) `occurred_at` against the stored
/// one never reports a spurious content change.
fn norm_ts(t: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(t.timestamp_millis()).unwrap_or(t)
}

/// Write one item at an ingestor-chosen version. The caller owns the
/// version policy; this function never computes one.
pub fn write_item(tx: &Transaction, item: &Item, version: i64) -> Result<()> {
    let occurred_at = norm_ts(item.occurred_at);
    tx.execute(
        "INSERT INTO items (instance, native_id, kind, actor, title_md, body_md, url,
                            thread_id, thread_order, version, source_unread, attention,
                            occurred_at, first_seen_at, folder, recipients_json,
                            attachments_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                 COALESCE((SELECT first_seen_at FROM items
                            WHERE instance = ?1 AND native_id = ?2), ?14),
                 ?15, ?16, ?17)
         ON CONFLICT (instance, native_id) DO UPDATE SET
           kind = excluded.kind,
           actor = excluded.actor,
           title_md = excluded.title_md,
           body_md = excluded.body_md,
           url = excluded.url,
           thread_id = excluded.thread_id,
           thread_order = excluded.thread_order,
           version = excluded.version,
           source_unread = excluded.source_unread,
           attention = excluded.attention,
           occurred_at = excluded.occurred_at,
           folder = excluded.folder,
           recipients_json = excluded.recipients_json,
           attachments_json = excluded.attachments_json",
        rusqlite::params![
            item.key.instance,
            item.key.native_id,
            kind_to_str(item.kind),
            item.actor,
            item.title,
            item.body.as_str(),
            item.url,
            item.thread_id,
            item.thread_order,
            version,
            item.source_unread,
            item.attention,
            to_rfc3339(occurred_at),
            now_rfc3339(),
            item.folder,
            serde_json::to_string(&item.recipients)?,
            serde_json::to_string(&item.attachments)?,
        ],
    )?;
    Ok(())
}

/// Record one item as a member of a snapshot (staging write).
pub fn record_member(
    tx: &Transaction,
    instance: &str,
    snapshot_id: &str,
    native_id: &str,
) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO snapshot_members (instance, snapshot_id, native_id)
         VALUES (?1, ?2, ?3)",
        rusqlite::params![instance, snapshot_id, native_id],
    )?;
    Ok(())
}

/// Delete this instance's items that the named snapshot did NOT see.
/// Returns how many rows were deleted.
pub fn delete_items_absent_from_snapshot(
    tx: &Transaction,
    instance: &str,
    snapshot_id: &str,
) -> Result<usize> {
    let n = tx.execute(
        "DELETE FROM items
         WHERE instance = ?1
           AND NOT EXISTS (
             SELECT 1 FROM snapshot_members m
             WHERE m.instance = items.instance
               AND m.native_id = items.native_id
               AND m.snapshot_id = ?2
           )",
        rusqlite::params![instance, snapshot_id],
    )?;
    Ok(n)
}

/// Clear only the named snapshot's staging rows.
pub fn clear_snapshot_staging(tx: &Transaction, instance: &str, snapshot_id: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM snapshot_members WHERE instance = ?1 AND snapshot_id = ?2",
        rusqlite::params![instance, snapshot_id],
    )?;
    Ok(())
}

/// Sweep all staging rows for an instance (transaction-scoped variant).
pub fn discard_staging_tx(tx: &Transaction, instance: &str) -> Result<usize> {
    let n = tx.execute(
        "DELETE FROM snapshot_members WHERE instance = ?1",
        rusqlite::params![instance],
    )?;
    Ok(n)
}

/// When the provider flips an item to read (`source_unread` true -> false),
/// advance the local read cutoff to the item's stored version so it stops
/// showing unread here too.
pub fn advance_read_below(
    tx: &Transaction,
    instance: &str,
    native_id: &str,
    version: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO triage (instance, native_id, read_below_version, dismissed_at)
         VALUES (?1, ?2, ?3, NULL)
         ON CONFLICT (instance, native_id) DO UPDATE SET
           read_below_version = MAX(read_below_version, ?3)",
        rusqlite::params![instance, native_id, version],
    )?;
    Ok(())
}

/// Persist a cursor for an instance.
pub fn save_cursor(tx: &Transaction, instance: &str, cursor: &Cursor) -> Result<()> {
    let json = serde_json::to_string(&cursor.to_json())?;
    tx.execute(
        "INSERT INTO cursors (instance, value_json, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (instance) DO UPDATE SET
           value_json = excluded.value_json,
           updated_at = excluded.updated_at",
        rusqlite::params![instance, json, now_rfc3339()],
    )?;
    Ok(())
}

/// Remove explicit tombstones.
pub fn apply_removals(tx: &Transaction, removals: &[ItemKey]) -> Result<usize> {
    apply_removals_scoped(tx, removals, None)
}

/// Remove explicit tombstones, optionally scoped to one stored folder:
/// a row is only deleted when its stored `folder` equals `folder`, or
/// when it is a `NULL`-folder row of the same instance. `NULL` means
/// "unknown legacy folder" — pre-migration mail rows whose one-shot
/// folder backfill never ran or failed — so a tombstone from the
/// provider folder they actually belong to still deletes them. `None`
/// is the historical unscoped behavior — delete whatever folder the row
/// is stored under.
///
/// Folder-scoped removals stop one folder's sweep from deleting a row
/// another folder's sweep just upserted under a different folder (the
/// graph-mail inbox→archive move in a single delta round).
pub fn apply_removals_scoped(
    tx: &Transaction,
    removals: &[ItemKey],
    folder: Option<&str>,
) -> Result<usize> {
    let mut n = 0;
    for key in removals {
        n += match folder {
            Some(folder) => tx.execute(
                "DELETE FROM items WHERE instance = ?1 AND native_id = ?2 \
                 AND (folder = ?3 OR folder IS NULL)",
                rusqlite::params![key.instance, key.native_id, folder],
            )?,
            None => tx.execute(
                "DELETE FROM items WHERE instance = ?1 AND native_id = ?2",
                rusqlite::params![key.instance, key.native_id],
            )?,
        };
    }
    Ok(n)
}

/// Register or confirm a source instance.
pub fn upsert_source(tx: &Transaction, instance: &str, plugin: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO sources (instance, plugin) VALUES (?1, ?2)
         ON CONFLICT (instance) DO UPDATE SET plugin = excluded.plugin",
        rusqlite::params![instance, plugin],
    )?;
    Ok(())
}

/// Make sure a sources row exists for an instance without touching the
/// plugin name or health an earlier configuration wrote.
pub fn ensure_source(tx: &Transaction, instance: &str) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO sources (instance, plugin) VALUES (?1, '')",
        rusqlite::params![instance],
    )?;
    Ok(())
}

/// Record health reported by the supervisor.
pub fn set_source_health(
    tx: &Transaction,
    instance: &str,
    state: SyncState,
    detail: Option<&str>,
) -> Result<()> {
    let state = health_to_str(state);
    tx.execute(
        "INSERT INTO sources (instance, plugin, health, health_detail)
         VALUES (?1, '', ?2, ?3)
         ON CONFLICT (instance) DO UPDATE SET
           health = excluded.health,
           health_detail = excluded.health_detail",
        rusqlite::params![instance, state, detail],
    )?;
    Ok(())
}

/// Remember a provider identity (id -> display name).
pub fn record_identities(
    tx: &Transaction,
    instance: &str,
    pairs: impl IntoIterator<Item = (String, String)>,
) -> Result<()> {
    for (provider_id, display_name) in pairs {
        tx.execute(
            "INSERT INTO identities (instance, provider_id, display_name)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (instance, provider_id) DO UPDATE SET
               display_name = excluded.display_name",
            rusqlite::params![instance, provider_id, display_name],
        )?;
    }
    Ok(())
}

fn health_to_str(state: SyncState) -> &'static str {
    match state {
        SyncState::NeedsAuth => "needs-auth",
        SyncState::Syncing => "syncing",
        SyncState::Healthy => "healthy",
        SyncState::Backoff => "backoff",
        SyncState::Disabled => "disabled",
    }
}

fn health_from_str(s: &str) -> SyncState {
    match s {
        "needs-auth" => SyncState::NeedsAuth,
        "syncing" => SyncState::Syncing,
        "healthy" => SyncState::Healthy,
        "backoff" => SyncState::Backoff,
        _ => SyncState::Disabled,
    }
}

// ---------------------------------------------------------------------------
// Store-level operations (own transactions)
// ---------------------------------------------------------------------------

impl Store {
    /// Supervisor-side staging sweep (task start/abort), standalone.
    pub fn discard_staging(&self, instance: &str) -> Result<usize> {
        self.with_tx(|tx| discard_staging_tx(tx, instance))
    }

    pub fn load_cursor(&self, instance: &str) -> Result<Option<Cursor>> {
        self.with_read(|conn| {
            let json: Option<String> = conn
                .query_row(
                    "SELECT value_json FROM cursors WHERE instance = ?1",
                    [instance],
                    |row| row.get(0),
                )
                .optional()?;
            match json {
                None => Ok(None),
                Some(json) => {
                    let value = serde_json::from_str(&json)?;
                    Ok(Some(
                        Cursor::from_json(value).map_err(|e| Error::BadValue(e.to_string()))?,
                    ))
                }
            }
        })
    }

    pub fn upsert_source(&self, instance: &str, plugin: &str) -> Result<()> {
        self.with_tx(|tx| upsert_source(tx, instance, plugin))
    }

    pub fn set_source_health(
        &self,
        instance: &str,
        state: SyncState,
        detail: Option<&str>,
    ) -> Result<()> {
        self.with_tx(|tx| set_source_health(tx, instance, state, detail))
    }

    /// Stamp this instance's pre-mail-fields rows (folder still NULL) with
    /// the legacy single-folder plugin's configured folder. Migration
    /// 0003 deliberately leaves legacy mail folders NULL — the legacy
    /// `folder` option could name any folder, not just `inbox` — so the
    /// app backfills from config at open. Only NULL-folder mail rows of
    /// this instance are touched; returns rows changed (repeat calls
    /// after a successful backfill are no-ops).
    pub fn backfill_legacy_mail_folder(&self, instance: &str, folder: &str) -> Result<usize> {
        self.with_tx(|tx| {
            let n = tx.execute(
                "UPDATE items SET folder = ?1
                 WHERE instance = ?2 AND kind = 'mail' AND folder IS NULL",
                rusqlite::params![folder, instance],
            )?;
            Ok(n)
        })
    }
}

// ---------------------------------------------------------------------------
// Read side: inbox page query, counts, threads, search
// ---------------------------------------------------------------------------

/// Filter + keyset page request for the inbox. All fields optional.
#[derive(Debug, Clone, Default)]
pub struct PageQuery {
    pub instance: Option<String>,
    pub kind: Option<EventKind>,
    /// Only items in this provider folder (mail folder navigation).
    pub folder: Option<String>,
    /// Only items with `version > read_below_version`.
    pub unread_only: bool,
    /// Only items needing the user.
    pub attention_only: bool,
    /// Include dismissed items (default pages exclude them).
    pub include_dismissed: bool,
    pub before: Option<Keyset>,
    pub limit: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Counts {
    pub total: u64,
    pub unread: u64,
    pub attention: u64,
    /// Unread per instance, for the rail badges.
    pub per_instance: BTreeMap<String, u64>,
    /// Unread per kind, for the kind filter chips.
    pub per_kind: BTreeMap<String, u64>,
    /// Unread per (instance, folder label) for the folder chips, keyed
    /// `"<instance>\0<folder>"` so two instances both reporting an
    /// `inbox` never merge into one chip. Items without a folder are
    /// not counted here.
    pub per_folder: BTreeMap<String, u64>,
    /// Total items per (instance, folder label), keyed like
    /// `per_folder`. Unlike `per_folder` this survives reads, so the
    /// rail can keep showing a folder (with a zero badge) after all
    /// its mail is read. Items without a folder are not counted here.
    pub per_folder_totals: BTreeMap<String, u64>,
}

fn query_rows(
    conn: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<ItemRow>> {
    let mut stmt = conn.prepare(sql)?;
    let rows: Vec<Result<ItemRow>> = stmt
        .query_map(params, row_full)?
        .map(|r| r.map_err(Error::Sqlite))
        .collect();
    rows.into_iter().collect()
}

impl Store {
    pub fn page(&self, query: &PageQuery) -> Result<Vec<ItemRow>> {
        self.with_read(|conn| {
            let mut sql = format!(
                "SELECT {ITEM_SELECT}, {TRIAGE_SELECT}
                 FROM items i
                 LEFT JOIN triage t
                        ON t.instance = i.instance AND t.native_id = i.native_id
                 WHERE 1 = 1"
            );
            let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
            if !query.include_dismissed {
                sql.push_str(" AND t.dismissed_at IS NULL");
            }
            if let Some(kind) = query.kind {
                sql.push_str(" AND i.kind = ?");
                params.push(Box::new(kind_to_str(kind)));
            }
            if let Some(instance) = &query.instance {
                sql.push_str(" AND i.instance = ?");
                params.push(Box::new(instance.clone()));
            }
            if let Some(folder) = &query.folder {
                sql.push_str(" AND i.folder = ?");
                params.push(Box::new(folder.clone()));
            }
            if query.unread_only {
                sql.push_str(" AND i.version > COALESCE(t.read_below_version, 0)");
            }
            if query.attention_only {
                sql.push_str(" AND i.attention = 1");
            }
            if let Some(before) = &query.before {
                sql.push_str(" AND (i.occurred_at, i.instance, i.native_id) < (?, ?, ?)");
                params.push(Box::new(before.occurred_at.clone()));
                params.push(Box::new(before.instance.clone()));
                params.push(Box::new(before.native_id.clone()));
            }
            sql.push_str(" ORDER BY i.occurred_at DESC, i.instance DESC, i.native_id DESC LIMIT ?");
            params.push(Box::new(query.limit.clamp(1, MAX_BATCH_ITEMS as u32)));

            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
            query_rows(conn, &sql, &refs)
        })
    }

    pub fn counts(&self, instance: Option<&str>) -> Result<Counts> {
        self.with_read(|conn| {
            let sql = "SELECT i.instance, i.kind, i.folder,
                        COUNT(*) AS total,
                        SUM(i.version > COALESCE(t.read_below_version, 0)) AS unread,
                        COALESCE(SUM(i.attention), 0) AS attention
                 FROM items i
                 LEFT JOIN triage t
                        ON t.instance = i.instance AND t.native_id = i.native_id
                 WHERE t.dismissed_at IS NULL AND i.instance = COALESCE(?, i.instance)
                 GROUP BY i.instance, i.kind, i.folder";
            let mut stmt = conn.prepare(sql)?;
            let mut counts = Counts::default();
            let rows: Vec<(String, String, Option<String>, i64, i64, i64)> = match instance {
                Some(instance) => stmt
                    .query_map(rusqlite::params![instance], count_row)?
                    .collect::<rusqlite::Result<_>>()?,
                None => stmt
                    .query_map(rusqlite::params![Option::<String>::None], count_row)?
                    .collect::<rusqlite::Result<_>>()?,
            };
            for (inst, kind, folder, total, unread, attention) in rows {
                counts.total += total as u64;
                counts.unread += unread as u64;
                counts.attention += attention as u64;
                *counts.per_kind.entry(kind).or_insert(0) += unread as u64;
                if let Some(folder) = folder {
                    *counts
                        .per_folder
                        .entry(format!("{inst}\0{folder}"))
                        .or_insert(0) += unread as u64;
                    *counts
                        .per_folder_totals
                        .entry(format!("{inst}\0{folder}"))
                        .or_insert(0) += total as u64;
                }
                *counts.per_instance.entry(inst).or_insert(0) += unread as u64;
            }
            Ok(counts)
        })
    }

    /// An item and everything in its thread. If the item carries a
    /// `thread_id`, the group is everything sharing it (plus the parent,
    /// whose `native_id` equals the thread id by convention); a standalone
    /// item is just itself.
    pub fn thread_for(&self, instance: &str, native_id: &str) -> Result<Vec<ItemRow>> {
        self.with_read(|conn| {
            let thread_id: Option<Option<String>> = conn
                .query_row(
                    "SELECT thread_id FROM items WHERE instance = ?1 AND native_id = ?2",
                    rusqlite::params![instance, native_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(maybe_thread) = thread_id else {
                return Ok(Vec::new());
            };
            let sql = format!(
                "SELECT {ITEM_SELECT}, {TRIAGE_SELECT}
                 FROM items i
                 LEFT JOIN triage t
                        ON t.instance = i.instance AND t.native_id = i.native_id
                 WHERE i.instance = ?1
                   AND (i.native_id = ?2
                        OR (i.thread_id IS NOT NULL AND i.thread_id = COALESCE(?3, ?2)))
                 ORDER BY i.occurred_at ASC"
            );
            query_rows(conn, &sql, &[&instance, &native_id, &maybe_thread])
        })
    }

    /// Full-text search across title and body (FTS5, external content).
    /// The query is sanitized to literal terms.
    pub fn search(&self, fts_query: &str, limit: u32) -> Result<Vec<ItemRow>> {
        let fts_query = sanitize_fts_query(fts_query);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }
        self.with_read(|conn| {
            let sql = format!(
                "SELECT {ITEM_SELECT}, {TRIAGE_SELECT}
                 FROM items_fts f
                 JOIN items i ON i.rowid = f.rowid
                 LEFT JOIN triage t
                        ON t.instance = i.instance AND t.native_id = i.native_id
                 WHERE items_fts MATCH ?1
                 ORDER BY rank
                 LIMIT ?2"
            );
            query_rows(conn, &sql, &[&fts_query, &limit.clamp(1, 200)])
        })
    }

    pub fn get_item(&self, instance: &str, native_id: &str) -> Result<Option<ItemRow>> {
        self.with_read(|conn| {
            let sql = format!(
                "SELECT {ITEM_SELECT}, {TRIAGE_SELECT}
                 FROM items i
                 LEFT JOIN triage t
                        ON t.instance = i.instance AND t.native_id = i.native_id
                 WHERE i.instance = ?1 AND i.native_id = ?2"
            );
            let mut stmt = conn.prepare(&sql)?;
            let row = stmt
                .query_row(rusqlite::params![instance, native_id], row_full)
                .optional()
                .map_err(Error::Sqlite)?;
            Ok(row)
        })
    }

    /// All configured instances and their last recorded health.
    pub fn source_health(&self) -> Result<Vec<(String, String, SyncState)>> {
        self.with_read(|conn| {
            let mut stmt =
                conn.prepare("SELECT instance, COALESCE(plugin, ''), health FROM sources")?;
            let rows: Vec<(String, String, SyncState)> = stmt
                .query_map([], |row| {
                    let health: String = row.get(2)?;
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        health_from_str(&health),
                    ))
                })?
                .map(|r| r.map_err(Error::Sqlite))
                .collect::<Result<_>>()?;
            Ok(rows)
        })
    }
}

fn count_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(String, String, Option<String>, i64, i64, i64)> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

/// Strip anything that is not an FTS5 bareword (alphanumerics,
/// underscore, non-ASCII); keep plain terms.
fn sanitize_fts_query(input: &str) -> String {
    input
        .split_whitespace()
        .filter(|term| {
            term.chars()
                .all(|c| !c.is_ascii() || c.is_ascii_alphanumeric() || c == '_')
        })
        .take(8)
        .map(|term| format!("{term}*"))
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// Triage overlay writes (read/dismiss), used by AppService in step 6
// ---------------------------------------------------------------------------

impl Store {
    /// Mark one item read at its current stored version.
    pub fn mark_read(&self, key: &ItemKey) -> Result<()> {
        self.with_tx(|tx| {
            let version: i64 = tx.query_row(
                "SELECT version FROM items WHERE instance = ?1 AND native_id = ?2",
                rusqlite::params![key.instance, key.native_id],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT INTO triage (instance, native_id, read_below_version)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT (instance, native_id) DO UPDATE SET
                   read_below_version = MAX(read_below_version, ?3)",
                rusqlite::params![key.instance, key.native_id, version],
            )?;
            Ok(())
        })
    }

    /// Mark everything at or below `key` in inbox order read (bulk
    /// "mark all read"). Returns how many items became read.
    pub fn mark_read_below(&self, key: &ItemKey) -> Result<u64> {
        self.with_tx(|tx| {
            let occurred_at: Option<String> = tx
                .query_row(
                    "SELECT occurred_at FROM items WHERE instance = ?1 AND native_id = ?2",
                    rusqlite::params![key.instance, key.native_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(occurred_at) = occurred_at else {
                return Ok(0);
            };
            let n = tx.execute(
                "INSERT INTO triage (instance, native_id, read_below_version)
                 SELECT i.instance, i.native_id, i.version
                 FROM items i
                 WHERE (i.occurred_at, i.instance, i.native_id) <= (?1, ?2, ?3)
                 ON CONFLICT (instance, native_id) DO UPDATE SET
                   read_below_version = excluded.read_below_version",
                rusqlite::params![occurred_at, key.instance, key.native_id],
            )?;
            Ok(n as u64)
        })
    }

    /// Dismiss an item (hide from the default inbox).
    pub fn dismiss(&self, key: &ItemKey) -> Result<()> {
        self.with_tx(|tx| {
            tx.execute(
                "INSERT INTO triage (instance, native_id, read_below_version, dismissed_at)
                 VALUES (?1, ?2, 0, ?3)
                 ON CONFLICT (instance, native_id) DO UPDATE SET
                   dismissed_at = excluded.dismissed_at",
                rusqlite::params![key.instance, key.native_id, now_rfc3339()],
            )?;
            Ok(())
        })
    }

    /// Bring a dismissed item back.
    pub fn undismiss(&self, key: &ItemKey) -> Result<()> {
        self.with_tx(|tx| {
            tx.execute(
                "UPDATE triage SET dismissed_at = NULL
                 WHERE instance = ?1 AND native_id = ?2",
                rusqlite::params![key.instance, key.native_id],
            )?;
            Ok(())
        })
    }

    /// Revoke local read state ("mark unread").
    pub fn mark_unread(&self, key: &ItemKey) -> Result<()> {
        self.with_tx(|tx| {
            tx.execute(
                "UPDATE triage SET read_below_version = 0
                 WHERE instance = ?1 AND native_id = ?2",
                rusqlite::params![key.instance, key.native_id],
            )?;
            Ok(())
        })
    }

    /// Mark every non-dismissed item read (optionally restricted to one
    /// instance). Returns how many items became read.
    pub fn mark_read_all(&self, instance: Option<&str>) -> Result<u64> {
        self.with_tx(|tx| {
            let n = match instance {
                Some(instance) => tx.execute(
                    "INSERT INTO triage (instance, native_id, read_below_version)
                     SELECT i.instance, i.native_id, i.version
                     FROM items i
                     WHERE i.instance = ?1
                     ON CONFLICT (instance, native_id) DO UPDATE SET
                       read_below_version = excluded.read_below_version",
                    rusqlite::params![instance],
                )?,
                None => tx.execute(
                    "INSERT INTO triage (instance, native_id, read_below_version)
                     SELECT i.instance, i.native_id, i.version
                     FROM items i
                     WHERE TRUE
                     ON CONFLICT (instance, native_id) DO UPDATE SET
                       read_below_version = excluded.read_below_version",
                    [],
                )?,
            };
            Ok(n as u64)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use one_place_sdk::item::Body;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("temp dir");
        let s = Store::open(Some(&dir.path().join("t.sqlite3"))).expect("open");
        (dir, s)
    }

    fn item(instance: &str, native: &str, title: &str) -> Item {
        let mut item = Item::new(ItemKey::new(instance, native), EventKind::Review);
        item.title = title.to_owned();
        item.actor = "Wael".into();
        item.body = Body::plain("please review");
        item
    }

    fn write(store: &Store, item: &Item, version: i64) {
        store
            .with_tx(|tx| write_item(tx, item, version))
            .expect("write");
    }

    #[test]
    fn search_matches_prefixes_titles_and_bodies() {
        let (_dir, store) = store();
        let mut deploy = item("github", "1", "Deploy pipeline broken");
        deploy.body = Body::plain("the release workflow failed on staging");
        write(&store, &deploy, 1);
        let mut lunch = item("slack-acme", "2", "lunch?");
        lunch.body = Body::markdown("sandwiches in the kitchen");
        write(&store, &lunch, 1);

        // Partial words match (prefix search), across title and body.
        let hits = store.search("depl", 50).expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].native_id, "1");

        let hits = store.search("kitc", 50).expect("search");
        assert_eq!(hits.len(), 1, "body text is indexed");
        assert_eq!(hits[0].native_id, "2");

        // Multiple terms are ANDed.
        let hits = store.search("deploy broken", 50).expect("search");
        assert_eq!(hits.len(), 1);
        assert!(store.search("deploy sandwiches", 50).unwrap().is_empty());

        // Junk input never produces a broken MATCH query.
        assert!(store.search("", 50).unwrap().is_empty());
        assert!(store.search("\" (( or", 50).unwrap().is_empty());
    }

    #[test]
    fn migrations_are_idempotent_and_versioned() {
        let (_dir, store) = store();
        store.run_migrations().expect("re-run cleanly");
        let n: i64 = store
            .with_read(|c| {
                c.query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
                    .map_err(crate::store::Error::Sqlite)
            })
            .expect("count");
        assert_eq!(n, MIGRATIONS.len() as i64);
        // FTS table exists and starts empty.
        let fts: i64 = store
            .with_read(|c| {
                c.query_row("SELECT COUNT(*) FROM items_fts", [], |r| r.get(0))
                    .map_err(crate::store::Error::Sqlite)
            })
            .expect("fts count");
        assert_eq!(fts, 0);
    }

    #[test]
    fn diff_and_write_roundtrip() {
        let (_dir, store) = store();
        let i1 = item("gh", "n1", "first title");
        let diff = store.with_tx(|tx| diff_item(tx, &i1)).expect("diff");
        assert!(!diff.existed);
        assert!(diff.content_changed);

        write(&store, &i1, 1);

        let diff2 = store.with_tx(|tx| diff_item(tx, &i1)).expect("diff2");
        assert!(diff2.existed);
        assert!(!diff2.content_changed, "identical content is a no-op");
        assert_eq!(diff2.prior_version, 1);

        let mut i2 = i1.clone();
        i2.title = "changed".into();
        let diff3 = store.with_tx(|tx| diff_item(tx, &i2)).expect("diff3");
        assert!(diff3.content_changed);
        assert!(!diff3.unread_flipped_to_read);
    }

    #[test]
    fn unread_flips_detected() {
        let (_dir, store) = store();
        let mut i1 = item("gh", "n1", "t");
        i1.source_unread = true;
        write(&store, &i1, 1);
        let mut i2 = i1.clone();
        i2.source_unread = false;
        let diff = store.with_tx(|tx| diff_item(tx, &i2)).expect("diff");
        assert!(diff.content_changed);
        assert!(diff.unread_flipped_to_read);
    }

    #[test]
    fn snapshot_reconcile_deletes_only_non_members() {
        let (_dir, store) = store();
        store
            .with_tx(|tx| upsert_source(tx, "gh", "github"))
            .unwrap();
        write(&store, &item("gh", "keep1", "a"), 1);
        write(&store, &item("gh", "keep2", "b"), 1);
        write(&store, &item("gh", "gone", "c"), 1);

        store
            .with_tx(|tx| {
                for native in ["keep1", "keep2"] {
                    record_member(tx, "gh", "snap-1", native)?;
                }
                let deleted = delete_items_absent_from_snapshot(tx, "gh", "snap-1")?;
                assert_eq!(deleted, 1);
                clear_snapshot_staging(tx, "gh", "snap-1")?;
                Ok(())
            })
            .unwrap();

        assert!(store.get_item("gh", "gone").unwrap().is_none());
        assert!(store.get_item("gh", "keep1").unwrap().is_some());
    }

    #[test]
    fn discard_staging_clears_all_snapshots_for_instance_only() {
        let (_dir, store) = store();
        store
            .with_tx(|tx| {
                record_member(tx, "gh", "s1", "a")?;
                record_member(tx, "gh", "s2", "b")?;
                record_member(tx, "gl", "s3", "c")?;
                Ok(())
            })
            .unwrap();
        let swept = store.discard_staging("gh").unwrap();
        assert_eq!(swept, 2);
        let remaining: i64 = store
            .with_read(|c| {
                c.query_row("SELECT COUNT(*) FROM snapshot_members", [], |r| r.get(0))
                    .map_err(crate::store::Error::Sqlite)
            })
            .unwrap();
        assert_eq!(remaining, 1, "other instance untouched");
    }

    #[test]
    fn fts_indexes_title_and_body_and_skips_unread_touches() {
        let (_dir, store) = store();
        let mut i = item("gh", "n1", "deploy pipeline shattered");
        i.body = Body::plain("the release pipeline failed on main");
        write(&store, &i, 1);

        // Search by body term.
        let hits = store.search("pipeline", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].native_id, "n1");

        // An unread-only triage write must NOT inflate or disturb the index.
        store.mark_read(&ItemKey::new("gh", "n1")).unwrap();
        let hits2 = store.search("pipeline", 10).unwrap();
        assert_eq!(hits2.len(), 1);
        assert!(!hits2[0].unread());

        // Content update re-indexes through the triggers: new body term is
        // findable, and the stale body term is gone (the title keeps
        // matching its own word, which is expected).
        let mut i2 = i.clone();
        i2.body = Body::plain("the canary rollout failed");
        write(&store, &i2, 2);
        assert_eq!(store.search("canary", 10).unwrap().len(), 1);
        assert_eq!(
            store
                .search("MATCH never-appears anywhere", 10)
                .unwrap()
                .len(),
            0,
            "sanity: no-op term"
        );

        // Deleting removes from the index.
        store
            .with_tx(|tx| apply_removals(tx, &[ItemKey::new("gh", "n1")]))
            .unwrap();
        assert_eq!(store.search("canary", 10).unwrap().len(), 0);
        assert!(store.search("pipeline", 10).unwrap().is_empty());
    }

    #[test]
    fn page_orders_and_keysets_correctly() {
        let (_dir, store) = store();
        let base = Utc::now() - chrono::Duration::hours(3);
        for (i, native) in ["a", "b", "c", "d"].iter().enumerate() {
            let mut it = item("gh", native, "t");
            it.occurred_at = base + chrono::Duration::minutes(i as i64 * 10);
            write(&store, &it, 1);
        }
        let mut other = item("gl", "x", "t");
        other.occurred_at = base + chrono::Duration::minutes(5);
        write(&store, &other, 1);

        let page = store
            .page(&PageQuery {
                limit: 2,
                ..Default::default()
            })
            .unwrap();
        // Newest first: d(+30m), c(+20m), b(+10m), x(+5m), a(+0m).
        assert_eq!(
            page.iter()
                .map(|r| r.native_id.as_str())
                .collect::<Vec<_>>(),
            vec!["d", "c"]
        );
        let last = page.last().unwrap();
        let page2 = store
            .page(&PageQuery {
                limit: 10,
                before: Some(Keyset {
                    occurred_at: to_rfc3339(last.occurred_at),
                    instance: last.instance.clone(),
                    native_id: last.native_id.clone(),
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            page2
                .iter()
                .map(|r| r.native_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "x", "a"]
        );
    }

    #[test]
    fn unread_rule_and_triage_writes() {
        let (_dir, store) = store();
        write(&store, &item("gh", "n1", "t"), 3);
        let row = store.get_item("gh", "n1").unwrap().unwrap();
        assert!(row.unread(), "no triage row -> unread");
        store.mark_read(&ItemKey::new("gh", "n1")).unwrap();
        let row = store.get_item("gh", "n1").unwrap().unwrap();
        assert!(!row.unread());
        // Version hold keeps read; version bump re-unreads.
        let changed = {
            let mut i = item("gh", "n1", "t");
            i.title = "t2".into();
            i
        };
        write(&store, &changed, 4);
        let row = store.get_item("gh", "n1").unwrap().unwrap();
        assert!(row.unread(), "bumped version re-unreads");

        store.mark_unread(&ItemKey::new("gh", "n1")).unwrap();
        let row = store.get_item("gh", "n1").unwrap().unwrap();
        assert!(row.unread());

        store.dismiss(&ItemKey::new("gh", "n1")).unwrap();
        let page = store
            .page(&PageQuery {
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert!(page.is_empty(), "dismissed hidden from page");
        store.undismiss(&ItemKey::new("gh", "n1")).unwrap();
        let page = store
            .page(&PageQuery {
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.len(), 1);
    }

    #[test]
    fn mark_read_below_bulk_reads_up_to_position() {
        let (_dir, store) = store();
        let base = Utc::now() - chrono::Duration::hours(1);
        for (i, native) in ["a", "b", "c"].iter().enumerate() {
            let mut it = item("gh", native, "t");
            it.occurred_at = base + chrono::Duration::minutes(i as i64 * 10);
            write(&store, &it, 1);
        }
        let n = store.mark_read_below(&ItemKey::new("gh", "b")).unwrap();
        assert_eq!(n, 2, "b and a (at or below) become read");
        let unread_count = store
            .page(&PageQuery {
                unread_only: true,
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .len();
        assert_eq!(unread_count, 1, "only c stays unread");
    }

    #[test]
    fn cursors_roundtrip_and_health_report() {
        let (_dir, store) = store();
        assert!(store.load_cursor("gh").unwrap().is_none());
        let mut cursor = Cursor::new();
        cursor.set("etag", "\"W/123\"");
        store.with_tx(|tx| save_cursor(tx, "gh", &cursor)).unwrap();
        let back = store.load_cursor("gh").unwrap().unwrap();
        assert_eq!(back.get_str("etag"), Some("\"W/123\""));

        store
            .set_source_health("gh", SyncState::Backoff, Some("429"))
            .unwrap();
        let health = store.source_health().unwrap();
        assert_eq!(health[0].2, SyncState::Backoff);
    }

    #[test]
    fn threads_group_by_thread_id() {
        let (_dir, store) = store();
        let mut parent = item("slack", "1000", "question");
        parent.thread_id = Some("1000".into());
        parent.thread_order = Some(1000);
        write(&store, &parent, 1);
        let mut reply = item("slack", "1001", "answer");
        reply.thread_id = Some("1000".into());
        reply.thread_order = Some(1001);
        write(&store, &reply, 1);
        let mut unrelated = item("slack", "2000", "elsewhere");
        unrelated.thread_id = Some("2000".into());
        write(&store, &unrelated, 1);

        let thread = store.thread_for("slack", "1000").unwrap();
        assert_eq!(thread.len(), 2);
        assert_eq!(thread[0].native_id, "1000");
        assert!(store.thread_for("slack", "9999").unwrap().is_empty());
    }

    #[test]
    fn mail_fields_roundtrip_and_diff_detects_changes() {
        let (_dir, store) = store();
        let mut mail = item("work-mail", "m1", "Q4 planning");
        mail.kind = EventKind::Mail;
        mail.folder = Some("inbox".into());
        mail.recipients = vec!["Pat Doe".into(), "boss@acme.io".into()];
        mail.attachments = vec![Attachment {
            name: "report.pdf".into(),
            size_bytes: Some(123_456),
            content_type: Some("application/pdf".into()),
        }];
        write(&store, &mail, 1);

        let row = store.get_item("work-mail", "m1").unwrap().unwrap();
        assert_eq!(row.folder.as_deref(), Some("inbox"));
        assert_eq!(row.recipients, mail.recipients);
        assert_eq!(row.attachments, mail.attachments);

        // Roundtrip through the Item conversion too.
        let back: Item = (&row).into();
        assert_eq!(back.folder.as_deref(), Some("inbox"));
        assert_eq!(back.recipients, mail.recipients);
        assert_eq!(back.attachments, mail.attachments);

        // Identical mail fields are a no-op diff.
        let diff = store.with_tx(|tx| diff_item(tx, &mail)).unwrap();
        assert!(diff.existed);
        assert!(!diff.content_changed, "identical content is a no-op");

        // An attachment change alone reports content changed.
        let mut changed = mail.clone();
        changed.attachments.push(Attachment {
            name: "budget.xlsx".into(),
            size_bytes: Some(2048),
            content_type: Some(
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet".into(),
            ),
        });
        let diff = store.with_tx(|tx| diff_item(tx, &changed)).unwrap();
        assert!(diff.content_changed, "attachment change is a change");

        // Folder and recipient changes count too.
        let mut moved = mail.clone();
        moved.folder = Some("sentitems".into());
        let diff = store.with_tx(|tx| diff_item(tx, &moved)).unwrap();
        assert!(diff.content_changed, "folder change is a change");

        let mut addressed = mail.clone();
        addressed.recipients.push("cc@acme.io".into());
        let diff = store.with_tx(|tx| diff_item(tx, &addressed)).unwrap();
        assert!(diff.content_changed, "recipient change is a change");
    }

    #[test]
    fn mail_items_default_to_no_folder_and_empty_lists() {
        let (_dir, store) = store();
        write(&store, &item("gh", "n1", "t"), 1);
        let row = store.get_item("gh", "n1").unwrap().unwrap();
        assert_eq!(row.folder, None);
        assert!(row.recipients.is_empty());
        assert!(row.attachments.is_empty());
    }

    #[test]
    fn page_folder_filter_scopes_mail_items() {
        let (_dir, store) = store();
        let base = Utc::now() - chrono::Duration::hours(2);
        let mut inbox1 = item("work-mail", "i1", "inbox one");
        inbox1.kind = EventKind::Mail;
        inbox1.folder = Some("inbox".into());
        inbox1.occurred_at = base + chrono::Duration::minutes(30);
        write(&store, &inbox1, 1);
        let mut inbox2 = item("work-mail", "i2", "inbox two");
        inbox2.kind = EventKind::Mail;
        inbox2.folder = Some("inbox".into());
        inbox2.occurred_at = base + chrono::Duration::minutes(20);
        write(&store, &inbox2, 1);
        let mut sent1 = item("work-mail", "s1", "sent one");
        sent1.kind = EventKind::Mail;
        sent1.folder = Some("sentitems".into());
        sent1.occurred_at = base + chrono::Duration::minutes(10);
        write(&store, &sent1, 1);
        write(&store, &item("gh", "g1", "not mail"), 1);

        let inbox = store
            .page(&PageQuery {
                folder: Some("inbox".into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            inbox
                .iter()
                .map(|r| r.native_id.as_str())
                .collect::<Vec<_>>(),
            vec!["i1", "i2"]
        );

        let sent = store
            .page(&PageQuery {
                folder: Some("sentitems".into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].native_id, "s1");

        // A folder with no items pages empty; no filter sees everything.
        assert!(store
            .page(&PageQuery {
                folder: Some("archive".into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .page(&PageQuery {
                    limit: 100,
                    ..Default::default()
                })
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn counts_include_per_folder_unread() {
        let (_dir, store) = store();
        let mut m1 = item("work-mail", "m1", "a");
        m1.kind = EventKind::Mail;
        m1.folder = Some("inbox".into());
        write(&store, &m1, 1);
        let mut m2 = item("work-mail", "m2", "b");
        m2.kind = EventKind::Mail;
        m2.folder = Some("inbox".into());
        write(&store, &m2, 1);
        let mut m3 = item("work-mail", "m3", "c");
        m3.kind = EventKind::Mail;
        m3.folder = Some("sentitems".into());
        write(&store, &m3, 1);
        // Folderless items never land in per_folder; mail reads drop out.
        write(&store, &item("gh", "n1", "t"), 1);

        let counts = store.counts(None).unwrap();
        assert_eq!(counts.per_folder.get("work-mail\0inbox"), Some(&2));
        assert_eq!(counts.per_folder.get("work-mail\0sentitems"), Some(&1));
        assert_eq!(counts.per_folder.len(), 2, "folderless items excluded");
        assert_eq!(
            counts.per_folder_totals.get("work-mail\0inbox"),
            Some(&2),
            "totals match per_folder before any read"
        );
        assert_eq!(counts.per_folder_totals.get("work-mail\0sentitems"), Some(&1));
        assert_eq!(
            counts.per_folder_totals.len(),
            2,
            "folderless items excluded from totals too"
        );

        store.mark_read(&ItemKey::new("work-mail", "m1")).unwrap();
        let counts = store.counts(Some("work-mail")).unwrap();
        assert_eq!(
            counts.per_folder.get("work-mail\0inbox"),
            Some(&1),
            "read mail drops out"
        );
        assert_eq!(counts.per_folder.get("work-mail\0sentitems"), Some(&1));
        assert_eq!(
            counts.per_folder_totals.get("work-mail\0inbox"),
            Some(&2),
            "totals keep a fully-present folder after reads"
        );
        assert_eq!(counts.per_folder_totals.get("work-mail\0sentitems"), Some(&1));

        // Read everything in the folder: unread drops to zero, totals
        // stay, so the folder remains navigable.
        store.mark_read(&ItemKey::new("work-mail", "m2")).unwrap();
        store.mark_read(&ItemKey::new("work-mail", "m3")).unwrap();
        let counts = store.counts(Some("work-mail")).unwrap();
        assert_eq!(counts.per_folder.get("work-mail\0inbox"), Some(&0));
        assert_eq!(counts.per_folder.get("work-mail\0sentitems"), Some(&0));
        assert_eq!(counts.per_folder_totals.get("work-mail\0inbox"), Some(&2));
        assert_eq!(counts.per_folder_totals.get("work-mail\0sentitems"), Some(&1));
    }

    #[test]
    fn counts_per_folder_never_merge_across_instances() {
        let (_dir, store) = store();
        let mut a = item("mail-a", "1", "a");
        a.kind = EventKind::Mail;
        a.folder = Some("inbox".into());
        write(&store, &a, 1);
        let mut b = item("mail-b", "1", "b");
        b.kind = EventKind::Mail;
        b.folder = Some("inbox".into());
        write(&store, &b, 1);
        let mut b2 = item("mail-b", "2", "c");
        b2.kind = EventKind::Mail;
        b2.folder = Some("inbox".into());
        write(&store, &b2, 1);

        let counts = store.counts(None).unwrap();
        assert_eq!(counts.per_folder.get("mail-a\0inbox"), Some(&1));
        assert_eq!(counts.per_folder.get("mail-b\0inbox"), Some(&2));
        assert_eq!(
            counts.per_folder.len(),
            2,
            "each instance keeps its own inbox"
        );
        assert_eq!(counts.per_folder_totals.get("mail-a\0inbox"), Some(&1));
        assert_eq!(counts.per_folder_totals.get("mail-b\0inbox"), Some(&2));

        let counts = store.counts(Some("mail-b")).unwrap();
        assert_eq!(counts.per_folder.len(), 1);
        assert_eq!(counts.per_folder.get("mail-b\0inbox"), Some(&2));
        assert_eq!(counts.per_folder_totals.len(), 1);
        assert_eq!(counts.per_folder_totals.get("mail-b\0inbox"), Some(&2));
    }

    #[test]
    fn migration_0003_leaves_pre_existing_mail_folder_null() {
        let (_dir, store) = store();
        let mut legacy = item("work-mail", "old1", "legacy");
        legacy.kind = EventKind::Mail;
        // A pre-0003 row: written without a folder.
        legacy.folder = None;
        write(&store, &legacy, 1);
        let mut slack = item("slack-acme", "s1", "chat");
        slack.folder = None;
        write(&store, &slack, 1);

        // The migration ships no UPDATE — folder stays NULL as the
        // unknown legacy state; the app backfills it from the legacy
        // `folder` config option at open (backfill_legacy_mail_folder).
        let row = store.get_item("work-mail", "old1").unwrap().unwrap();
        assert_eq!(row.folder, None, "legacy mail keeps a NULL folder");
        let row = store.get_item("slack-acme", "s1").unwrap().unwrap();
        assert_eq!(row.folder, None, "non-mail rows stay folderless");
    }

    #[test]
    fn legacy_mail_folder_backfill_scopes_to_instance_mail_and_null() {
        let (_dir, store) = store();
        let mut legacy = item("work-mail", "old1", "legacy");
        legacy.kind = EventKind::Mail;
        legacy.folder = None;
        write(&store, &legacy, 1);
        let mut already = item("work-mail", "m2", "already filed");
        already.kind = EventKind::Mail;
        already.folder = Some("archive".into());
        write(&store, &already, 1);
        let mut other_inst = item("other-mail", "old1", "legacy elsewhere");
        other_inst.kind = EventKind::Mail;
        other_inst.folder = None;
        write(&store, &other_inst, 1);
        let mut slack = item("work-mail", "s1", "chat, not mail");
        slack.folder = None;
        write(&store, &slack, 1);

        let n = store
            .backfill_legacy_mail_folder("work-mail", "archive")
            .unwrap();
        assert_eq!(n, 1, "only this instance's NULL-folder mail rows");
        let row = store.get_item("work-mail", "old1").unwrap().unwrap();
        assert_eq!(row.folder.as_deref(), Some("archive"));
        let row = store.get_item("work-mail", "m2").unwrap().unwrap();
        assert_eq!(
            row.folder.as_deref(),
            Some("archive"),
            "rows already foldered are untouched"
        );
        let row = store.get_item("other-mail", "old1").unwrap().unwrap();
        assert_eq!(row.folder, None, "other instances untouched");
        let row = store.get_item("work-mail", "s1").unwrap().unwrap();
        assert_eq!(row.folder, None, "non-mail rows untouched");

        // Idempotent: the NULLs are gone, a repeat stamps nothing.
        let n = store
            .backfill_legacy_mail_folder("work-mail", "inbox")
            .unwrap();
        assert_eq!(n, 0);
        let row = store.get_item("work-mail", "old1").unwrap().unwrap();
        assert_eq!(row.folder.as_deref(), Some("archive"));
    }

    #[test]
    fn open_from_v1_applies_mail_migration() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("t.sqlite3");
        // A database initialized as migration 0001 only, with one
        // pre-upgrade mail row and one non-mail row (minimal columns).
        {
            let conn = rusqlite::Connection::open(&path).expect("raw open");
            conn.execute_batch(MIGRATIONS[0].1).expect("0001");
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS schema_migrations (
                     version    INTEGER PRIMARY KEY,
                     applied_at TEXT NOT NULL
                 )",
            )
            .expect("schema_migrations table");
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at)
                 VALUES (1, '2026-01-01T00:00:00.000Z')",
                [],
            )
            .expect("record v1");
            conn.execute(
                "INSERT INTO items (instance, native_id, kind, actor, title_md,
                                    body_md, occurred_at, first_seen_at)
                 VALUES ('work-mail', 'old1', 'mail', 'a', 'legacy', 'body',
                         '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
                [],
            )
            .expect("legacy mail row");
            conn.execute(
                "INSERT INTO items (instance, native_id, kind, actor, title_md,
                                    body_md, occurred_at, first_seen_at)
                 VALUES ('slack-acme', 's1', 'message', 'a', 'chat', 'body',
                         '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
                [],
            )
            .expect("legacy chat row");
        }

        // Reopening through the store applies 0003 cleanly (version 2 is
        // reserved for the conversations feature and skipped here).
        let store = Store::open(Some(&path)).expect("open migrates v1 db");
        let versions: Vec<i64> = store
            .with_read(|c| {
                let mut stmt =
                    c.prepare("SELECT version FROM schema_migrations ORDER BY version")?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, i64>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .expect("versions");
        assert_eq!(versions, vec![1, 3], "version 2 is deliberately absent");

        // Pre-existing rows keep working, with NULL legacy folders.
        let row = store.get_item("work-mail", "old1").unwrap().unwrap();
        assert_eq!(row.folder, None, "0003 leaves legacy folder NULL");
        assert!(row.recipients.is_empty() && row.attachments.is_empty());
        let row = store.get_item("slack-acme", "s1").unwrap().unwrap();
        assert_eq!(row.folder, None);

        // New rows can use the mail columns.
        let mut mail = item("work-mail", "new1", "fresh");
        mail.kind = EventKind::Mail;
        mail.folder = Some("inbox".into());
        write(&store, &mail, 1);
        let row = store.get_item("work-mail", "new1").unwrap().unwrap();
        assert_eq!(row.folder.as_deref(), Some("inbox"));
    }

    #[test]
    fn folder_scoped_removal_only_deletes_matching_folder() {
        let (_dir, store) = store();
        let mut moved = item("work-mail", "m1", "just moved to archive");
        moved.kind = EventKind::Mail;
        moved.folder = Some("archive".into());
        write(&store, &moved, 1);

        // The inbox sweep's tombstone must not delete the archive row:
        // this is the cross-folder move (archive upserts first, inbox
        // removal lands second) that folder scoping exists for.
        let n = store
            .with_tx(|tx| {
                apply_removals_scoped(tx, &[ItemKey::new("work-mail", "m1")], Some("inbox"))
            })
            .unwrap();
        assert_eq!(n, 0, "inbox-scoped removal spares the archive row");
        let row = store.get_item("work-mail", "m1").unwrap().unwrap();
        assert_eq!(row.folder.as_deref(), Some("archive"));

        // A removal scoped to the stored folder deletes it...
        let n = store
            .with_tx(|tx| {
                apply_removals_scoped(tx, &[ItemKey::new("work-mail", "m1")], Some("archive"))
            })
            .unwrap();
        assert_eq!(n, 1);
        assert!(store.get_item("work-mail", "m1").unwrap().is_none());

        // ...but the inbox-scoped removal spares a NULL-folder row on
        // another instance: the scope only adopts NULL rows of the
        // tombstone's own instance.
        let mut stranger = item("home-mail", "m1", "not this instance");
        stranger.kind = EventKind::Mail;
        write(&store, &stranger, 1);
        let n = store
            .with_tx(|tx| {
                apply_removals_scoped(tx, &[ItemKey::new("work-mail", "m1")], Some("inbox"))
            })
            .unwrap();
        assert_eq!(
            n, 0,
            "scoped removal spares a NULL-folder row of another instance"
        );
        assert!(store.get_item("home-mail", "m1").unwrap().is_some());

        // ...and the unscoped path deletes whatever folder the row is
        // stored under (historical behavior for other plugins).
        write(&store, &moved, 1);
        let n = store
            .with_tx(|tx| apply_removals(tx, &[ItemKey::new("work-mail", "m1")]))
            .unwrap();
        assert_eq!(n, 1, "unscoped removal ignores the stored folder");
        assert!(store.get_item("work-mail", "m1").unwrap().is_none());

        // Unscoped removal also deletes a NULL-folder row.
        let n = store
            .with_tx(|tx| apply_removals(tx, &[ItemKey::new("home-mail", "m1")]))
            .unwrap();
        assert_eq!(n, 1, "unscoped removal deletes a NULL-folder row");
        assert!(store.get_item("home-mail", "m1").unwrap().is_none());
    }

    #[test]
    fn folder_scoped_removal_deletes_null_folder_legacy_rows() {
        // A legacy mail row whose one-shot folder backfill never ran or
        // failed is stored with folder = NULL ("unknown folder"). The
        // provider's tombstone for that row arrives through its folder's
        // sweep, so a folder-scoped removal must still delete it —
        // otherwise the row is undeletable and shows up in Mail forever.
        let (_dir, store) = store();
        let mut legacy = item("work-mail", "m1", "folder never backfilled");
        legacy.kind = EventKind::Mail;
        write(&store, &legacy, 1);
        let mut archive = item("work-mail", "m2", "filed away");
        archive.kind = EventKind::Mail;
        archive.folder = Some("archive".into());
        write(&store, &archive, 1);
        let mut stranger = item("home-mail", "m1", "other instance");
        stranger.kind = EventKind::Mail;
        write(&store, &stranger, 1);

        // The inbox sweep's tombstones for work-mail: the NULL-folder
        // legacy row goes, the archive row stays (it is genuinely stored
        // under another folder), and the other instance's NULL row is
        // untouched — the NULL-folder match never leaks across instances.
        let n = store
            .with_tx(|tx| {
                apply_removals_scoped(
                    tx,
                    &[
                        ItemKey::new("work-mail", "m1"),
                        ItemKey::new("work-mail", "m2"),
                    ],
                    Some("inbox"),
                )
            })
            .unwrap();
        assert_eq!(n, 1, "only the NULL-folder row of this instance is deleted");
        assert!(store.get_item("work-mail", "m1").unwrap().is_none());
        let row = store.get_item("work-mail", "m2").unwrap().unwrap();
        assert_eq!(row.folder.as_deref(), Some("archive"));
        assert!(store.get_item("home-mail", "m1").unwrap().is_some());
    }

    #[test]
    fn counts_aggregate_per_instance_and_kind() {
        let (_dir, store) = store();
        write(&store, &item("gh", "1", "t"), 1);
        let mut other = item("gl", "1", "t");
        other.kind = EventKind::Mail;
        other.attention = true;
        write(&store, &other, 1);
        let counts = store.counts(None).unwrap();
        assert_eq!(counts.total, 2);
        assert_eq!(counts.unread, 2);
        assert_eq!(counts.attention, 1);
        assert_eq!(counts.per_instance.get("gh"), Some(&1));
        assert_eq!(counts.per_instance.get("gl"), Some(&1));
        assert_eq!(counts.per_kind.get("review"), Some(&1));
        assert_eq!(counts.per_kind.get("mail"), Some(&1));
    }
}
