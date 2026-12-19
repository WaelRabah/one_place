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
const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("../migrations/0001_init.sql")),
    (2, include_str!("../migrations/0002_conversations.sql")),
    (3, include_str!("../migrations/0003_item_mail_fields.sql")),
    (4, include_str!("../migrations/0004_snapshot_attempts.sql")),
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
    /// Conversation this item belongs to (`None` for legacy rows and
    /// providers that don't set one).
    pub conversation_id: Option<String>,
    /// Human-readable conversation name (e.g. `#eng`), when the
    /// provider supplied one.
    pub context_label: Option<String>,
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
            conversation_id: row.conversation_id.clone(),
            context_label: row.context_label.clone(),
            occurred_at: row.occurred_at,
            source_unread: row.source_unread,
            attention: row.attention,
            folder: row.folder.clone(),
            recipients: row.recipients.clone(),
            attachments: row.attachments.clone(),
        }
    }
}

/// One conversation's roll-up for the conversation list: unread and
/// attention counts over its (non-dismissed) items, its latest activity.
#[derive(Debug, Clone, PartialEq)]
pub struct ConversationSummary {
    pub conversation_id: String,
    /// `context_label` when any item in the conversation carries one,
    /// else the `conversation_id` itself.
    pub label: String,
    /// Items with `version > read_below_version`.
    pub unread: i64,
    /// Items flagged `attention` (same non-dismissed scope as `unread`).
    pub attention: i64,
    /// `MAX(occurred_at)` over the conversation's items (RFC3339 UTC).
    pub latest_ts: String,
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
    /// grouping, conversation grouping, occurred_at, source_unread,
    /// attention, folder, recipients, attachments).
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

    /// Label pre-0003 mail rows of `instance` (NULL folder) with the
    /// instance's configured legacy folder. Rows already carrying a folder
    /// and non-mail rows are left alone. Returns the rows changed.
    pub fn backfill_legacy_mail_folder(&self, instance: &str, folder: &str) -> Result<usize> {
        self.with_tx(|tx| {
            tx.execute(
                "UPDATE items SET folder = ?1
                 WHERE instance = ?2 AND kind = 'mail' AND folder IS NULL",
                rusqlite::params![folder, instance],
            )
            .map_err(Error::Sqlite)
        })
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
     i.thread_id, i.thread_order, i.conversation_id, i.context_label, \
     i.version, i.source_unread, i.attention, i.occurred_at, i.first_seen_at, \
     i.folder, i.recipients_json, i.attachments_json";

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
        conversation_id: row.get("conversation_id")?,
        context_label: row.get("context_label")?,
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
        || prev.conversation_id != item.conversation_id
        || prev.context_label != item.context_label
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
                            thread_id, thread_order, conversation_id, context_label,
                            version, source_unread, attention,
                            occurred_at, first_seen_at, folder, recipients_json,
                            attachments_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                 COALESCE((SELECT first_seen_at FROM items
                            WHERE instance = ?1 AND native_id = ?2), ?16),
                 ?17, ?18, ?19)
         ON CONFLICT (instance, native_id) DO UPDATE SET
           kind = excluded.kind,
           actor = excluded.actor,
           title_md = excluded.title_md,
           body_md = excluded.body_md,
           url = excluded.url,
           thread_id = excluded.thread_id,
           thread_order = excluded.thread_order,
           conversation_id = excluded.conversation_id,
           context_label = excluded.context_label,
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
            item.conversation_id,
            item.context_label,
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

/// Mark a snapshot run as started. Called for every batch carrying a
/// snapshot id — including an empty one — so a completed snapshot over
/// an empty listing is distinguishable from an abandoned run, whose
/// staging the supervisor swept before any batch landed.
pub fn record_snapshot_attempt(tx: &Transaction, instance: &str, snapshot_id: &str) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO snapshot_attempts (instance, snapshot_id, started_at)
         VALUES (?1, ?2, ?3)",
        rusqlite::params![instance, snapshot_id, now_rfc3339()],
    )?;
    Ok(())
}

/// Whether a snapshot run for this instance actually started (at least
/// one of its batches was applied) and has not been reconciled or
/// swept since.
pub fn snapshot_attempt_exists(
    tx: &Transaction,
    instance: &str,
    snapshot_id: &str,
) -> Result<bool> {
    let n: i64 = tx.query_row(
        "SELECT COUNT(*) FROM snapshot_attempts WHERE instance = ?1 AND snapshot_id = ?2",
        rusqlite::params![instance, snapshot_id],
        |row| row.get(0),
    )?;
    Ok(n > 0)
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

/// Clear only the named snapshot's staging rows (members and the
/// attempt marker).
pub fn clear_snapshot_staging(tx: &Transaction, instance: &str, snapshot_id: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM snapshot_members WHERE instance = ?1 AND snapshot_id = ?2",
        rusqlite::params![instance, snapshot_id],
    )?;
    tx.execute(
        "DELETE FROM snapshot_attempts WHERE instance = ?1 AND snapshot_id = ?2",
        rusqlite::params![instance, snapshot_id],
    )?;
    Ok(())
}

/// Sweep all staging rows for an instance (transaction-scoped variant):
/// members and attempt markers. Returns how many *member* rows were
/// deleted.
pub fn discard_staging_tx(tx: &Transaction, instance: &str) -> Result<usize> {
    let n = tx.execute(
        "DELETE FROM snapshot_members WHERE instance = ?1",
        rusqlite::params![instance],
    )?;
    tx.execute(
        "DELETE FROM snapshot_attempts WHERE instance = ?1",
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
/// a row is only deleted when its stored `folder` equals `folder` (a
/// `Some` scope never matches a `NULL` folder). `None` is the historical
/// unscoped behavior — delete whatever folder the row is stored under.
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
                "DELETE FROM items WHERE instance = ?1 AND native_id = ?2 AND folder = ?3",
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
}

// ---------------------------------------------------------------------------
// Read side: inbox page query, counts, threads, search
// ---------------------------------------------------------------------------

/// Filter + keyset page request for the inbox. All fields optional.
#[derive(Debug, Clone, Default)]
pub struct PageQuery {
    pub instance: Option<String>,
    /// Instance allowlist for the unified view (disabled sources vanish
    /// without deleting their history). `None` = no allowlist (all
    /// instances, the back-compat default for non-UI callers);
    /// `Some(list)` = only these instances; `Some(vec![])` = nothing:
    /// with no instance selected the page is empty. An explicit
    /// `instance` selection bypasses the allowlist either way, so a
    /// disabled source's history stays reachable by name.
    pub enabled_instances: Option<Vec<String>>,
    pub kind: Option<EventKind>,
    /// Only items in this provider folder (mail folder navigation).
    pub folder: Option<String>,
    /// Only items in this conversation (`conversation_id = ?`). `None`
    /// (the default) does not filter by conversation.
    pub conversation_id: Option<String>,
    /// Order direction. `false` (the default) is inbox order —
    /// `occurred_at DESC, instance DESC, native_id DESC`. `true` is
    /// chronological order (all three `ASC`) for reading a
    /// conversation oldest-first. `before` is a keyset position in
    /// either direction: the comparison flips with the order, so
    /// callers page through either way by passing the last page row.
    pub ascending: bool,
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
}

/// Append the instance allowlist clause shared by `page`, `counts` and
/// `search`. `column` is a fixed internal alias (`i.instance`). `None`
/// appends nothing (all instances); `Some(vec![])` appends an
/// always-false clause so an empty allowlist matches nothing instead
/// of silently widening; `Some(list)` appends an `IN` whose values are
/// bound parameters behind generated placeholders.
fn push_instance_filter(
    sql: &mut String,
    params: &mut Vec<Box<dyn rusqlite::ToSql>>,
    column: &str,
    enabled: &Option<Vec<String>>,
) {
    match enabled {
        None => {}
        Some(instances) if instances.is_empty() => {
            sql.push_str(&format!(" AND {column} IN (SELECT NULL WHERE 0)"));
        }
        Some(instances) => {
            let placeholders = instances.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            sql.push_str(&format!(" AND {column} IN ({placeholders})"));
            for instance in instances {
                params.push(Box::new(instance.clone()));
            }
        }
    }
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
            } else {
                // Unified view: the allowlist decides. `None` = all,
                // `Some([])` = nothing (every source disabled).
                push_instance_filter(
                    &mut sql,
                    &mut params,
                    "i.instance",
                    &query.enabled_instances,
                );
            }
            if let Some(folder) = &query.folder {
                sql.push_str(" AND i.folder = ?");
                params.push(Box::new(folder.clone()));
            }
            if let Some(conversation_id) = &query.conversation_id {
                sql.push_str(" AND i.conversation_id = ?");
                params.push(Box::new(conversation_id.clone()));
            }
            if query.unread_only {
                sql.push_str(" AND i.version > COALESCE(t.read_below_version, 0)");
            }
            if query.attention_only {
                sql.push_str(" AND i.attention = 1");
            }
            if let Some(before) = &query.before {
                // `before` is a keyset position, not a direction: rows
                // strictly after this triple in the requested order, so
                // the comparison flips with `ascending`.
                sql.push_str(if query.ascending {
                    " AND (i.occurred_at, i.instance, i.native_id) > (?, ?, ?)"
                } else {
                    " AND (i.occurred_at, i.instance, i.native_id) < (?, ?, ?)"
                });
                params.push(Box::new(before.occurred_at.clone()));
                params.push(Box::new(before.instance.clone()));
                params.push(Box::new(before.native_id.clone()));
            }
            sql.push_str(if query.ascending {
                " ORDER BY i.occurred_at ASC, i.instance ASC, i.native_id ASC LIMIT ?"
            } else {
                " ORDER BY i.occurred_at DESC, i.instance DESC, i.native_id DESC LIMIT ?"
            });
            params.push(Box::new(query.limit.clamp(1, MAX_BATCH_ITEMS as u32)));

            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
            query_rows(conn, &sql, &refs)
        })
    }

    /// Counts for the status bar and rail badges. `instance` scopes to
    /// one source (its history counts even if disabled — explicit
    /// selection wins); otherwise `enabled` is the same allowlist
    /// contract as [`Store::page`]: `None` = all, `Some([])` = zeros,
    /// `Some(list)` = those instances only.
    pub fn counts(&self, instance: Option<&str>, enabled: &Option<Vec<String>>) -> Result<Counts> {
        self.with_read(|conn| {
            let mut sql = "SELECT i.instance, i.kind, i.folder,
                        COUNT(*) AS total,
                        SUM(i.version > COALESCE(t.read_below_version, 0)) AS unread,
                        COALESCE(SUM(i.attention), 0) AS attention
                 FROM items i
                 LEFT JOIN triage t
                        ON t.instance = i.instance AND t.native_id = i.native_id
                 WHERE t.dismissed_at IS NULL"
                .to_owned();
            let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
            sql.push_str(" AND i.instance = COALESCE(?, i.instance)");
            match instance {
                Some(instance) => params.push(Box::new(instance.to_owned())),
                None => params.push(Box::new(Option::<String>::None)),
            }
            if instance.is_none() {
                push_instance_filter(&mut sql, &mut params, "i.instance", enabled);
            }
            sql.push_str(" GROUP BY i.instance, i.kind, i.folder");
            let mut stmt = conn.prepare(&sql)?;
            let mut counts = Counts::default();
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
            let rows: Vec<(String, String, Option<String>, i64, i64, i64)> = stmt
                .query_map(&refs[..], count_row)?
                .collect::<rusqlite::Result<_>>()?;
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
                }
                *counts.per_instance.entry(inst).or_insert(0) += unread as u64;
            }
            Ok(counts)
        })
    }

    /// Conversation roll-ups for every conversation that has items,
    /// optionally restricted to one source instance (`source` is the
    /// items' `instance`). Grouped by `conversation_id` over rows where
    /// it is NOT NULL, ordered by latest activity first. Unread/attention
    /// counts match `counts()` semantics: dismissed items are excluded
    /// from both counts (a conversation whose items are all dismissed
    /// therefore drops out entirely). `label` is the `context_label`
    /// of the conversation's most recent item — the label a renamed
    /// conversation carries NOW, not a lexicographic max over history —
    /// falling back to the conversation id when the newest rows carry
    /// no label. Ties at the latest timestamp break deterministically
    /// on `native_id` (then `instance`), so the pick is stable.
    ///
    /// `enabled` is the unified-view allowlist, same tri-state
    /// contract as [`Store::page`] / [`Store::counts`]: `None` = all
    /// instances (back-compat), `Some(list)` = those instances only,
    /// `Some([])` = nothing. The allowlist *composes* with `source`
    /// (it is applied in addition to the `source` restriction), so a
    /// disabled source's conversations can never leak into the rail:
    /// with `source = None` only allowlisted instances roll up, and
    /// with `source = Some(x)` the result is empty unless `x` is
    /// itself allowlisted. Callers pass `Some(enabled_instances)`,
    /// mirroring `page_query`.
    ///
    /// Grouping is by `conversation_id` alone, and conversation ids
    /// are per instance (two workspaces can share a channel id).
    /// Callers must therefore pass `Some(source)`: with `source =
    /// None` the same id from two instances would merge into one
    /// roll-up, and selecting it would mix both instances' items.
    /// The app honours this by showing no channel roll-ups at all in
    /// the unified ("All sources") view. If a future caller needs an
    /// all-instances roll-up, group by `(instance, conversation_id)`
    /// and surface the instance.
    pub fn conversations(
        &self,
        source: Option<&str>,
        enabled: &Option<Vec<String>>,
    ) -> Result<Vec<ConversationSummary>> {
        self.with_read(|conn| {
            // One grouped query for the aggregates, plus a correlated
            // scalar subquery for the LATEST row's label: the newest
            // non-dismissed row in the group (occurred_at DESC, then
            // native_id DESC, instance DESC — the same deterministic
            // tie-break the comment above promises). The subquery
            // re-applies the dismissed/source/allowlist filters so the
            // label pool matches the counts pool exactly.
            let mut sql = "SELECT i.conversation_id,
                              (SELECT l.context_label
                                 FROM items l
                                 LEFT JOIN triage lt
                                        ON lt.instance = l.instance
                                       AND lt.native_id = l.native_id
                                WHERE l.conversation_id = i.conversation_id
                                  AND lt.dismissed_at IS NULL
                                  AND l.instance = COALESCE(?1, l.instance)"
                .to_owned();
            let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
            params.push(Box::new(source.map(str::to_owned)));
            // Allowlist inside the label subquery too (`l.instance`),
            // so the label pool matches the counts pool exactly in
            // every mode (unified-composed and single-source).
            {
                let mut sub = String::new();
                let mut sub_params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
                push_instance_filter(&mut sub, &mut sub_params, "l.instance", enabled);
                sql.push_str(&sub);
                params.extend(sub_params);
            }
            sql.push_str(
                "ORDER BY l.occurred_at DESC, l.native_id DESC,
                                         l.instance DESC
                                LIMIT 1) AS label,
                              COUNT(*) AS total,
                              SUM(i.version > COALESCE(t.read_below_version, 0)) AS unread,
                              COALESCE(SUM(i.attention), 0) AS attention,
                              MAX(i.occurred_at) AS latest_ts
                       FROM items i
                       LEFT JOIN triage t
                              ON t.instance = i.instance AND t.native_id = i.native_id
                       WHERE i.conversation_id IS NOT NULL
                         AND t.dismissed_at IS NULL
                         AND i.instance = COALESCE(?1, i.instance)",
            );
            // Outer allowlist composes with `source`: the grouped
            // rows are the visible pool, so a non-allowlisted
            // instance is excluded even when `source` names it.
            push_instance_filter(&mut sql, &mut params, "i.instance", enabled);
            sql.push_str(
                " GROUP BY i.conversation_id
                       ORDER BY latest_ts DESC, i.conversation_id ASC",
            );
            let mut stmt = conn.prepare(&sql)?;
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
            let mut summaries = Vec::new();
            let mut rows = stmt.query(&refs[..])?;
            while let Some(row) = rows.next()? {
                let conversation_id: String = row.get(0)?;
                let label: Option<String> = row.get(1)?;
                let unread: i64 = row.get(3)?;
                let attention: i64 = row.get(4)?;
                let latest_ts: String = row.get(5)?;
                summaries.push(ConversationSummary {
                    label: label.unwrap_or_else(|| conversation_id.clone()),
                    conversation_id,
                    unread,
                    attention,
                    latest_ts,
                });
            }
            Ok(summaries)
        })
    }

    /// An item and everything in its thread. The thread id is the item's
    /// own `thread_id`, or its `native_id` when `thread_id` IS NULL —
    /// socket-arrived parents carry no `thread_id` (their replies do),
    /// so a parent looked up by its `native_id` must still find the
    /// replies grouped under it. The group is every item sharing that
    /// effective thread id, plus the parent row itself
    /// (`native_id = thread_id`, matched even when the parent's own
    /// `thread_id` IS NULL); a standalone item returns just itself.
    /// Order preserves thread order: the parent first, then the rest by
    /// timestamp ascending.
    pub fn thread_for(&self, instance: &str, native_id: &str) -> Result<Vec<ItemRow>> {
        self.with_read(|conn| {
            let row: Option<Option<String>> = conn
                .query_row(
                    "SELECT thread_id FROM items WHERE instance = ?1 AND native_id = ?2",
                    rusqlite::params![instance, native_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(maybe_thread) = row else {
                return Ok(Vec::new());
            };
            // Effective thread id: the item's thread_id, else its own
            // native_id (socket-arrived parent case).
            let thread_id = maybe_thread.unwrap_or_else(|| native_id.to_owned());
            let sql = format!(
                "SELECT {ITEM_SELECT}, {TRIAGE_SELECT}
                 FROM items i
                 LEFT JOIN triage t
                        ON t.instance = i.instance AND t.native_id = i.native_id
                 WHERE i.instance = ?1
                   AND (i.native_id = ?2
                        OR i.thread_id = ?3
                        OR i.native_id = ?3)
                 ORDER BY CASE WHEN i.native_id = ?3 THEN 0 ELSE 1 END,
                          i.thread_order ASC, i.occurred_at ASC, i.native_id ASC"
            );
            query_rows(conn, &sql, &[&instance, &native_id, &thread_id])
        })
    }

    /// Full-text search across title and body (FTS5, external content).
    /// The query is sanitized to literal terms. `enabled` is the same
    /// allowlist contract as [`Store::page`], applied in SQL before the
    /// limit so disabled history can never crowd out enabled hits.
    pub fn search(
        &self,
        fts_query: &str,
        enabled: &Option<Vec<String>>,
        limit: u32,
    ) -> Result<Vec<ItemRow>> {
        let fts_query = sanitize_fts_query(fts_query);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }
        self.with_read(|conn| {
            let mut sql = format!(
                "SELECT {ITEM_SELECT}, {TRIAGE_SELECT}
                 FROM items_fts f
                 JOIN items i ON i.rowid = f.rowid
                 LEFT JOIN triage t
                        ON t.instance = i.instance AND t.native_id = i.native_id
                 WHERE items_fts MATCH ?"
            );
            let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
            params.push(Box::new(fts_query));
            push_instance_filter(&mut sql, &mut params, "i.instance", enabled);
            sql.push_str(" ORDER BY rank LIMIT ?");
            params.push(Box::new(limit.clamp(1, 200)));
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
            query_rows(conn, &sql, &refs)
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

    /// Mark a whole thread read in ONE transaction: the item at `key`
    /// plus every reply sharing its effective thread id (its own
    /// `thread_id`, or its `native_id` when that is NULL — the
    /// socket-arrived parent case), including the parent row
    /// (`native_id = thread_id`) even when the parent's `thread_id` IS
    /// NULL. A standalone item marks just itself. Marking a missing item
    /// is a silent no-op.
    pub fn mark_thread_read(&self, key: &ItemKey) -> Result<()> {
        self.with_tx(|tx| {
            let thread_id: Option<String> = tx
                .query_row(
                    "SELECT COALESCE(thread_id, native_id) FROM items
                     WHERE instance = ?1 AND native_id = ?2",
                    rusqlite::params![key.instance, key.native_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(Error::Sqlite)?;
            let Some(thread_id) = thread_id else {
                return Ok(());
            };
            // One upsert-select marks root + replies atomically; the
            // MAX() guard mirrors mark_read so a later-version row can
            // never be clobbered below its existing cutoff.
            tx.execute(
                "INSERT INTO triage (instance, native_id, read_below_version)
                 SELECT i.instance, i.native_id, i.version
                 FROM items i
                 WHERE i.instance = ?1
                   AND (i.native_id = ?2
                        OR i.thread_id = ?3
                        OR i.native_id = ?3)
                 ON CONFLICT (instance, native_id) DO UPDATE SET
                   read_below_version = MAX(read_below_version, excluded.read_below_version)",
                rusqlite::params![key.instance, key.native_id, thread_id],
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
        let hits = store.search("depl", &None, 50).expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].native_id, "1");

        let hits = store.search("kitc", &None, 50).expect("search");
        assert_eq!(hits.len(), 1, "body text is indexed");
        assert_eq!(hits[0].native_id, "2");

        // Multiple terms are ANDed.
        let hits = store.search("deploy broken", &None, 50).expect("search");
        assert_eq!(hits.len(), 1);
        assert!(store
            .search("deploy sandwiches", &None, 50)
            .unwrap()
            .is_empty());

        // Junk input never produces a broken MATCH query.
        assert!(store.search("", &None, 50).unwrap().is_empty());
        assert!(store.search("\" (( or", &None, 50).unwrap().is_empty());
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

        // ...and the unscoped path deletes whatever folder the row is
        // stored under (historical behavior for other plugins).
        write(&store, &moved, 1);
        let n = store
            .with_tx(|tx| apply_removals(tx, &[ItemKey::new("work-mail", "m1")]))
            .unwrap();
        assert_eq!(n, 1, "unscoped removal ignores the stored folder");
        assert!(store.get_item("work-mail", "m1").unwrap().is_none());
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
                record_snapshot_attempt(tx, "gh", "s1")?;
                record_snapshot_attempt(tx, "gh", "s2")?;
                record_snapshot_attempt(tx, "gl", "s3")?;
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
        // Attempt markers are swept with members — this is what keeps a
        // late SnapshotDone from a dead run a no-op after a restart.
        let attempts: i64 = store
            .with_read(|c| {
                c.query_row("SELECT COUNT(*) FROM snapshot_attempts", [], |r| r.get(0))
                    .map_err(crate::store::Error::Sqlite)
            })
            .unwrap();
        assert_eq!(attempts, 1, "only the other instance's attempt remains");
    }

    #[test]
    fn fts_indexes_title_and_body_and_skips_unread_touches() {
        let (_dir, store) = store();
        let mut i = item("gh", "n1", "deploy pipeline shattered");
        i.body = Body::plain("the release pipeline failed on main");
        write(&store, &i, 1);

        // Search by body term.
        let hits = store.search("pipeline", &None, 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].native_id, "n1");

        // An unread-only triage write must NOT inflate or disturb the index.
        store.mark_read(&ItemKey::new("gh", "n1")).unwrap();
        let hits2 = store.search("pipeline", &None, 10).unwrap();
        assert_eq!(hits2.len(), 1);
        assert!(!hits2[0].unread());

        // Content update re-indexes through the triggers: new body term is
        // findable, and the stale body term is gone (the title keeps
        // matching its own word, which is expected).
        let mut i2 = i.clone();
        i2.body = Body::plain("the canary rollout failed");
        write(&store, &i2, 2);
        assert_eq!(store.search("canary", &None, 10).unwrap().len(), 1);
        assert_eq!(
            store
                .search("MATCH never-appears anywhere", &None, 10)
                .unwrap()
                .len(),
            0,
            "sanity: no-op term"
        );

        // Deleting removes from the index.
        store
            .with_tx(|tx| apply_removals(tx, &[ItemKey::new("gh", "n1")]))
            .unwrap();
        assert_eq!(store.search("canary", &None, 10).unwrap().len(), 0);
        assert!(store.search("pipeline", &None, 10).unwrap().is_empty());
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
    fn enabled_instances_filter_hides_disabled_history() {
        let (_dir, store) = store();
        let base = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap();
        let base = base.with_timezone(&chrono::Utc);
        let mut on = item("slack-acme", "1", "on");
        on.occurred_at = base;
        write(&store, &on, 1);
        let mut off = item("demo", "2", "off");
        off.occurred_at = base + chrono::Duration::minutes(1);
        write(&store, &off, 1);

        // Unified view with only the enabled instance: history hidden.
        let page = store
            .page(&PageQuery {
                enabled_instances: Some(vec!["slack-acme".to_owned()]),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].instance, "slack-acme");

        // No allowlist (None) is the unfiltered back-compat default.
        let page = store
            .page(&PageQuery {
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.len(), 2);

        // Every source disabled: Some([]) must show NOTHING, not
        // everything — the empty allowlist is an explicit empty set.
        let page = store
            .page(&PageQuery {
                enabled_instances: Some(vec![]),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert!(page.is_empty(), "all-disabled unified view is empty");

        // Explicitly selecting the disabled instance still finds its
        // history (filter only applies to the unified view).
        let page = store
            .page(&PageQuery {
                instance: Some("demo".to_owned()),
                enabled_instances: Some(vec!["slack-acme".to_owned()]),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].instance, "demo");

        // Combined filters bind in order: kind + allowlist + unread.
        let kind_page = store
            .page(&PageQuery {
                enabled_instances: Some(vec!["slack-acme".to_owned(), "demo".to_owned()]),
                kind: Some(EventKind::Mail),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert!(kind_page.is_empty(), "both items are reviews, not mail");
        let unread_page = store
            .page(&PageQuery {
                enabled_instances: Some(vec!["demo".to_owned()]),
                unread_only: true,
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(unread_page.len(), 1);
        assert_eq!(unread_page[0].instance, "demo");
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

        let counts = store.counts(None, &None).unwrap();
        assert_eq!(counts.per_folder.get("work-mail\0inbox"), Some(&2));
        assert_eq!(counts.per_folder.get("work-mail\0sentitems"), Some(&1));
        assert_eq!(counts.per_folder.len(), 2, "folderless items excluded");

        store.mark_read(&ItemKey::new("work-mail", "m1")).unwrap();
        let counts = store.counts(Some("work-mail"), &None).unwrap();
        assert_eq!(
            counts.per_folder.get("work-mail\0inbox"),
            Some(&1),
            "read mail drops out"
        );
        assert_eq!(counts.per_folder.get("work-mail\0sentitems"), Some(&1));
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

        let counts = store.counts(None, &None).unwrap();
        assert_eq!(counts.per_folder.get("mail-a\0inbox"), Some(&1));
        assert_eq!(counts.per_folder.get("mail-b\0inbox"), Some(&2));
        assert_eq!(
            counts.per_folder.len(),
            2,
            "each instance keeps its own inbox"
        );

        let counts = store.counts(Some("mail-b"), &None).unwrap();
        assert_eq!(counts.per_folder.len(), 1);
        assert_eq!(counts.per_folder.get("mail-b\0inbox"), Some(&2));
    }

    #[test]
    fn legacy_mail_folder_backfill_scopes_to_instance_mail_and_null() {
        let (_dir, store) = store();
        // Pre-0003 mail: NULL folder, the rows the helper must label.
        let mut legacy = item("work-mail", "old1", "legacy");
        legacy.kind = EventKind::Mail;
        legacy.folder = None;
        write(&store, &legacy, 1);
        // Same instance, already foldered: must keep its folder.
        let mut filed = item("work-mail", "new1", "filed");
        filed.kind = EventKind::Mail;
        filed.folder = Some("sentitems".into());
        write(&store, &filed, 1);
        // Other mail instance with NULL folder: must stay NULL.
        let mut other = item("other-mail", "old2", "other");
        other.kind = EventKind::Mail;
        other.folder = None;
        write(&store, &other, 1);
        // Non-mail row of the same instance name: must stay folderless.
        let mut slack = item("work-mail", "chat1", "chat");
        slack.folder = None;
        write(&store, &slack, 1);

        let changed = store
            .backfill_legacy_mail_folder("work-mail", "archive")
            .expect("backfill");
        assert_eq!(
            changed, 1,
            "only the NULL-foldered mail row of the instance"
        );

        let row = store.get_item("work-mail", "old1").unwrap().unwrap();
        assert_eq!(row.folder.as_deref(), Some("archive"));
        let row = store.get_item("work-mail", "new1").unwrap().unwrap();
        assert_eq!(row.folder.as_deref(), Some("sentitems"));
        let row = store.get_item("other-mail", "old2").unwrap().unwrap();
        assert_eq!(row.folder, None);
        let row = store.get_item("work-mail", "chat1").unwrap().unwrap();
        assert_eq!(row.folder, None, "non-mail rows stay folderless");

        assert_eq!(
            store
                .backfill_legacy_mail_folder("work-mail", "archive")
                .unwrap(),
            0,
            "re-running is a no-op"
        );
    }

    #[test]
    fn counts_aggregate_per_instance_and_kind() {
        let (_dir, store) = store();
        write(&store, &item("gh", "1", "t"), 1);
        let mut other = item("gl", "1", "t");
        other.kind = EventKind::Mail;
        other.attention = true;
        write(&store, &other, 1);
        let counts = store.counts(None, &None).unwrap();
        assert_eq!(counts.total, 2);
        assert_eq!(counts.unread, 2);
        assert_eq!(counts.attention, 1);
        assert_eq!(counts.per_instance.get("gh"), Some(&1));
        assert_eq!(counts.per_instance.get("gl"), Some(&1));
        assert_eq!(counts.per_kind.get("review"), Some(&1));
        assert_eq!(counts.per_kind.get("mail"), Some(&1));
    }

    #[test]
    fn counts_exclude_disabled_instances_in_unified_view() {
        let (_dir, store) = store();
        let mut on = item("slack-acme", "1", "on");
        on.attention = true;
        write(&store, &on, 1);
        let mut off = item("demo", "2", "off");
        off.kind = EventKind::Mail;
        off.attention = true;
        write(&store, &off, 1);

        // Unified, one enabled source: only its counters move.
        let enabled = Some(vec!["slack-acme".to_owned()]);
        let counts = store.counts(None, &enabled).unwrap();
        assert_eq!(counts.total, 1);
        assert_eq!(counts.unread, 1);
        assert_eq!(counts.attention, 1);
        assert_eq!(counts.per_instance.get("slack-acme"), Some(&1));
        assert!(!counts.per_instance.contains_key("demo"));
        assert!(!counts.per_kind.contains_key("mail"));

        // All disabled: zeros everywhere, not the full history.
        let counts = store.counts(None, &Some(vec![])).unwrap();
        assert_eq!(counts.total, 0);
        assert_eq!(counts.unread, 0);
        assert!(counts.per_instance.is_empty());
        assert!(counts.per_kind.is_empty());

        // Explicit instance selection bypasses the allowlist.
        let counts = store
            .counts(Some("demo"), &Some(vec!["slack-acme".to_owned()]))
            .unwrap();
        assert_eq!(counts.total, 1);
        assert_eq!(counts.per_instance.get("demo"), Some(&1));
    }

    #[test]
    fn search_filters_enabled_instances_before_limit() {
        let (_dir, store) = store();
        // One enabled hit buried under a wave of disabled-history hits:
        // with SQL-side filtering the enabled row survives the limit.
        let mut on = item("slack-acme", "on-1", "pipeline green");
        on.occurred_at = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        write(&store, &on, 1);
        for i in 0..30 {
            let mut off = item("demo", &format!("off-{i}"), "pipeline red");
            off.occurred_at = on.occurred_at + chrono::Duration::hours(i as i64 + 1);
            write(&store, &off, 1);
        }

        let hits = store
            .search("pipeline", &Some(vec!["slack-acme".to_owned()]), 5)
            .unwrap();
        assert_eq!(hits.len(), 1, "enabled hit must not be crowded out");
        assert_eq!(hits[0].instance, "slack-acme");

        let all = store.search("pipeline", &None, 5).unwrap();
        assert_eq!(all.len(), 5, "unfiltered search still caps at limit");

        let none = store.search("pipeline", &Some(vec![]), 5).unwrap();
        assert!(none.is_empty(), "all-disabled search is empty");
    }

    #[test]
    fn migration_0002_applies_on_pre_0002_database() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("legacy.sqlite3");

        // Build a DB exactly as migration 0001 left it: schema_migrations
        // holds only version 1, items has no conversation columns, and a
        // legacy row predates the columns.
        {
            let conn = Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS schema_migrations (
                     version    INTEGER PRIMARY KEY,
                     applied_at TEXT NOT NULL
                 )",
            )
            .expect("bootstrap");
            conn.execute_batch(include_str!("../migrations/0001_init.sql"))
                .expect("0001");
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at)
                 VALUES (1, '2026-01-01T00:00:00.000Z')",
                [],
            )
            .expect("record 0001");
            conn.execute(
                "INSERT INTO items (instance, native_id, kind, actor, title_md, body_md,
                                    occurred_at, first_seen_at)
                 VALUES ('slack', 'old1', 'message', 'Wael', 'legacy title', 'body',
                         '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
                [],
            )
            .expect("legacy row");
        }

        // Reopening through the store applies 0002 on top.
        let store = Store::open(Some(&path)).expect("open applies migration");
        let row = store
            .get_item("slack", "old1")
            .expect("get")
            .expect("row survives");
        assert_eq!(row.title_md, "legacy title");
        assert_eq!(
            row.conversation_id, None,
            "legacy rows keep NULL conversation"
        );
        assert_eq!(row.context_label, None);

        // New conversation-tagged writes round-trip through the new columns.
        let mut it = item("slack", "new1", "fresh");
        it.conversation_id = Some("C1".into());
        it.context_label = Some("#eng".into());
        write(&store, &it, 1);
        let row2 = store
            .get_item("slack", "new1")
            .expect("get")
            .expect("new row");
        assert_eq!(row2.conversation_id.as_deref(), Some("C1"));
        assert_eq!(row2.context_label.as_deref(), Some("#eng"));

        // Unfiltered pages still see legacy rows; the conversation scope
        // only groups the tagged ones.
        let page = store
            .page(&PageQuery {
                limit: 10,
                ..Default::default()
            })
            .expect("page");
        assert_eq!(page.len(), 2);
        let convs = store.conversations(None, &None).expect("conversations");
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].conversation_id, "C1");
        assert_eq!(convs[0].label, "#eng");

        // Re-running migrations stays a no-op (idempotent).
        store.run_migrations().expect("re-run");
        let n: i64 = store
            .with_read(|c| {
                c.query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
                    .map_err(Error::Sqlite)
            })
            .expect("count");
        assert_eq!(n, MIGRATIONS.len() as i64);
    }

    #[test]
    fn migration_0003_applies_on_slack_0002_database() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("slack0002.sqlite3");

        // Build a DB exactly as Slack's 0002 left it: versions 1 and 2
        // recorded, conversation columns present, no mail columns yet.
        // A legacy mail row predates the folder column.
        {
            let conn = Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS schema_migrations (
                     version    INTEGER PRIMARY KEY,
                     applied_at TEXT NOT NULL
                 )",
            )
            .expect("bootstrap");
            conn.execute_batch(include_str!("../migrations/0001_init.sql"))
                .expect("0001");
            conn.execute_batch(include_str!("../migrations/0002_conversations.sql"))
                .expect("0002 conversations");
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at)
                 VALUES (1, '2026-01-01T00:00:00.000Z'), (2, '2026-01-02T00:00:00.000Z')",
                [],
            )
            .expect("record 0001+0002");
            conn.execute(
                "INSERT INTO items (instance, native_id, kind, actor, title_md, body_md,
                                    conversation_id, context_label,
                                    occurred_at, first_seen_at)
                 VALUES ('slack', 's1', 'message', 'Wael', 'chat', 'body',
                         'C1', '#eng', '2026-01-01T00:00:00.000Z',
                         '2026-01-01T00:00:00.000Z')",
                [],
            )
            .expect("slack row");
            conn.execute(
                "INSERT INTO items (instance, native_id, kind, actor, title_md, body_md,
                                    occurred_at, first_seen_at)
                 VALUES ('work-mail', 'm1', 'mail', 'Dana', 'legacy mail', 'body',
                         '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
                [],
            )
            .expect("legacy mail row");
        }

        // Reopening through the store applies 0003 on top: mail columns
        // appear, the legacy mail row stays NULL-foldered (the app backfills
        // it from config), and the Slack conversation row is untouched.
        let store = Store::open(Some(&path)).expect("open applies 0003");
        let slack = store.get_item("slack", "s1").expect("get").expect("row");
        assert_eq!(slack.conversation_id.as_deref(), Some("C1"));
        assert_eq!(slack.context_label.as_deref(), Some("#eng"));
        assert_eq!(slack.folder, None, "non-mail stays folderless");

        let mail = store
            .get_item("work-mail", "m1")
            .expect("get")
            .expect("row survives");
        assert_eq!(mail.folder, None, "legacy folder is unknown in SQL");
        assert_eq!(
            store
                .backfill_legacy_mail_folder("work-mail", "archive")
                .expect("config backfill"),
            1
        );
        let mail = store
            .get_item("work-mail", "m1")
            .expect("get")
            .expect("row");
        assert_eq!(mail.folder.as_deref(), Some("archive"));
        assert!(mail.recipients.is_empty());
        assert!(mail.attachments.is_empty());

        // New mail-tagged writes round-trip through the 0003 columns, and
        // re-running migrations stays a no-op (idempotent).
        let mut fresh = item("work-mail", "m2", "fresh mail");
        fresh.kind = EventKind::Mail;
        fresh.folder = Some("sentitems".into());
        fresh.recipients = vec!["Pat Doe".into()];
        write(&store, &fresh, 1);
        let row = store
            .get_item("work-mail", "m2")
            .expect("get")
            .expect("row");
        assert_eq!(row.folder.as_deref(), Some("sentitems"));
        assert_eq!(row.recipients, vec!["Pat Doe".to_owned()]);

        store.run_migrations().expect("re-run");
        let n: i64 = store
            .with_read(|c| {
                c.query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
                    .map_err(Error::Sqlite)
            })
            .expect("count");
        assert_eq!(n, MIGRATIONS.len() as i64);
    }

    #[test]
    fn migrations_apply_in_order_from_main_database() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("main.sqlite3");

        // Build a DB exactly as main left it: only migration 0001 recorded,
        // with a legacy mail row that has no folder column yet.
        {
            let conn = Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS schema_migrations (
                     version    INTEGER PRIMARY KEY,
                     applied_at TEXT NOT NULL
                 )",
            )
            .expect("bootstrap");
            conn.execute_batch(include_str!("../migrations/0001_init.sql"))
                .expect("0001");
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at)
                 VALUES (1, '2026-01-01T00:00:00.000Z')",
                [],
            )
            .expect("record 0001");
            conn.execute(
                "INSERT INTO items (instance, native_id, kind, actor, title_md, body_md,
                                    occurred_at, first_seen_at)
                 VALUES ('work-mail', 'm1', 'mail', 'Dana', 'legacy', 'body',
                         '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
                [],
            )
            .expect("legacy mail row");
        }

        // Reopening applies 0002 (conversations), 0003 (mail), 0004
        // (snapshot attempts) in version order.
        let store = Store::open(Some(&path)).expect("open applies 0002..0004");
        let versions: Vec<i64> = store
            .with_read(|c| {
                let mut stmt = c
                    .prepare("SELECT version FROM schema_migrations ORDER BY version")
                    .map_err(Error::Sqlite)?;
                let rows = stmt
                    .query_map([], |r| r.get(0))
                    .map_err(Error::Sqlite)?
                    .collect::<std::result::Result<Vec<i64>, _>>()
                    .map_err(Error::Sqlite)?;
                Ok(rows)
            })
            .expect("versions");
        assert_eq!(versions, vec![1, 2, 3, 4]);

        // Conversation columns (0002) work.
        let mut conv = item("slack", "c1", "chat");
        conv.conversation_id = Some("C1".into());
        conv.context_label = Some("#eng".into());
        write(&store, &conv, 1);
        let row = store.get_item("slack", "c1").unwrap().unwrap();
        assert_eq!(row.conversation_id.as_deref(), Some("C1"));

        // Mail columns (0003) work; the pre-existing mail row stays NULL.
        let legacy = store.get_item("work-mail", "m1").unwrap().unwrap();
        assert_eq!(legacy.folder, None);
        let mut mail = item("work-mail", "m2", "fresh");
        mail.kind = EventKind::Mail;
        mail.folder = Some("inbox".into());
        mail.recipients = vec!["Pat Doe".into()];
        write(&store, &mail, 1);
        let row = store.get_item("work-mail", "m2").unwrap().unwrap();
        assert_eq!(row.folder.as_deref(), Some("inbox"));
        assert_eq!(row.recipients, vec!["Pat Doe".to_owned()]);

        // Snapshot attempts (0004) table exists and round-trips.
        store
            .with_tx(|tx| {
                record_snapshot_attempt(tx, "work-mail", "snap-1")?;
                assert!(snapshot_attempt_exists(tx, "work-mail", "snap-1")?);
                Ok(())
            })
            .expect("attempts");

        // Re-running migrations is idempotent.
        store.run_migrations().expect("re-run");
        let versions_after: Vec<i64> = store
            .with_read(|c| {
                let mut stmt = c
                    .prepare("SELECT version FROM schema_migrations ORDER BY version")
                    .map_err(Error::Sqlite)?;
                let rows = stmt
                    .query_map([], |r| r.get(0))
                    .map_err(Error::Sqlite)?
                    .collect::<std::result::Result<Vec<i64>, _>>()
                    .map_err(Error::Sqlite)?;
                Ok(rows)
            })
            .expect("versions");
        assert_eq!(versions_after, vec![1, 2, 3, 4]);
    }

    #[test]
    fn migration_0004_applies_on_pre_0004_database() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("pre0004.sqlite3");

        // Build a DB exactly as migrations 0001..=0003 left it, with a
        // staged member row under the old schema.
        {
            let conn = Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS schema_migrations (
                     version    INTEGER PRIMARY KEY,
                     applied_at TEXT NOT NULL
                 )",
            )
            .expect("bootstrap");
            conn.execute_batch(include_str!("../migrations/0001_init.sql"))
                .expect("0001");
            conn.execute_batch(include_str!("../migrations/0002_conversations.sql"))
                .expect("0002 conversations");
            conn.execute_batch(include_str!("../migrations/0003_item_mail_fields.sql"))
                .expect("0003 mail fields");
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at)
                 VALUES (1, '2026-01-01T00:00:00.000Z'),
                        (2, '2026-01-02T00:00:00.000Z'),
                        (3, '2026-01-03T00:00:00.000Z')",
                [],
            )
            .expect("record 0001..=0003");
            conn.execute(
                "INSERT INTO items (instance, native_id, kind, actor, title_md, body_md,
                                    occurred_at, first_seen_at)
                 VALUES ('gh', 'old1', 'review', 'Wael', 'legacy', 'body',
                         '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
                [],
            )
            .expect("legacy row");
            conn.execute(
                "INSERT INTO snapshot_members (instance, snapshot_id, native_id)
                 VALUES ('gh', 'snap-old', 'old1')",
                [],
            )
            .expect("staged member");
        }

        // Reopening through the store applies 0004: the attempts table
        // exists and starts empty, existing data is untouched, and the
        // old members row survives (the supervisor sweeps it).
        let store = Store::open(Some(&path)).expect("open applies 0004");
        assert!(store.get_item("gh", "old1").unwrap().is_some());
        let attempts: i64 = store
            .with_read(|c| {
                c.query_row("SELECT COUNT(*) FROM snapshot_attempts", [], |r| r.get(0))
                    .map_err(crate::store::Error::Sqlite)
            })
            .expect("attempts table exists");
        assert_eq!(attempts, 0);
        let members: i64 = store
            .with_read(|c| {
                c.query_row("SELECT COUNT(*) FROM snapshot_members", [], |r| r.get(0))
                    .map_err(crate::store::Error::Sqlite)
            })
            .unwrap();
        assert_eq!(members, 1, "pre-0004 staging survives the upgrade");

        // The new helpers round-trip, and re-running stays a no-op.
        store
            .with_tx(|tx| {
                record_snapshot_attempt(tx, "gh", "snap-new")?;
                record_snapshot_attempt(tx, "gh", "snap-new")?; // idempotent
                assert!(snapshot_attempt_exists(tx, "gh", "snap-new")?);
                assert!(!snapshot_attempt_exists(tx, "gh", "snap-old")?);
                clear_snapshot_staging(tx, "gh", "snap-new")?;
                assert!(!snapshot_attempt_exists(tx, "gh", "snap-new")?);
                Ok(())
            })
            .unwrap();
        store.run_migrations().expect("re-run");
        let n: i64 = store
            .with_read(|c| {
                c.query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
                    .map_err(crate::store::Error::Sqlite)
            })
            .expect("count");
        assert_eq!(n, MIGRATIONS.len() as i64);
    }

    #[test]
    fn page_conversation_filter() {
        let (_dir, store) = store();
        let base = Utc::now() - chrono::Duration::hours(3);
        for (i, (native, conv)) in [
            ("a", Some("C1")),
            ("b", Some("C1")),
            ("c", Some("C2")),
            ("d", None),
        ]
        .iter()
        .enumerate()
        {
            let mut it = item("slack", native, "t");
            it.occurred_at = base + chrono::Duration::minutes(i as i64 * 10);
            it.conversation_id = conv.map(str::to_owned);
            it.context_label = conv.map(|_| "#eng".to_owned());
            write(&store, &it, 1);
        }

        let only_c1 = store
            .page(&PageQuery {
                conversation_id: Some("C1".into()),
                limit: 10,
                ..Default::default()
            })
            .expect("page C1");
        assert_eq!(
            only_c1
                .iter()
                .map(|r| r.native_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "a"],
            "newest first within the conversation"
        );

        let unknown = store
            .page(&PageQuery {
                conversation_id: Some("nope".into()),
                limit: 10,
                ..Default::default()
            })
            .expect("page unknown");
        assert!(unknown.is_empty());

        // Default (None) is unfiltered: legacy NULL rows included.
        let all = store
            .page(&PageQuery {
                limit: 10,
                ..Default::default()
            })
            .expect("page all");
        assert_eq!(all.len(), 4);
    }

    #[test]
    fn conversations_aggregate_unread_attention_and_order() {
        let (_dir, store) = store();
        let base = Utc::now() - chrono::Duration::hours(3);
        let at = |mins: i64| base + chrono::Duration::minutes(mins);

        // C-eng (slack): m1 attention+unread, m2 read below, m3
        // attention+unread, m4 dismissed (must not inflate counts/latest).
        let mut m1 = item("slack", "C-eng:m1", "t");
        m1.conversation_id = Some("C-eng".into());
        m1.context_label = Some("#eng".into());
        m1.attention = true;
        m1.occurred_at = at(0);
        write(&store, &m1, 1);

        let mut m2 = item("slack", "C-eng:m2", "t");
        m2.conversation_id = Some("C-eng".into());
        m2.context_label = Some("#eng".into());
        m2.occurred_at = at(10);
        write(&store, &m2, 1);
        store.mark_read(&ItemKey::new("slack", "C-eng:m2")).unwrap();

        let mut m3 = item("slack", "C-eng:m3", "t");
        m3.conversation_id = Some("C-eng".into());
        m3.context_label = Some("#eng".into());
        m3.attention = true;
        m3.occurred_at = at(20);
        write(&store, &m3, 1);

        let mut m4 = item("slack", "C-eng:m4", "t");
        m4.conversation_id = Some("C-eng".into());
        m4.context_label = Some("#eng".into());
        m4.attention = true;
        m4.occurred_at = at(35);
        write(&store, &m4, 1);
        store.dismiss(&ItemKey::new("slack", "C-eng:m4")).unwrap();

        // D-dm (slack): latest overall (+30m), no label -> falls back to id.
        let mut d1 = item("slack", "D-dm:d1", "t");
        d1.conversation_id = Some("D-dm".into());
        d1.attention = true;
        d1.occurred_at = at(30);
        write(&store, &d1, 1);

        // C-other (gitlab): +15m, labelled, plain unread.
        let mut g1 = item("gl", "C-other:g1", "t");
        g1.conversation_id = Some("C-other".into());
        g1.context_label = Some("@review".into());
        g1.occurred_at = at(15);
        write(&store, &g1, 1);

        // Legacy NULL-conversation row, newest of all: never grouped.
        let mut legacy = item("slack", "legacy", "t");
        legacy.occurred_at = at(40);
        write(&store, &legacy, 1);

        let all = store.conversations(None, &None).expect("conversations");
        assert_eq!(all.len(), 3, "legacy NULL row excluded");
        // Latest activity first: D-dm (+30m) > C-eng (+20m; the dismissed
        // +35m row does not count) > C-other (+15m).
        assert_eq!(
            all.iter()
                .map(|c| c.conversation_id.as_str())
                .collect::<Vec<_>>(),
            vec!["D-dm", "C-eng", "C-other"]
        );
        assert_eq!(all[0].label, "D-dm", "no label anywhere -> id fallback");
        assert_eq!(all[0].unread, 1);
        assert_eq!(all[0].attention, 1);
        assert_eq!(all[1].label, "#eng");
        assert_eq!(all[1].unread, 2, "m1 + m3; m2 read, m4 dismissed");
        assert_eq!(all[1].attention, 2, "m1 + m3; dismissed m4 excluded");
        assert_eq!(all[1].latest_ts, to_rfc3339(at(20)));
        assert_eq!(all[2].label, "@review");
        assert_eq!(all[2].unread, 1);
        assert_eq!(all[2].attention, 0);

        // Source restriction scopes the grouping to one instance.
        let slack_only = store
            .conversations(Some("slack"), &None)
            .expect("slack convs");
        assert_eq!(
            slack_only
                .iter()
                .map(|c| c.conversation_id.as_str())
                .collect::<Vec<_>>(),
            vec!["D-dm", "C-eng"]
        );
        let gl_only = store.conversations(Some("gl"), &None).expect("gl convs");
        assert_eq!(gl_only.len(), 1);
        assert_eq!(gl_only[0].conversation_id, "C-other");
        assert!(store.conversations(Some("nope"), &None).unwrap().is_empty());

        // Unified-view allowlist: unlisted instances' conversations never
        // leak; an explicit source bypasses the allowlist either way.
        let allowed = Some(vec!["slack".to_owned()]);
        let allowlisted = store.conversations(None, &allowed).expect("allowlisted");
        assert_eq!(
            allowlisted
                .iter()
                .map(|c| c.conversation_id.as_str())
                .collect::<Vec<_>>(),
            vec!["D-dm", "C-eng"]
        );
        assert!(store
            .conversations(None, &Some(Vec::new()))
            .unwrap()
            .is_empty());
        // The allowlist composes with an explicit source too: a
        // non-allowlisted instance never resurrects even when named.
        assert!(store
            .conversations(Some("gl"), &Some(Vec::new()))
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .conversations(Some("gl"), &None)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn conversations_label_is_latest_rows_label_not_lexicographic_max() {
        let (_dir, store) = store();
        let base = Utc::now() - chrono::Duration::hours(3);
        let at = |mins: i64| base + chrono::Duration::minutes(mins);

        // Renamed channel: the NEWEST row carries "#eng-new", an older
        // row carries the lexicographically GREATER stale "#zzz-old"
        // (MAX(context_label) would wrongly pick it), and the oldest
        // carries the pre-rename "#eng-old".
        let mut oldest = item("slack", "C1:m1", "t");
        oldest.conversation_id = Some("C1".into());
        oldest.context_label = Some("#eng-old".into());
        oldest.occurred_at = at(0);
        write(&store, &oldest, 1);

        let mut stale_max = item("slack", "C1:m2", "t");
        stale_max.conversation_id = Some("C1".into());
        stale_max.context_label = Some("#zzz-old".into());
        stale_max.occurred_at = at(10);
        write(&store, &stale_max, 1);

        let mut newest = item("slack", "C1:m3", "t");
        newest.conversation_id = Some("C1".into());
        newest.context_label = Some("#eng-new".into());
        newest.occurred_at = at(20);
        write(&store, &newest, 1);

        // Tie-break: two rows at the SAME newest timestamp; the larger
        // native_id's label wins deterministically. (native_id
        // "C1:m3" > "C1:m2b", so "#eng-new" still wins here.)
        let mut tie = item("slack", "C1:m2b", "t");
        tie.conversation_id = Some("C1".into());
        tie.context_label = Some("#tie-loser".into());
        tie.occurred_at = at(20);
        write(&store, &tie, 1);

        // No label anywhere (newest row labelless): id fallback.
        let mut bare = item("slack", "D1:m1", "t");
        bare.conversation_id = Some("D1".into());
        bare.occurred_at = at(30);
        write(&store, &bare, 1);

        let convs = store
            .conversations(Some("slack"), &None)
            .expect("conversations");
        let c1 = convs.iter().find(|c| c.conversation_id == "C1").unwrap();
        assert_eq!(
            c1.label, "#eng-new",
            "latest row's label wins (not MAX(), not the tie loser)"
        );
        let d1 = convs.iter().find(|c| c.conversation_id == "D1").unwrap();
        assert_eq!(d1.label, "D1", "labelless conversation falls back to id");
    }

    #[test]
    fn conversations_enabled_allowlist_composes_with_source() {
        let (_dir, store) = store();
        let base = Utc::now() - chrono::Duration::hours(3);
        let at = |mins: i64| base + chrono::Duration::minutes(mins);

        // One enabled-instance conversation (slack) and one from a
        // "disabled" instance (demo) — the regression case: the app's
        // unified view (source = None) must not leak demo's channels
        // into the rail.
        let mut on = item("slack", "C-on:m1", "t");
        on.conversation_id = Some("C-on".into());
        on.context_label = Some("#on".into());
        on.occurred_at = at(10);
        write(&store, &on, 1);

        let mut off = item("demo", "C-off:m1", "t");
        off.conversation_id = Some("C-off".into());
        off.context_label = Some("#off".into());
        off.occurred_at = at(20);
        write(&store, &off, 1);

        let slack_only_list = Some(vec!["slack".to_owned()]);

        // Tri-state: None = all (back-compat), Some(list) = those only,
        // Some([]) = nothing.
        let all = store.conversations(None, &None).expect("all");
        assert_eq!(
            all.iter()
                .map(|c| c.conversation_id.as_str())
                .collect::<Vec<_>>(),
            vec!["C-off", "C-on"],
            "None allowlist keeps every instance (latest first)"
        );

        let filtered = store
            .conversations(None, &slack_only_list)
            .expect("filtered");
        assert_eq!(
            filtered
                .iter()
                .map(|c| c.conversation_id.as_str())
                .collect::<Vec<_>>(),
            vec!["C-on"],
            "allowlist hides the disabled instance's conversation"
        );

        assert!(
            store
                .conversations(None, &Some(vec![]))
                .expect("empty allowlist")
                .is_empty(),
            "Some([]) (every source disabled) shows nothing"
        );

        // Composition: an explicit source must not resurrect a
        // non-allowlisted instance, and an allowlisted source keeps
        // working when named explicitly.
        assert!(
            store
                .conversations(Some("demo"), &slack_only_list)
                .expect("composed empty")
                .is_empty(),
            "explicit disabled source + allowlist excluding it = empty"
        );
        let demo_all = store
            .conversations(Some("demo"), &None)
            .expect("demo unfiltered");
        assert_eq!(demo_all.len(), 1);
        assert_eq!(demo_all[0].conversation_id, "C-off");

        let slack_named = store
            .conversations(Some("slack"), &slack_only_list)
            .expect("slack named + allowlisted");
        assert_eq!(slack_named.len(), 1);
        assert_eq!(slack_named[0].conversation_id, "C-on");
        assert_eq!(slack_named[0].label, "#on");
    }

    #[test]
    fn thread_for_includes_socket_arrived_parent() {
        let (_dir, store) = store();
        let base = Utc::now() - chrono::Duration::hours(1);

        // Socket-arrived parent: thread_id IS NULL, native_id is its own ts.
        let mut parent = item("slack", "C1:1000", "question");
        parent.thread_id = None;
        parent.thread_order = Some(1000);
        parent.occurred_at = base;
        write(&store, &parent, 1);

        // Replies carry thread_id = "C1:1000". thread_order runs opposite
        // to occurred_at on purpose: parent-first, then thread_order.
        let mut late = item("slack", "C1:1001", "written first, ts later");
        late.thread_id = Some("C1:1000".into());
        late.thread_order = Some(1002);
        late.occurred_at = base + chrono::Duration::minutes(2);
        write(&store, &late, 1);

        let mut early = item("slack", "C1:1002", "ts earlier, order first");
        early.thread_id = Some("C1:1000".into());
        early.thread_order = Some(1001);
        early.occurred_at = base + chrono::Duration::minutes(1);
        write(&store, &early, 1);

        // An unrelated standalone item in the same instance.
        let mut solo = item("slack", "C1:2000", "elsewhere");
        solo.thread_id = None;
        solo.occurred_at = base + chrono::Duration::minutes(3);
        write(&store, &solo, 1);

        // Looked up by the parent's native_id (thread_id NULL on the row):
        // the parent itself must lead, followed by replies in thread
        // order even though the parent matched no thread_id predicate.
        let thread = store.thread_for("slack", "C1:1000").expect("thread");
        assert_eq!(
            thread
                .iter()
                .map(|r| r.native_id.as_str())
                .collect::<Vec<_>>(),
            vec!["C1:1000", "C1:1002", "C1:1001"]
        );
        assert!(
            thread[0].thread_id.is_none(),
            "parent row kept despite NULL thread_id"
        );

        // The same group is reachable from a reply.
        let from_reply = store.thread_for("slack", "C1:1001").expect("thread");
        assert_eq!(
            from_reply
                .iter()
                .map(|r| r.native_id.as_str())
                .collect::<Vec<_>>(),
            vec!["C1:1000", "C1:1002", "C1:1001"]
        );

        // Standalone items still return just themselves.
        let solo_thread = store.thread_for("slack", "C1:2000").expect("solo");
        assert_eq!(solo_thread.len(), 1);
        assert_eq!(solo_thread[0].native_id, "C1:2000");
    }

    #[test]
    fn mark_thread_read_marks_whole_thread_atomically() {
        let (_dir, store) = store();
        let base = Utc::now() - chrono::Duration::hours(1);

        let mut parent = item("slack", "C1:1000", "question");
        parent.thread_id = None; // socket-arrived parent
        parent.occurred_at = base;
        write(&store, &parent, 1);

        let mut r1 = item("slack", "C1:1001", "a1");
        r1.thread_id = Some("C1:1000".into());
        r1.occurred_at = base + chrono::Duration::minutes(1);
        write(&store, &r1, 1);

        let mut r2 = item("slack", "C1:1002", "a2");
        r2.thread_id = Some("C1:1000".into());
        r2.occurred_at = base + chrono::Duration::minutes(2);
        write(&store, &r2, 1);

        let mut solo = item("slack", "C1:2000", "elsewhere");
        solo.thread_id = None;
        solo.occurred_at = base + chrono::Duration::minutes(3);
        write(&store, &solo, 1);

        // From the socket parent's key: root + both replies read, solo not.
        store
            .mark_thread_read(&ItemKey::new("slack", "C1:1000"))
            .expect("mark thread");
        for native in ["C1:1000", "C1:1001", "C1:1002"] {
            let row = store.get_item("slack", native).unwrap().unwrap();
            assert!(!row.unread(), "{native} read");
        }
        assert!(store
            .get_item("slack", "C1:2000")
            .unwrap()
            .unwrap()
            .unread());

        // Re-unread one reply, then mark from that reply's key: the whole
        // thread (including the NULL-thread_id parent) goes read again.
        store
            .mark_unread(&ItemKey::new("slack", "C1:1002"))
            .unwrap();
        assert!(store
            .get_item("slack", "C1:1002")
            .unwrap()
            .unwrap()
            .unread());
        store
            .mark_thread_read(&ItemKey::new("slack", "C1:1002"))
            .expect("mark from reply");
        for native in ["C1:1000", "C1:1001", "C1:1002"] {
            let row = store.get_item("slack", native).unwrap().unwrap();
            assert!(!row.unread(), "{native} read again");
        }

        // Missing items are a silent no-op, like mark_read's successors.
        store
            .mark_thread_read(&ItemKey::new("slack", "nope"))
            .expect("missing is a no-op");
    }
}
