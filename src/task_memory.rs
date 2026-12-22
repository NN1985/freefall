//! Opt-in Skydive task state. Never interpret sealed fields or execute archived commands.
//! See docs/protocol.md for wire evidence and unverified assumptions.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::{Compression, write::GzEncoder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const CHUNK: usize = 32 * 1024;
const PAGE: usize = 200;
const MAX_STORE: usize = 32 << 20;
const MAX_SNAPSHOT: usize = 7 << 20;
const MAX_ITEMS: usize = 10_000;
const MAX_RECENT_COMMITS: usize = 128;
const RETENTION_DAYS: u64 = 30;
const LIFETIME: u64 = RETENTION_DAYS * 86_400;

/// Signaling resolves the account after the session and peer have been paired.
/// Bind once to that identity and do all archive I/O off the async worker.
#[derive(Clone, Default)]
pub(crate) struct Link(Arc<OnceLock<Mutex<Store>>>);

impl Link {
    pub(crate) async fn prepare(
        &self,
        directory: PathBuf,
        key: String,
        mut session: Value,
    ) -> Result<Value> {
        let link = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = Store::open(&directory, &key)?;
            store.extend_offer(&mut session)?;
            ensure!(
                link.0.set(Mutex::new(store)).is_ok(),
                "Memory already bound"
            );
            Ok(session)
        })
        .await?
    }

    // Consume only the current invocation's draft. Never synthesize a new
    // instruction from saved records, even after a crash mid-submission.
    pub(crate) fn take_draft(&self) -> Option<String> {
        self.0.get()?.lock().ok()?.draft.take()
    }

    pub(crate) async fn flush_initial_page(&self) -> Result<Vec<Value>> {
        let link = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = link
                .0
                .get()
                .context("Unbound memory")?
                .lock()
                .map_err(|_| anyhow::anyhow!("Memory unavailable"))?;
            match store.pending.take() {
                Some(req) => store.page(&req),
                None => Ok(vec![]),
            }
        })
        .await?
    }

    pub(crate) async fn receive(&self, event: Value) -> Result<Vec<Value>> {
        let link = self.clone();
        tokio::task::spawn_blocking(move || {
            let lock = link.0.get().context("Memory was not bound to this offer")?;
            let mut store = lock
                .lock()
                .map_err(|_| anyhow::anyhow!("Memory unavailable"))?;
            store.handle(&event)
        })
        .await?
    }
}

pub(crate) fn reset(dir: &Path, key: &str) -> Result<bool> {
    validate_key(key)?;
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Ok(meta) => validate_private_dir_meta(&meta)?,
        Err(e) => return Err(e.into()),
    }
    let lock_path = dir.join(format!("{key}.lock"));
    let archive_path = dir.join(format!("{key}.json"));
    let missing = |p: &Path| match fs::symlink_metadata(p) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    };
    if missing(&lock_path)? && missing(&archive_path)? {
        return Ok(false);
    }
    let (_lock, path) = Store::lock_path(dir, key)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn validate_key(key: &str) -> Result<()> {
    ensure!(
        !key.is_empty()
            && key.len() <= 128
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "Invalid task memory key"
    );
    Ok(())
}

fn validate_private_dir_meta(meta: &fs::Metadata) -> Result<()> {
    ensure!(
        meta.is_dir() && !meta.is_symlink(),
        "Invalid memory directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.mode() & 0o077 == 0 && meta.uid() == rustix::process::geteuid().as_raw(),
            "Task memory directory must be private and owned by this user (0700)"
        );
    }
    Ok(())
}

fn validate_private_file(file: &File, label: &str) -> Result<()> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && !meta.is_symlink(),
        "Expected a regular {label}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.nlink() == 1
                && meta.mode() & 0o077 == 0
                && meta.uid() == rustix::process::geteuid().as_raw(),
            "{label} must be private and owned by this user (0600)"
        );
    }
    Ok(())
}

fn open_private_lock(path: &Path) -> Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT prevents following a link for the lock file.
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path).context("Opening task memory lock")?;
    validate_private_file(&file, "task memory lock")?;
    Ok(file)
}

fn read_private_archive(path: &Path) -> Result<Option<Vec<u8>>> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("Opening task memory archive"),
    };
    validate_private_file(&file, "task memory archive")?;
    let mut bytes = Vec::new();
    file.take(MAX_STORE as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_STORE, "Archive exceeds size limit");
    Ok(Some(bytes))
}

// Use the authenticated identity, never the display name or active profile index.
pub(crate) fn namespace(account: &str, subject: &str, sandbox: bool) -> Result<String> {
    ensure!(
        !account.trim().is_empty() && !subject.trim().is_empty(),
        "Missing account identity for task memory"
    );
    let bytes = serde_json::to_vec(&(account, subject, sandbox))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

#[derive(Serialize, Deserialize, Clone)]
struct Archive {
    version: u32,
    id: String,
    created: u64,
    number: u64,
    revision: u64,
    next_task_id: u64,
    #[serde(default)]
    last_item_sequence: Option<u64>,
    tasks: BTreeMap<u64, Value>,
    files: BTreeMap<String, Value>,
    items: BTreeMap<String, Value>,
    recent: VecDeque<Commit>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Commit {
    id: String,
    revision: u64,
    digest: [u8; 32],
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn text<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .context("Missing or invalid memory identifier")
}

fn num(v: &Value, k: &str) -> Result<u64> {
    v[k].as_u64().context("Invalid memory counter")
}

fn list<'a>(u: &'a Value, k: &str) -> Result<&'a [Value]> {
    match u.get(k) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(v)) => Ok(v),
        _ => bail!("Invalid memory mutation list"),
    }
}

impl Archive {
    fn fresh() -> Result<Self> {
        Ok(Self {
            version: 1,
            id: Uuid::new_v4().to_string(),
            created: now()?,
            number: 0,
            revision: 0,
            next_task_id: 1,
            last_item_sequence: None,
            tasks: BTreeMap::new(),
            files: BTreeMap::new(),
            items: BTreeMap::new(),
            recent: VecDeque::new(),
        })
    }

    // A completed task can still provide context for a new conversation.
    // Only try to continue the old stream when there is outstanding work.
    fn has_pending_task(&self) -> bool {
        self.tasks
            .values()
            .any(|task| matches!(task["state"].as_str(), Some("active" | "queued")))
    }

    fn snapshot(&self) -> Result<Value> {
        let mut snapshot = json!({
            "version": 1,
            "revision": self.revision,
            "next_task_id": self.next_task_id,
            "tasks": self.tasks.values().collect::<Vec<_>>(),
            "files": self.files.values().collect::<Vec<_>>(),
            "items": [],
        });
        if let Some(last) = self.recent.back() {
            snapshot["last_update_id"] = json!(last.id);
        }
        ensure!(
            serde_json::to_vec(&snapshot)?.len() <= MAX_SNAPSHOT,
            "Task snapshot exceeds 7 MiB"
        );
        Ok(snapshot)
    }

    fn mutate(&mut self, u: &Value) -> Result<()> {
        ensure!(
            num(u, "base_revision")? == self.revision,
            "Task memory revision mismatch"
        );
        for key in u.as_object().context("Invalid memory update")?.keys() {
            if key.starts_with("delete_") || key.starts_with("upsert_") {
                ensure!(
                    matches!(
                        key.as_str(),
                        "delete_task_ids"
                            | "delete_item_ids"
                            | "delete_file_ids"
                            | "upsert_tasks"
                            | "upsert_items"
                            | "upsert_files"
                    ),
                    "Unsupported memory mutation"
                );
            }
        }
        for id in list(u, "delete_task_ids")? {
            self.tasks.remove(&id.as_u64().context("Invalid task ID")?);
        }
        for t in list(u, "upsert_tasks")? {
            let id = num(t, "id")?;
            self.next_task_id = self
                .next_task_id
                .max(id.checked_add(1).context("Task ID overflow")?);
            self.tasks.insert(id, t.clone());
        }
        if let Some(raw) = u.get("next_task_id")
            && !raw.is_null()
        {
            let id = raw.as_u64().context("Invalid next_task_id")?;
            self.next_task_id = self.next_task_id.max(id);
        }
        for id in list(u, "delete_file_ids")? {
            self.files.remove(id.as_str().context("Invalid record ID")?);
        }
        for entry in list(u, "upsert_files")? {
            self.files
                .insert(text(entry, "id")?.to_owned(), entry.clone());
        }
        for id in list(u, "delete_item_ids")? {
            self.items.remove(id.as_str().context("Invalid record ID")?);
        }
        let upsert_items = list(u, "upsert_items")?;
        ensure!(
            upsert_items.len() <= MAX_ITEMS,
            "Task history full, reset the archive"
        );
        for entry in upsert_items {
            self.items
                .insert(text(entry, "id")?.to_owned(), entry.clone());
            ensure!(
                self.items.len() <= MAX_ITEMS,
                "Task history full, reset the archive"
            );
        }
        if let Some(raw) = u.get("last_item_sequence")
            && !raw.is_null()
        {
            self.last_item_sequence = Some(raw.as_u64().context("Invalid last_item_sequence")?);
        }
        self.revision = self.revision.checked_add(1).context("Revision overflow")?;
        Ok(())
    }
}

fn expired(item: &Value, at: u64) -> bool {
    item["expires_at"]
        .as_f64()
        .is_some_and(|end| end <= at as f64)
}

struct Parts {
    id: String,
    next: u64,
    count: u64,
    data: Vec<u8>,
}

// Closing the parent descriptor alone may leave a Unix open-file-description
// lock held by a background child between fork and exec. Explicitly unlock
// at the end of the transaction/session, as we do for the account store.
struct ArchiveLock(File);

impl Drop for ArchiveLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

struct Store {
    _lock: ArchiveLock,
    path: PathBuf,
    archive: Archive,
    parts: Option<Parts>,
    pending: Option<Value>,
    draft: Option<String>,
    // Keep pagination stable while the live archive receives new updates.
    origin: Arc<Archive>,
    history: Option<Arc<Archive>>,
    page_time: u64,
}

impl Store {
    fn lock_path(dir: &Path, key: &str) -> Result<(ArchiveLock, PathBuf)> {
        validate_key(key)?;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
        validate_private_dir_meta(&fs::symlink_metadata(dir)?)?;
        let lock = open_private_lock(&dir.join(format!("{key}.lock")))?;
        lock.try_lock()
            .context("Archive in use, close the other session first")?;
        let lock = ArchiveLock(lock);
        let path = dir.join(format!("{key}.json"));
        ensure!(!path.is_symlink(), "Invalid archive path");
        Ok((lock, path))
    }

    fn open(dir: &Path, key: &str) -> Result<Self> {
        let (lock, path) = Self::lock_path(dir, key)?;
        let mut archive = match read_private_archive(&path)? {
            Some(bytes) => {
                let data: Archive = serde_json::from_slice(&bytes)
                    .map_err(|_| anyhow::anyhow!("Invalid archive, refusing to overwrite"))?;
                ensure!(
                    data.version == 1,
                    "Unsupported task memory archive version {}, refusing to overwrite",
                    data.version
                );
                ensure!(
                    !data.id.is_empty()
                        && data.id.len() <= 256
                        && data.next_task_id >= 1
                        && data.items.len() <= MAX_ITEMS
                        && data.recent.len() <= MAX_RECENT_COMMITS
                        && data.recent.back().map_or(0, |x| x.revision) == data.revision,
                    "Inconsistent archive"
                );
                if now()?.saturating_sub(data.created) >= LIFETIME {
                    fs::remove_file(&path)?;
                    Archive::fresh()?
                } else {
                    data
                }
            }
            None => Archive::fresh()?,
        };
        let opened = now()?;
        archive.items.retain(|_, v| !expired(v, opened));
        // Keep the archive revision and records even if this is a new stream.
        // Do not persist a speculative ID until the first committed update.
        if archive.revision > 0 && !archive.has_pending_task() {
            archive.id = Uuid::new_v4().to_string();
            archive.last_item_sequence = None;
        }
        archive.number = archive
            .number
            .checked_add(1)
            .context("History number overflow")?;
        Ok(Self {
            _lock: lock,
            path,
            origin: Arc::new(archive.clone()),
            archive,
            parts: None,
            pending: None,
            draft: None,
            history: None,
            page_time: now()?,
        })
    }

    fn extend_offer(&mut self, session: &mut Value) -> Result<()> {
        let a = &self.archive;
        let resume = a.revision > 0 && a.has_pending_task();
        session["history"] = json!({
            "id": a.id, "number": a.number, "resume": resume,
            "retention_days": RETENTION_DAYS, "remaining_items": MAX_ITEMS - a.items.len()
        });
        if resume && let Some(sequence) = a.last_item_sequence {
            session["history"]["last_item_sequence"] = json!(sequence);
        }
        session["state_snapshot"] = a.snapshot()?;
        // Send a new prompt once, after the first page or a short timeout.
        // The initial request is still part of the offer on an empty archive.
        if a.revision > 0
            && let Some(inputs) = session["input"].as_array()
            && let [msg] = inputs.as_slice()
            && msg["role"] == "user"
            && msg["type"] == "message"
            && let Some(content) = msg["content"].as_array()
            && let [part] = content.as_slice()
            && part["type"] == "input_text"
            && let Some(text) = part["text"].as_str()
        {
            ensure!(text.len() <= 8192, "New message exceeds 8192 bytes");
            self.draft = Some(text.to_owned());
            session.as_object_mut().unwrap().remove("input");
        }
        if let Some(Value::Array(inputs)) = session.get_mut("input") {
            for input in inputs
                .iter_mut()
                .filter(|v| v["type"] == "message" && v["role"] == "user")
            {
                if input.get("submission_id").is_none() {
                    input["submission_id"] = json!(Uuid::new_v4().to_string());
                }
            }
        }
        ensure!(
            serde_json::to_vec(session)?.len() <= 8 << 20,
            "Memory offer exceeds size limit"
        );
        Ok(())
    }

    fn commit(&mut self, u: &Value) -> Result<Value> {
        let id = text(u, "update_id")?;
        let raw_update = serde_json::to_vec(u)?;
        ensure!(raw_update.len() <= MAX_SNAPSHOT, "Update too large");
        let digest: [u8; 32] = Sha256::digest(&raw_update).into();
        let revision = if let Some(old) = self.archive.recent.iter().find(|c| c.id == id) {
            ensure!(old.digest == digest, "Conflicting duplicate memory update");
            old.revision
        } else {
            let mut next = self.archive.clone();
            next.mutate(u)?;
            next.recent.push_back(Commit {
                id: id.into(),
                revision: next.revision,
                digest,
            });
            if next.recent.len() > MAX_RECENT_COMMITS {
                next.recent.pop_front();
            }
            next.snapshot()?;
            let bytes = serde_json::to_vec(&next)?;
            ensure!(bytes.len() <= MAX_STORE, "Local task memory exceeds 32 MiB");
            let dir = self.path.parent().context("No archive directory")?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                tmp.as_file()
                    .set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            tmp.write_all(&bytes)?;
            tmp.as_file().sync_all()?;
            tmp.persist(&self.path).map_err(|e| e.error)?;
            #[cfg(unix)]
            File::open(dir)?.sync_all()?;
            self.archive = next;
            self.archive.revision
        };
        Ok(envelope(json!({
            "type": "memory.updated",
            "update_id": id,
            "outcome": "committed",
            "revision": revision,
        })))
    }

    fn assemble(&mut self, c: &Value) -> Result<Option<Value>> {
        let result = self.assemble_inner(c);
        if result.is_err() {
            self.parts = None;
        }
        result
    }

    fn assemble_inner(&mut self, c: &Value) -> Result<Option<Value>> {
        let id = text(c, "update_id")?;
        let index = num(c, "index")?;
        let count = num(c, "count")?;
        ensure!(
            (1..=1024).contains(&count) && index < count,
            "Invalid update chunk count"
        );
        if index == 0 {
            ensure!(self.parts.is_none(), "Interleaved updates");
            self.parts = Some(Parts {
                id: id.into(),
                next: 0,
                count,
                data: vec![],
            });
        }
        let p = self.parts.as_mut().context("Missing first update chunk")?;
        ensure!(
            p.id == id && p.next == index && count == p.count,
            "Out-of-order memory chunk"
        );
        let bytes = c["data"]
            .as_str()
            .filter(|s| s.len() <= 65536)
            .context("Invalid chunk data")?;
        let decoded = STANDARD.decode(bytes)?;
        ensure!(
            p.data.len().saturating_add(decoded.len()) <= MAX_SNAPSHOT,
            "Update too large"
        );
        p.data.extend(decoded);
        p.next += 1;
        if p.next < count {
            return Ok(None);
        }
        let value: Value = serde_json::from_slice(&self.parts.take().unwrap().data)
            .map_err(|_| anyhow::anyhow!("Invalid chunked update"))?;
        let update = value.get("update").unwrap_or(&value);
        ensure!(
            text(update, "update_id")? == id,
            "Chunk identifier mismatch"
        );
        Ok(Some(update.clone()))
    }

    fn handle(&mut self, event: &Value) -> Result<Vec<Value>> {
        let kind = event["type"].as_str().unwrap_or_default();
        let update = match kind {
            "session.created" => {
                let s = &event["session"];
                if let Some(r) = s["state_revision"].as_u64() {
                    ensure!(
                        r == self.archive.revision,
                        "Server returned a different revision"
                    );
                }
                if let Some(i) = s["history"]["id"].as_str() {
                    ensure!(i == self.archive.id, "Server returned a different history");
                }
                return Ok(vec![]);
            }
            "memory.update" => {
                ensure!(self.parts.is_none(), "Incomplete memory chunks");
                event["update"].clone()
            }
            "memory.update.chunk" => match self.assemble(&event["chunk"])? {
                Some(v) => v,
                None => return Ok(vec![]),
            },
            "memory.history.request" => {
                if self.archive.revision == 0 && self.archive.items.is_empty() {
                    ensure!(
                        self.pending.is_none(),
                        "More than one initial history request"
                    );
                    self.pending = Some(event.clone());
                    return Ok(vec![]);
                }
                return self.page(event);
            }
            "memory.attachment.request" => {
                return Ok(vec![envelope(json!({
                    "type": "memory.attachment.unavailable",
                    "attachment_id": text(event, "attachment_id")?,
                    "transfer_id": text(event, "transfer_id")?,
                }))]);
            }
            _ => return Ok(vec![]),
        };
        let mut replies = vec![self.commit(&update)?];
        if let Some(req) = self.pending.take() {
            replies.extend(self.page(&req)?);
        }
        Ok(replies)
    }

    fn page(&mut self, req: &Value) -> Result<Vec<Value>> {
        let rev = num(req, "origin_revision")?;
        let page = num(req, "page_index")?;
        ensure!(page <= (MAX_ITEMS / PAGE) as u64, "Page index too large");
        if self.history.is_none() || page == 0 {
            let selected = if self.origin.revision == rev && rev > 0 {
                self.origin.clone()
            } else if rev == self.archive.revision || (rev == 0 && self.origin.revision == 0) {
                Arc::new(self.archive.clone())
            } else {
                bail!("Unknown history revision");
            };
            self.history = Some(selected);
            self.page_time = now()?;
        }
        let history = self.history.as_ref().unwrap();
        ensure!(
            history.revision == rev || (rev == 0 && self.origin.revision == 0),
            "Stale history request"
        );
        let mut items: Vec<_> = history
            .items
            .values()
            .filter(|item| !expired(item, self.page_time))
            .collect();
        items.sort_by(|a, b| {
            let time = |v: &Value| v["created"].as_f64().unwrap_or_default();
            time(b)
                .total_cmp(&time(a))
                .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
        });
        let start = (page as usize * PAGE).min(items.len());
        let data = serde_json::to_vec(&items[start..(start + PAGE).min(items.len())])?;
        let mut frames = vec![];
        match req["stream"].as_str() {
            Some("gzip-binary-v1") => {
                let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
                gz.write_all(&data)?;
                let compressed = gz.finish()?;
                let count = compressed.len().div_ceil(CHUNK) as u32;
                for (i, bytes) in compressed.chunks(CHUNK).enumerate() {
                    let mut frame = Vec::with_capacity(24 + bytes.len());
                    frame.extend(rev.to_be_bytes());
                    frame.extend(page.to_be_bytes());
                    frame.extend((i as u32).to_be_bytes());
                    frame.extend(count.to_be_bytes());
                    frame.extend(bytes);
                    frames.push(json!({"kind":"dc_binary","data":STANDARD.encode(frame)}));
                }
            }
            None | Some("json") => {
                for (i, bytes) in data.chunks(CHUNK).enumerate() {
                    frames.push(envelope(json!({
                        "type": "memory.history.page",
                        "origin_revision": rev,
                        "page_index": page,
                        "chunk_index": i,
                        "chunk_count": data.len().div_ceil(CHUNK),
                        "data": STANDARD.encode(bytes),
                    })));
                }
            }
            _ => bail!("Unsupported task history stream"),
        }
        Ok(frames)
    }
}

fn envelope(mut event: Value) -> Value {
    event["event_id"] = json!(format!("evt_{}", Uuid::new_v4().simple()));
    json!({"kind":"dc_send","event":event})
}

#[cfg(test)]
mod tests {
    use super::*;
    fn first() -> Value {
        json!({"type": "memory.update", "update": {
            "base_revision": 0, "update_id": "a",
            "upsert_tasks": [{"id":7, "title":"test", "state":"active"}],
            "upsert_files": [{"id":"doc", "owner_task_id":7, "ciphertext":"opaque"}],
            "upsert_items": [
                {"id":"1", "created":1, "ciphertext":"sealed"},
                {"id":"2", "created":2, "text":"visible"}
            ]
        }})
    }

    fn request(rev: u64, page: u64) -> Value {
        json!({"type":"memory.history.request","origin_revision":rev,"page_index":page,"stream":"gzip-binary-v1"})
    }

    fn unpack(frames: &[Value], rev: u64, page: u64) -> Result<Vec<Value>> {
        let mut body = vec![];
        for (index, f) in frames.iter().enumerate() {
            assert_eq!(f["kind"], "dc_binary");
            let data = STANDARD.decode(f["data"].as_str().unwrap())?;
            assert!(data.len() <= CHUNK + 24);
            assert_eq!(data[0..8], rev.to_be_bytes());
            assert_eq!(data[8..16], page.to_be_bytes());
            assert_eq!(data[16..20], (index as u32).to_be_bytes());
            assert_eq!(data[20..24], (frames.len() as u32).to_be_bytes());
            body.extend_from_slice(&data[24..]);
        }
        Ok(serde_json::from_reader(flate2::read::GzDecoder::new(
            body.as_slice(),
        ))?)
    }

    fn store_dir() -> Result<(tempfile::TempDir, PathBuf)> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("task-memory");
        Ok((root, path))
    }

    #[tokio::test]
    async fn reconnect_with_same_identity_and_restore_history() -> Result<()> {
        let (_root, dir) = store_dir()?;
        let key = namespace("acct", "user", false)?;
        let link = Link::default();
        let offer = link
            .prepare(dir.clone(), key.clone(), json!({"input":[1]}))
            .await?;
        assert_eq!(offer["history"]["resume"], false);
        assert_eq!(offer["state_snapshot"]["revision"], 0);
        assert_eq!(offer["input"], json!([1]));
        assert!(link.receive(request(0, 0)).await?.is_empty());
        let out = link.receive(first()).await?;
        assert_eq!(out[0]["event"]["type"], "memory.updated");
        assert_eq!(out[0]["event"]["revision"], 1);
        assert_eq!(out[0]["event"]["outcome"], "committed");
        assert!(out[0]["event"]["event_id"].is_string());
        assert_eq!(unpack(&out[1..], 0, 0)?[1]["ciphertext"], "sealed");
        drop(link);
        let next = Link::default();
        let resumed = next.prepare(dir, key, json!({})).await?;
        assert_eq!(resumed["history"]["id"], offer["history"]["id"]);
        assert_eq!(resumed["history"]["number"], 2);
        assert_eq!(resumed["history"]["resume"], true);
        assert_eq!(resumed["state_snapshot"]["last_update_id"], "a");
        assert_eq!(resumed["state_snapshot"]["next_task_id"], 8);
        assert_eq!(
            resumed["state_snapshot"]["files"][0]["ciphertext"],
            "opaque"
        );
        assert_eq!(resumed["state_snapshot"]["tasks"][0]["id"], 7);
        assert!(!resumed.to_string().contains("sealed"));
        let out = next.receive(request(1, 0)).await?;
        assert_eq!(unpack(&out, 1, 0)?[0]["id"], "2");
        Ok(())
    }

    #[tokio::test]
    async fn queued_first_page_can_expire_without_mutation() -> Result<()> {
        let (_root, dir) = store_dir()?;
        let link = Link::default();
        link.prepare(dir, "test".into(), json!({})).await?;
        assert!(link.receive(request(0, 0)).await?.is_empty());
        assert!(unpack(&link.flush_initial_page().await?, 0, 0)?.is_empty());
        assert!(link.flush_initial_page().await?.is_empty());
        Ok(())
    }

    #[test]
    fn finished_tasks_start_new_stream_without_losing_archive() -> Result<()> {
        let (_root, dir) = store_dir()?;
        let mut old = Store::open(&dir, "x")?;
        let mut event = first();
        event["update"]["upsert_tasks"][0]["state"] = json!("done");
        event["update"]["upsert_tasks"][0]["hidden"] = json!(true);
        event["update"]["last_item_sequence"] = json!(7);
        old.handle(&event)?;
        let id = old.archive.id.clone();
        drop(old);
        let mut new = Store::open(&dir, "x")?;
        let mut offer = json!({"input": [{
            "role":"user", "type":"message", "content":[{"type":"input_text","text":"recall?"}]
        }]});
        new.extend_offer(&mut offer)?;
        assert_ne!(offer["history"]["id"], id);
        assert_eq!(offer["history"]["number"], 2);
        assert_eq!(offer["history"]["resume"], false);
        assert!(offer["history"].get("last_item_sequence").is_none());
        assert_eq!(offer["state_snapshot"]["revision"], 1);
        assert_eq!(offer["state_snapshot"]["tasks"][0]["state"], "done");
        assert_eq!(offer["state_snapshot"]["files"][0]["ciphertext"], "opaque");
        assert!(offer.get("input").is_none());
        assert_eq!(new.draft.as_deref(), Some("recall?"));
        assert_eq!(unpack(&new.handle(&request(1, 0))?, 1, 0)?.len(), 2);
        let committed: Archive = serde_json::from_slice(&fs::read(&new.path)?)?;
        assert_eq!(committed.id, id);
        Ok(())
    }

    #[test]
    fn isolation_lock_and_corruption() -> Result<()> {
        let (_root, dir) = store_dir()?;
        let key = namespace("a", "u", false)?;
        let mut s = Store::open(&dir, &key)?;
        s.handle(&first())?;
        assert!(Store::open(&dir, &key).is_err());
        for k in [
            namespace("b", "u", false)?,
            namespace("a", "v", false)?,
            namespace("a", "u", true)?,
        ] {
            assert_eq!(Store::open(&dir, &k)?.archive.revision, 0);
        }
        assert!(namespace("", "u", false).is_err());
        let path = s.path.clone();
        drop(s);
        fs::write(&path, b"corrupt")?;
        assert!(Store::open(&dir, &key).is_err());
        assert_eq!(fs::read(path)?, b"corrupt");
        Ok(())
    }

    #[test]
    fn commit_is_atomic_idempotent_and_checks_revisions() -> Result<()> {
        let (_root, dir) = store_dir()?;
        let mut s = Store::open(&dir, "x")?;
        s.handle(&first())?;
        drop(s);
        let mut s = Store::open(&dir, "x")?;
        assert_eq!(s.handle(&first())?[0]["event"]["revision"], 1);
        let mut bad = first();
        bad["update"]["upsert_items"] = json!([]);
        assert!(s.handle(&bad).is_err());
        bad["update"]["update_id"] = json!("other");
        assert!(s.handle(&bad).is_err());
        let before = fs::read(&s.path)?;
        let mut second = json!({
            "base_revision": 1, "update_id": "b", "delete_task_ids": [7],
            "delete_file_ids": ["doc"], "delete_item_ids": ["1"], "upsert_tasks": [{}],
        });
        assert!(s.commit(&second).is_err());
        assert_eq!(before, fs::read(&s.path)?);
        assert_eq!(s.archive.tasks.len(), 1);
        second["upsert_tasks"] = json!([]);
        s.commit(&second)?;
        assert_eq!(s.archive.revision, 2);
        assert!(s.archive.tasks.is_empty() && s.archive.files.is_empty());
        assert_eq!(s.archive.items.len(), 1);
        // A request for the revision offered on connect is stable across new writes.
        assert_eq!(unpack(&s.handle(&request(1, 0))?, 1, 0)?.len(), 2);
        Ok(())
    }

    #[test]
    fn invalid_chunks_and_disk_failure_do_not_ack() -> Result<()> {
        let (_root, dir) = store_dir()?;
        let mut s = Store::open(&dir, "x")?;
        let update = serde_json::to_vec(&first()["update"])?;
        let part = |index: u64, data: &[u8]| {
            json!({
                "type": "memory.update.chunk",
                "chunk": {"update_id":"a", "index":index, "count":2, "data":STANDARD.encode(data)}
            })
        };
        assert!(s.handle(&part(1, &update[13..])).is_err());
        assert!(s.handle(&part(0, &update[..13]))?.is_empty());
        assert!(!s.path.exists());
        assert_eq!(
            s.handle(&part(1, &update[13..]))?[0]["event"]["revision"],
            1
        );
        s.path = dir.join("absent/no-file");
        assert!(
            s.commit(&json!({"base_revision":1,"update_id":"b"}))
                .is_err()
        );
        assert_eq!(s.archive.revision, 1);
        Ok(())
    }

    #[test]
    fn page_chunks_are_ordered_and_bounded() -> Result<()> {
        let (_root, dir) = store_dir()?;
        let mut s = Store::open(&dir, "x")?;
        let records: Vec<_> = (0..201)
            .map(|i| {
                let opaque: String = (0..8)
                    .map(|j| format!("{:x}", Sha256::digest(format!("{i}/{j}"))))
                    .collect();
                json!({"id":format!("{i:03}"),"created":i/2,"ciphertext":opaque})
            })
            .collect();
        s.commit(&json!({"base_revision":0,"update_id":"a","upsert_items":records}))?;
        let frames = s.handle(&request(1, 0))?;
        assert!(frames.len() > 1);
        let page = unpack(&frames, 1, 0)?;
        assert_eq!(page.len(), 200);
        assert_eq!(page[0]["id"], "200");
        assert_eq!(page[1]["id"], "198");
        assert_eq!(unpack(&s.handle(&request(1, 1))?, 1, 1)?[0]["id"], "001");
        assert!(s.handle(&request(100, 0)).is_err());
        assert!(s.handle(&request(1, u64::MAX)).is_err());
        let mut text = request(1, 0);
        text["stream"] = json!("json");
        let mut bytes = vec![];
        for packet in s.handle(&text)? {
            assert!(serde_json::to_vec(&packet["event"])?.len() < 65536);
            bytes.extend(STANDARD.decode(packet["event"]["data"].as_str().unwrap())?);
        }
        assert_eq!(serde_json::from_slice::<Vec<Value>>(&bytes)?, page);
        Ok(())
    }

    #[test]
    fn untrusted_references_cannot_access_local_files() -> Result<()> {
        let (_root, dir) = store_dir()?;
        let mut s = Store::open(&dir, "x")?;
        assert!(
            s.handle(&json!({"type":"session.created","session":{"state_revision":2}}))
                .is_err()
        );
        let result = s.handle(&json!({
            "type": "memory.attachment.request",
            "transfer_id": "t",
            "attachment_id": "../../auth.json",
        }))?;
        assert_eq!(result[0]["event"]["type"], "memory.attachment.unavailable");
        assert!(result[0]["event"].get("data").is_none());
        assert!(!s.path.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn closing_a_session_unlocks_even_if_a_child_inherited_the_descriptor() -> Result<()> {
        let (_root, dir) = store_dir()?;
        let store = Store::open(&dir, "x")?;
        let inherited = store._lock.0.try_clone()?;
        assert!(Store::open(&dir, "x").is_err());
        drop(store);
        let _new_session = Store::open(&dir, "x")?;
        drop(inherited);
        Ok(())
    }

    #[test]
    fn reset_is_scoped_and_refuses_an_active_writer() -> Result<()> {
        let (_root, dir) = store_dir()?;
        for k in ["one", "two"] {
            let mut s = Store::open(&dir, k)?;
            s.handle(&first())?;
            assert!(reset(&dir, k).is_err());
        }
        assert!(reset(&dir, "one")?);
        assert!(!reset(&dir, "one")?);
        assert_eq!(Store::open(&dir, "one")?.archive.revision, 0);
        assert_eq!(Store::open(&dir, "two")?.archive.revision, 1);
        Ok(())
    }

    #[test]
    fn reset_absent_directory_does_not_create_files() -> Result<()> {
        let (_root, missing) = store_dir()?;
        assert!(!reset(&missing, "one")?);
        assert!(!missing.exists());
        Ok(())
    }

    #[test]
    fn path_traversal_keys_are_rejected() -> Result<()> {
        let (_root, dir) = store_dir()?;
        for bad in ["", "../escape", "a/b", "a\\b", "foo.json", "..", "."] {
            assert!(Store::open(&dir, bad).is_err(), "{bad:?}");
            assert!(reset(&dir, bad).is_err(), "{bad:?}");
        }
        Ok(())
    }

    #[test]
    fn unsupported_archive_version_is_refused_without_overwrite() -> Result<()> {
        let (_root, dir) = store_dir()?;
        let mut s = Store::open(&dir, "x")?;
        s.handle(&first())?;
        let path = s.path.clone();
        drop(s);
        let mut raw: Value = serde_json::from_slice(&fs::read(&path)?)?;
        raw["version"] = json!(2);
        let bytes = serde_json::to_vec(&raw)?;
        fs::write(&path, &bytes)?;
        let err = Store::open(&dir, "x").err().unwrap();
        assert!(err.to_string().contains("version 2"));
        assert_eq!(fs::read(&path)?, bytes);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn archive_and_lock_use_private_permissions_and_reject_symlinks() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (root, dir) = store_dir()?;
        let mut s = Store::open(&dir, "priv")?;
        s.handle(&first())?;
        let dir_mode = fs::metadata(&dir)?.permissions().mode() & 0o777;
        let lock_mode = fs::metadata(dir.join("priv.lock"))?.permissions().mode() & 0o777;
        let data_mode = fs::metadata(&s.path)?.permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(lock_mode, 0o600);
        assert_eq!(data_mode, 0o600);
        let path = s.path.clone();
        drop(s);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(Store::open(&dir, "priv").is_err());

        let target = dir.join("target.json");
        fs::write(&target, b"{}")?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
        symlink(&target, dir.join("link.json"))?;
        assert!(Store::open(&dir, "link").is_err());

        let loose = root.path().join("loose");
        fs::create_dir(&loose)?;
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o755))?;
        assert!(Store::open(&loose, "priv").is_err());
        assert!(reset(&loose, "priv").is_err());
        Ok(())
    }

    #[test]
    fn mid_session_page_zero_repins_to_current_revision_while_page_one_stays_stable() -> Result<()>
    {
        let (_root, dir) = store_dir()?;
        let mut s = Store::open(&dir, "x")?;
        s.handle(&first())?;
        assert_eq!(unpack(&s.handle(&request(1, 0))?, 1, 0)?.len(), 2);
        s.commit(&json!({
            "base_revision": 1,
            "update_id": "b",
            "upsert_items": [{"id": "3", "created": 3, "text": "later"}]
        }))?;
        // Subsequent page on the earlier revision stays pinned.
        assert!(unpack(&s.handle(&request(1, 1))?, 1, 1)?.is_empty());
        // A new page 0 at the current revision refreshes the pinned snapshot.
        assert_eq!(unpack(&s.handle(&request(2, 0))?, 2, 0)?.len(), 3);
        Ok(())
    }

    #[test]
    fn expired_items_are_never_sent() -> Result<()> {
        let (_root, dir) = store_dir()?;
        let mut s = Store::open(&dir, "x")?;
        let mut event = first();
        event["update"]["upsert_items"][0]["expires_at"] = json!(1.0);
        s.handle(&event)?;
        drop(s);
        let mut s = Store::open(&dir, "x")?;
        let records = unpack(&s.handle(&request(1, 0))?, 1, 0)?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["id"], "2");
        Ok(())
    }

    #[test]
    fn old_archive_is_not_replayed() -> Result<()> {
        let (_root, dir) = store_dir()?;
        let mut s = Store::open(&dir, "x")?;
        s.archive.created = 0;
        s.handle(&first())?;
        drop(s);
        let s = Store::open(&dir, "x")?;
        assert_eq!(s.archive.revision, 0);
        assert!(!s.path.exists());
        Ok(())
    }
}
