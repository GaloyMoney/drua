use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures::StreamExt;
use sqlx::PgPool;
use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use tokio::task::JoinHandle;

use crate::attribution::CommitAttribution;
use crate::importer::GitFileHash;
use crate::{GitHubAppTokenProvider, LibraryError};

/// How long the writer waits for additional ops after the first one
/// arrives before processing the batch. Sized to absorb the jitter of
/// parallel tool calls in a single agent turn without delaying the
/// upstream push noticeably.
const BATCH_WINDOW: Duration = Duration::from_millis(25);
const MAX_BATCH: usize = 32;
const QUEUE_CAPACITY: usize = 256;

/// int4 namespace for the two-argument `pg_advisory_lock(key1, key2)` form,
/// used with `key2 = hashtext(refname)` to serialize pushes per-ref rather
/// than across the whole repo — independent drafts (e.g. one per workflow
/// run) no longer queue behind each other cluster-wide. Fixed (one library
/// repo per deployment); `0x64727561` = "drua". A `hashtext` collision
/// between two refs only costs extra serialization, never correctness.
const LIBRARY_PUSH_LOCK_NAMESPACE: i32 = 0x6472_7561;

/// obix ephemeral event type carrying the oid last pushed to
/// `refs/heads/main` — the cross-replica read-your-write fence. Published
/// by the writer inside `process_batch`, under the per-ref push lock, right
/// after a successful push (see [`GitEngine::process_batch`]).
const MAIN_HEAD_EVENT: obix::out::EphemeralEventType =
    obix::out::EphemeralEventType::new("library_main_head");

/// obix ephemeral event published when a push advances any ref other than
/// `refs/heads/main`. Wake-only: peers fetch on it, nothing reads its value.
const REF_HEAD_EVENT: obix::out::EphemeralEventType =
    obix::out::EphemeralEventType::new("library_ref_head");

/// Payload of [`MAIN_HEAD_EVENT`] and [`REF_HEAD_EVENT`]. `refname` is
/// absent from rows stored before `REF_HEAD_EVENT` existed.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct HeadEvent {
    oid: String,
    #[serde(default)]
    refname: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DeltaKind {
    Added,
    Modified,
    Deleted,
}

/// `(path, content)` pairs produced by a tree walk.
pub type BlobEntries = Vec<(String, Vec<u8>)>;

type WriteResult = Result<Option<String>, LibraryError>;

/// `refname -> tip oid` for every ref a batch actually pushed
/// successfully, so the caller can tell whether `refs/heads/main`
/// advanced and, if so, to what — see [`GitEngine::process_batch`].
type AcceptedRefs = HashMap<String, String>;

/// One immediate child of a tree at HEAD. Returned by `list_dir_at_head`.
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
}

/// First/last commit times for one path at HEAD. `created` follows renames
/// (a pure rename keeps the source's `created`); `modified` is the last
/// commit that added, modified or renamed the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathDates {
    pub created: DateTime<Utc>,
    pub modified: DateTime<Utc>,
}

/// `path → PathDates` for every blob under one prefix at HEAD, keyed
/// relative to that prefix (the prefix itself is stripped before the
/// map is cached — see [`GitEngine::path_dates_at_head`]).
pub type PathDatesMap = HashMap<String, PathDates>;

/// One path-affecting change from a single commit's diff, in the order
/// `fold_path_dates` needs to apply them.
#[derive(Debug, Clone)]
enum PathEvent {
    Touched { path: String },
    Renamed { from: String, to: String },
    Deleted { path: String },
}

/// A previously computed [`PathDatesMap`] and the HEAD it was computed
/// at, so a later call can fold forward instead of walking from scratch.
struct CachedPathDates {
    head: git2::Oid,
    dates: Arc<PathDatesMap>,
}

/// Applies one commit's path events, in the order libgit2 reported
/// them, to `map`. Pure — no git access — so the four properties below
/// are unit-tested without a repository:
/// - touch-touch keeps the first `created`.
/// - a rename preserves `created` and moves `modified` to `at`.
/// - delete then re-add restarts `created` at the re-add's time.
/// - a rename whose source isn't in `map` (the incremental walk's
///   cached base started after the source was created — never happens
///   in practice, since the source would already be in the cached map)
///   falls back to `created: at`.
fn fold_path_dates(map: &mut PathDatesMap, at: DateTime<Utc>, events: Vec<PathEvent>) {
    for ev in events {
        match ev {
            PathEvent::Touched { path } => {
                let entry = map.entry(path).or_insert(PathDates {
                    created: at,
                    modified: at,
                });
                entry.modified = at;
            }
            PathEvent::Renamed { from, to } => {
                let created = map.remove(&from).map(|d| d.created).unwrap_or(at);
                map.insert(
                    to,
                    PathDates {
                        created,
                        modified: at,
                    },
                );
            }
            PathEvent::Deleted { path } => {
                map.remove(&path);
            }
        }
    }
}

/// Ensures `prefix` ends with `/` (unless empty), so it's both a valid
/// directory pathspec and an unambiguous strip prefix.
fn normalize_prefix(prefix: &str) -> String {
    if prefix.is_empty() || prefix.ends_with('/') {
        prefix.to_string()
    } else {
        format!("{prefix}/")
    }
}

/// Strips `prefix` (already `/`-normalized) off `path`, falling back to
/// the untouched path if it doesn't start with `prefix` (defensive —
/// the diff is already scoped to `prefix` via `pathspec`).
fn strip(prefix: &str, path: &str) -> String {
    path.strip_prefix(prefix).unwrap_or(path).to_string()
}

mod base64_bytes {
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        base64::engine::general_purpose::STANDARD
            .decode(&encoded)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CommitDelta {
    pub path: String,
    pub kind: DeltaKind,
    pub file_hash: GitFileHash,
    /// For deletions, the removed blob. For additions and modifications, the new blob.
    #[serde(with = "base64_bytes")]
    pub content: Vec<u8>,
}

/// Closure used by [`BatchOpKind::Rmw`]. Receives the current bytes at
/// the op's path (`None` if absent at HEAD) and returns the new content
/// (`None` deletes the path, `Some(_)` writes/overwrites). Returning
/// `Err(LibraryError::Validation(_))` aborts only this op; siblings in
/// the batch keep going.
pub type BatchRmwFn =
    Box<dyn Fn(Option<&[u8]>) -> Result<Option<Vec<u8>>, LibraryError> + Send + Sync>;

pub enum BatchOpKind {
    Write {
        path: String,
        content: Vec<u8>,
    },
    Delete {
        path: String,
    },
    Rmw {
        path: String,
        update: BatchRmwFn,
    },
    /// Same-tree rename. Errors with `Validation` if `from` is missing
    /// or `to` already exists in the parent tree.
    Move {
        from: String,
        to: String,
    },
    /// Atomic delete-then-write in one commit (importer canonical
    /// rewrites). Removes `from_path` and writes `content` at `to_path`.
    WriteWithRename {
        from_path: String,
        to_path: String,
        content: Vec<u8>,
    },
    /// Recursive directory removal. No-op if the directory is absent.
    DeleteDir {
        path: String,
    },
    /// Multi-file write/delete in a single commit (e.g. project-init
    /// scaffolding). Each `(path, content)` pair is applied to an
    /// evolving tree before commit.
    MultiFile {
        changes: Vec<(String, Option<Vec<u8>>)>,
    },
    MergeCommit {
        base_oid: String,
        second_parent: String,
    },
    /// Squash-rebases `target_ref`'s tip onto `onto`, refused if the
    /// ref's tip (after a fetch) isn't `expected_tip`. Runs as its own
    /// batch of one — see [`BatchOpKind::is_ref_level`].
    Rebase {
        onto: String,
        expected_tip: String,
    },
    /// Deletes `target_ref` locally, and on origin if `push`. Runs as
    /// its own batch of one.
    DeleteRef {
        push: bool,
    },
    /// Creates `target_ref` at `oid` locally, and pushes it if `push`.
    /// Runs as its own batch of one.
    CreateRef {
        oid: String,
        push: bool,
    },
}

impl BatchOpKind {
    /// Ref-level ops (rebase/create/delete a ref) don't fit the
    /// "commit on top of the ref tip, fast-forward push" model that
    /// [`GitEngine::commit_groups_then_push_once_blocking`] implements, and
    /// each does its own fetch/push under the write lock. `run_writer`
    /// gives each one a solo batch instead of grouping it with
    /// unrelated writes.
    fn is_ref_level(&self) -> bool {
        matches!(
            self,
            BatchOpKind::Rebase { .. }
                | BatchOpKind::DeleteRef { .. }
                | BatchOpKind::CreateRef { .. }
        )
    }
}

/// Runs on the writer task after this op's commit is pushed and before the
/// per-ref lock is released and the caller is answered. Receives the op's
/// own commit oid. Must be short and must not enqueue git work (it runs
/// under `repo_mutex` and the per-ref push lock — calling back into
/// `GitEngine`/`Spaces`/`Drafts` would deadlock on the writer queue). An
/// `Err` is logged and never fails the op — the commit is already upstream.
pub type OnCommitted = Box<
    dyn FnOnce(
            String,
        ) -> Pin<
            Box<dyn Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send>,
        > + Send,
>;

pub struct BatchOp {
    pub commit_message: String,
    pub kind: BatchOpKind,
    pub attribution: CommitAttribution,
    pub target_ref: Option<String>,
    /// Journals the commit under this op's own ref lock — see
    /// [`OnCommitted`]. `None` for everything that isn't a draft write
    /// (main writes, importers, ref-level ops).
    pub on_committed: Option<OnCommitted>,
}

struct QueuedOp {
    op: BatchOp,
    response: oneshot::Sender<WriteResult>,
}

/// Drop aborts the worker; lets it live as long as its owning `GitEngine`.
struct OwnedTaskHandle(Option<JoinHandle<()>>);

impl OwnedTaskHandle {
    fn new(inner: JoinHandle<()>) -> Self {
        Self(Some(inner))
    }
}

impl Drop for OwnedTaskHandle {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

pub struct GitEngine {
    repo_path: PathBuf,
    repo_mutex: Arc<Mutex<()>>,
    write_tx: mpsc::Sender<QueuedOp>,
    /// Wakes the fetcher. Fired by the local writer after a successful
    /// batch and by the head listener on any peer replica's push.
    commit_notify: Arc<Notify>,
    github_app: Option<Arc<GitHubAppTokenProvider>>,
    /// Per-prefix `path_dates_at_head` cache. Held only to clone the
    /// `Arc` out and to store a freshly computed result back — never
    /// across the blocking walk. Two concurrent misses for the same
    /// prefix may both compute; the second store wins, and both
    /// results are correct for the HEAD they were computed at, so
    /// there is deliberately no per-prefix lock.
    path_dates: Arc<std::sync::Mutex<HashMap<String, CachedPathDates>>>,
    /// Cross-replica read-your-write fence. The writer publishes the
    /// pushed `refs/heads/main` oid here (see [`Self::process_batch`]);
    /// reads at HEAD check it before serving.
    outbox: obix::Outbox<HeadEvent>,
    /// For the one-row authoritative fence read in
    /// [`Self::ensure_main_current`].
    pool: PgPool,
    /// Oid of `refs/heads/main` in THIS clone, as last observed by the
    /// fetcher ([`Self::fetch_and_head`]) or the writer
    /// ([`Self::process_batch`]). `None` until the first fetch.
    local_main: tokio::sync::watch::Sender<Option<String>>,
    /// Bumped after every completed fetch; draft waiters re-resolve
    /// their ref on each change instead of polling.
    fetch_generation: tokio::sync::watch::Sender<u64>,
    /// Upper bound a read or a draft handle waits for this replica to
    /// catch up to an acked write before failing with `StaleReplica`.
    catch_up_timeout: Duration,
    _writer: OwnedTaskHandle,
    _listener: OwnedTaskHandle,
}

impl GitEngine {
    /// Working-tree root. `<repo_path>/spaces/<slug>/...` is where
    /// SpaceFs reads land.
    pub fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    pub fn commit_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.commit_notify)
    }

    #[tracing::instrument(name = "library.git.init", skip_all)]
    pub async fn init(
        repo_url: &str,
        repo_path: PathBuf,
        github_app: Option<Arc<GitHubAppTokenProvider>>,
        pool: PgPool,
        read_catch_up_timeout_ms: u64,
    ) -> Result<Self, LibraryError> {
        if repo_url.is_empty() {
            return Err(LibraryError::Config("repo_url is empty".into()));
        }

        let token = Self::fresh_token(github_app.as_ref()).await;
        let path = repo_path.clone();
        let url = repo_url.to_string();
        tokio::task::spawn_blocking(move || -> Result<(), LibraryError> {
            Self::open_or_clone(&url, &path, token.as_deref()).map(|_| ())
        })
        .await
        .map_err(|e| LibraryError::Git(format!("init join: {e}")))??;

        // Only the ephemeral `library_main_head` row is ever used — no
        // persistent events are published on this mailbox — so every
        // `MailboxConfig` field keeps its obix default.
        let outbox = obix::Outbox::<HeadEvent>::init(
            &pool,
            obix::MailboxConfig::builder()
                .build()
                .map_err(|e| LibraryError::Config(format!("mailbox config: {e}")))?,
        )
        .await?;

        let repo_mutex = Arc::new(Mutex::new(()));
        let (write_tx, write_rx) = mpsc::channel(QUEUE_CAPACITY);
        let commit_notify = Arc::new(Notify::new());
        let (local_main, _) = tokio::sync::watch::channel(None);
        let (fetch_generation, _) = tokio::sync::watch::channel(0u64);
        let writer = tokio::spawn(Self::run_writer(
            repo_path.clone(),
            github_app.clone(),
            Arc::clone(&repo_mutex),
            Arc::clone(&commit_notify),
            write_rx,
            pool.clone(),
            outbox.clone(),
            local_main.clone(),
        ));
        let listener = Self::spawn_peer_listener(&outbox, Arc::clone(&commit_notify));

        Ok(Self {
            repo_path,
            repo_mutex,
            write_tx,
            commit_notify,
            github_app,
            path_dates: Arc::new(std::sync::Mutex::new(HashMap::new())),
            outbox,
            pool,
            local_main,
            fetch_generation,
            catch_up_timeout: Duration::from_millis(read_catch_up_timeout_ms),
            _writer: OwnedTaskHandle::new(writer),
            _listener: OwnedTaskHandle::new(listener),
        })
    }

    /// Cluster-wide counterpart of the writer's local wake-up: any
    /// replica's successful push publishes [`MAIN_HEAD_EVENT`] (or
    /// [`REF_HEAD_EVENT`] for any other ref); every
    /// replica's `listen_ephemeral()` stream observes it (obix backfills
    /// the current row on subscribe, which costs one spurious wake at
    /// boot) and wakes this replica's fetcher immediately. While obix's
    /// underlying LISTEN connection is down, sync degrades to ticker
    /// cadence — obix itself handles reconnection.
    fn spawn_peer_listener(
        outbox: &obix::Outbox<HeadEvent>,
        commit_notify: Arc<Notify>,
    ) -> JoinHandle<()> {
        let mut events = outbox.listen_ephemeral();
        tokio::spawn(async move {
            while let Some(ev) = events.next().await {
                if ev.event_type == MAIN_HEAD_EVENT || ev.event_type == REF_HEAD_EVENT {
                    commit_notify.notify_one();
                }
            }
        })
    }

    /// Diff between two commits (None `from` = walk all of `to`'s tree as Added)
    /// returning each changed path with its blob content at `to` (or the removed
    /// blob for deletes).
    #[tracing::instrument(name = "library.git.changes_since", skip_all)]
    pub async fn changes_since(
        &self,
        from: Option<&str>,
        to: &str,
    ) -> Result<Vec<CommitDelta>, LibraryError> {
        let path = self.repo_path.clone();
        let from = from.map(String::from);
        let to = to.to_string();

        tokio::task::spawn_blocking(move || -> Result<Vec<CommitDelta>, LibraryError> {
            let repo = git2::Repository::open_bare(&path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;

            let to_oid = git2::Oid::from_str(&to)
                .map_err(|e| LibraryError::Git(format!("parse to oid: {e}")))?;
            let to_tree = repo
                .find_commit(to_oid)
                .and_then(|c| c.tree())
                .map_err(|e| LibraryError::Git(format!("to tree: {e}")))?;

            let from_tree = match from.as_deref() {
                Some(s) => {
                    let oid = git2::Oid::from_str(s)
                        .map_err(|e| LibraryError::Git(format!("parse from oid: {e}")))?;
                    Some(
                        repo.find_commit(oid)
                            .and_then(|c| c.tree())
                            .map_err(|e| LibraryError::Git(format!("from tree: {e}")))?,
                    )
                }
                None => None,
            };

            Self::tree_diff_deltas(&repo, from_tree.as_ref(), Some(&to_tree))
        })
        .await
        .map_err(|e| LibraryError::Git(format!("changes_since join: {e}")))?
    }

    /// Build [`CommitDelta`]s for a tree-to-tree diff. For `Deleted` the
    /// `content` is the removed file's old blob (so importers can make
    /// id-aware delete decisions); add/modify carry the new blob.
    fn tree_diff_deltas(
        repo: &git2::Repository,
        from_tree: Option<&git2::Tree>,
        to_tree: Option<&git2::Tree>,
    ) -> Result<Vec<CommitDelta>, LibraryError> {
        let diff = repo
            .diff_tree_to_tree(from_tree, to_tree, None)
            .map_err(|e| LibraryError::Git(format!("diff: {e}")))?;

        let mut deltas: Vec<CommitDelta> = Vec::new();
        for delta in diff.deltas() {
            let kind = match delta.status() {
                git2::Delta::Added => DeltaKind::Added,
                git2::Delta::Modified => DeltaKind::Modified,
                git2::Delta::Deleted => DeltaKind::Deleted,
                _ => continue,
            };
            let entry = match kind {
                DeltaKind::Deleted => delta.old_file(),
                _ => delta.new_file(),
            };
            let path_str = match entry.path() {
                Some(p) => p.to_string_lossy().into_owned(),
                None => continue,
            };
            let oid = entry.id();
            // For deletes, `oid` is the removed blob (still in the object DB via
            // the parent commit). Empty on read failure → importers fall back
            // to a path lookup / skip.
            let content = match repo.find_blob(oid) {
                Ok(b) => b.content().to_vec(),
                Err(_) if matches!(kind, DeltaKind::Deleted) => Vec::new(),
                Err(_) => continue,
            };
            deltas.push(CommitDelta {
                path: path_str,
                kind,
                file_hash: GitFileHash::new(oid.to_string()),
                content,
            });
        }
        // Emit adds/modifies before deletes within a single commit so a rename
        // updates an entity's canonical path before the old-path delete runs.
        deltas.sort_by_key(|d| matches!(d.kind, DeltaKind::Deleted));
        Ok(deltas)
    }

    /// Like [`Self::changes_since`], but ignores commits drua made to merely
    /// project DB state into git — those carrying the `Drua-Projection`
    /// trailer ([`crate::attribution::message_is_projection`]) committed by a
    /// drua bot. Reverse-sync must treat only *authoritative* edits as inputs:
    /// a forward-sync write or prune-orphan delete already reflects persisted
    /// DB state, so re-ingesting it feeds back into spurious deletes — e.g. a
    /// prune-orphan re-read as a `Deleted` delta would soft-delete the live
    /// workflow at that path. Direct authoring writes (`spaces edit`, human
    /// commits) lack the trailer and are imported normally — that's how a
    /// space-authored note/skill lands in the DB.
    ///
    /// Each surviving commit is diffed against its first parent (a collapsed
    /// range diff could mis-attribute a net deletion to the wrong blob). When
    /// `from` is not a strict ancestor of `to` (force-pushed `main`) the walk
    /// is bounded by the merge-base instead of replaying to the root, so the
    /// projection filter still applies. A `from` whose commit is gone (GC'd /
    /// force-pushed away) fails the tick rather than silently resyncing and
    /// dropping deletions.
    #[tracing::instrument(name = "library.git.external_changes_since", skip_all)]
    pub async fn external_changes_since(
        &self,
        from: Option<&str>,
        to: &str,
    ) -> Result<Vec<CommitDelta>, LibraryError> {
        let path = self.repo_path.clone();
        let from = from.map(String::from);
        let to = to.to_string();

        tokio::task::spawn_blocking(move || -> Result<Vec<CommitDelta>, LibraryError> {
            let repo = git2::Repository::open_bare(&path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            Self::external_deltas(&repo, from.as_deref(), &to)
        })
        .await
        .map_err(|e| LibraryError::Git(format!("external_changes_since join: {e}")))?
    }

    /// Blocking core of [`Self::external_changes_since`]; see its docs.
    fn external_deltas(
        repo: &git2::Repository,
        from: Option<&str>,
        to: &str,
    ) -> Result<Vec<CommitDelta>, LibraryError> {
        let to_oid =
            git2::Oid::from_str(to).map_err(|e| LibraryError::Git(format!("parse to oid: {e}")))?;
        let to_tree = repo
            .find_commit(to_oid)
            .and_then(|c| c.tree())
            .map_err(|e| LibraryError::Git(format!("to tree: {e}")))?;

        // Initial sync (no checkpoint): import the whole tree as a snapshot —
        // every present file is desired state (workflows included, fresh clone).
        let Some(from) = from else {
            return Self::tree_diff_deltas(repo, None, Some(&to_tree));
        };
        let from_oid = git2::Oid::from_str(from)
            .map_err(|e| LibraryError::Git(format!("parse from oid: {e}")))?;

        // A missing checkpoint commit (GC'd, or a tip that was force-pushed
        // away) must FAIL the tick — not silently resync. Diffing from an empty
        // tree would drop every deletion since the lost commit yet still advance
        // the checkpoint, diverging DB from git. Erroring keeps the checkpoint
        // so the next tick retries (matches the pre-walk `changes_since`).
        repo.find_commit(from_oid)
            .map_err(|e| LibraryError::Git(format!("checkpoint commit {from} missing: {e}")))?;

        // Bound the walk by the merge-base so a force-updated `main` (where
        // `from` is not a strict ancestor of `to`) doesn't replay history to the
        // root — while still running every surviving commit through the
        // projection filter below (a flat net diff would let drua's own
        // prune/delete net-removals resurface as external `Deleted` deltas and
        // reopen the domino). In the normal case the merge-base IS `from`.
        let base = repo
            .merge_base(from_oid, to_oid)
            .map_err(|e| LibraryError::Git(format!("merge-base of checkpoint and head: {e}")))?;

        let mut walk = repo
            .revwalk()
            .map_err(|e| LibraryError::Git(format!("revwalk: {e}")))?;
        walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::REVERSE)
            .map_err(|e| LibraryError::Git(format!("revwalk sort: {e}")))?;
        walk.push(to_oid)
            .map_err(|e| LibraryError::Git(format!("revwalk push: {e}")))?;
        walk.hide(base)
            .map_err(|e| LibraryError::Git(format!("revwalk hide: {e}")))?;

        let drua_suffix = format!("@{}", crate::attribution::AGENT_DOMAIN);
        let mut deltas: Vec<CommitDelta> = Vec::new();
        for oid in walk {
            let oid = oid.map_err(|e| LibraryError::Git(format!("revwalk next: {e}")))?;
            let commit = repo
                .find_commit(oid)
                .map_err(|e| LibraryError::Git(format!("find commit: {e}")))?;
            // Skip drua's own projection commits. Gate on the drua committer too
            // so an external actor can't forge the trailer to suppress a commit.
            let by_drua = commit
                .committer()
                .email()
                .map(|e| e.ends_with(&drua_suffix))
                .unwrap_or(false);
            let is_projection = commit
                .message()
                .map(crate::attribution::message_is_projection)
                .unwrap_or(false);
            if by_drua && is_projection {
                continue;
            }
            let commit_tree = commit
                .tree()
                .map_err(|e| LibraryError::Git(format!("commit tree: {e}")))?;
            let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
            deltas.extend(Self::tree_diff_deltas(
                repo,
                parent_tree.as_ref(),
                Some(&commit_tree),
            )?);
        }
        Ok(deltas)
    }

    /// Reads the current fence row (at most one, since `event_type` is
    /// UNIQUE) through obix's own default `MailboxTables` impl. Reached
    /// purely by type inference from `self.outbox`'s own `Tables`
    /// parameter, never by naming `DefaultMailboxTables` — it is
    /// private in obix 0.9.0 (`mod tables;` has no `pub` in
    /// `obix::lib.rs`), so no path to it exists outside the obix
    /// crate. `Tbl` is a "voldemort type": inferred, never spelled.
    /// Would become `self.outbox.latest_ephemeral(&MAIN_HEAD_EVENT)`
    /// after the obix 0.9.0 → ≥0.13 upgrade (handoff §9 item 2.1).
    async fn load_main_head_row<Tbl>(
        outbox: &obix::Outbox<HeadEvent, Tbl>,
        pool: &PgPool,
    ) -> Result<Option<HeadEvent>, sqlx::Error>
    where
        Tbl: obix::MailboxTables,
    {
        let _ = outbox; // the anchor only pins `Tbl`; the read itself is a free function on it
        let mut rows = Tbl::load_ephemeral_events::<HeadEvent>(pool, Some(MAIN_HEAD_EVENT)).await?;
        debug_assert!(
            rows.len() <= 1,
            "event_type is UNIQUE; a load_ephemeral_events filtered by it returns at most one row"
        );
        Ok(rows.pop().map(|e| e.payload))
    }

    /// Whether `refname`'s current tip is `ancestor_oid` or a
    /// descendant of it. `false` (not an error) when `refname` doesn't
    /// resolve, or when `ancestor_oid`'s commit hasn't been fetched
    /// into this clone yet — both mean "can't confirm current", the
    /// same thing a genuinely-behind replica looks like.
    pub async fn descends_from(
        &self,
        refname: &str,
        ancestor_oid: &str,
    ) -> Result<bool, LibraryError> {
        let repo_path = self.repo_path.clone();
        let refname = refname.to_string();
        let ancestor_oid = ancestor_oid.to_string();
        tokio::task::spawn_blocking(move || -> Result<bool, LibraryError> {
            let repo = git2::Repository::open_bare(&repo_path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            let tip = match repo.find_reference(&refname) {
                Ok(r) => r.target(),
                Err(e) if e.code() == git2::ErrorCode::NotFound => None,
                Err(e) => return Err(LibraryError::Git(format!("descends_from resolve: {e}"))),
            };
            let Some(tip) = tip else {
                return Ok(false);
            };
            let ancestor = git2::Oid::from_str(&ancestor_oid)
                .map_err(|e| LibraryError::Git(format!("descends_from parse ancestor: {e}")))?;
            if repo.find_commit(ancestor).is_err() {
                // Not fetched into this clone yet.
                return Ok(false);
            }
            if tip == ancestor {
                return Ok(true);
            }
            repo.graph_descendant_of(tip, ancestor)
                .map_err(|e| LibraryError::Git(format!("descends_from graph_descendant_of: {e}")))
        })
        .await
        .map_err(|e| LibraryError::Git(format!("descends_from join: {e}")))?
    }

    /// Resolves `refname`'s current tip and classifies it against
    /// `required` in a SINGLE blocking call (one repo open, one
    /// resolve). `Ok(None)` when `refname` doesn't resolve; otherwise
    /// `Ok(Some((tip, current)))`, `current` meaning `tip` is
    /// `required` or a descendant of it.
    ///
    /// Callers that need the tip they just verified (a draft handle, a
    /// delete preflight) must use this rather than a separate
    /// `resolve_ref` + `descends_from` pair: a concurrent fetch landing
    /// between two independent blocking calls can advance the ref, so
    /// `descends_from` would re-read a newer tip than the one
    /// `resolve_ref` returned — the caller then embeds the STALE tip
    /// having only verified the FRESH one.
    pub async fn resolve_current(
        &self,
        refname: &str,
        required: &str,
    ) -> Result<Option<(String, bool)>, LibraryError> {
        let repo_path = self.repo_path.clone();
        let refname = refname.to_string();
        let required_owned = required.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<(String, bool)>, LibraryError> {
            let repo = git2::Repository::open_bare(&repo_path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            let tip = match repo.find_reference(&refname) {
                Ok(r) => r.target(),
                Err(e) if e.code() == git2::ErrorCode::NotFound => None,
                Err(e) => return Err(LibraryError::Git(format!("resolve_current resolve: {e}"))),
            };
            let Some(tip) = tip else {
                return Ok(None);
            };
            let ancestor = git2::Oid::from_str(&required_owned)
                .map_err(|e| LibraryError::Git(format!("resolve_current parse required: {e}")))?;
            let current = if tip == ancestor {
                true
            } else if repo.find_commit(ancestor).is_err() {
                false // `required`'s commit not fetched into this clone yet
            } else {
                repo.graph_descendant_of(tip, ancestor).map_err(|e| {
                    LibraryError::Git(format!("resolve_current graph_descendant_of: {e}"))
                })?
            };
            Ok(Some((tip.to_string(), current)))
        })
        .await
        .map_err(|e| LibraryError::Git(format!("resolve_current join: {e}")))?
    }

    /// Gate for every read at `refs/heads/main` HEAD: checks the
    /// published fence against this replica's locally observed head,
    /// waking the fetcher and parking (one fetch serving every waiter)
    /// if this replica is behind, rather than fetching itself. See the
    /// design notes in the "space reads at HEAD wait for the published
    /// main head" commit body for the full argument.
    async fn ensure_main_current(&self) -> Result<(), LibraryError> {
        let fence = Self::load_main_head_row(&self.outbox, &self.pool)
            .await?
            .map(|h| h.oid);
        let Some(fence) = fence else {
            // Nothing ever published — no drua write has landed on
            // main yet (or the fence row was manually cleared).
            return Ok(());
        };
        if self.local_main.borrow().as_deref() == Some(fence.as_str()) {
            return Ok(()); // hot path
        }
        if self.descends_from("refs/heads/main", &fence).await? {
            return Ok(()); // ahead of the fence (human push, or a later commit)
        }

        self.commit_notify.notify_one();
        let mut rx = self.local_main.subscribe();
        let waited = tokio::time::timeout(self.catch_up_timeout, async {
            loop {
                if rx.borrow().as_deref() == Some(fence.as_str())
                    || self.descends_from("refs/heads/main", &fence).await?
                {
                    return Ok::<(), LibraryError>(());
                }
                rx.changed()
                    .await
                    .map_err(|_| LibraryError::Git("local_main watch closed".into()))?;
            }
        })
        .await;
        match waited {
            Ok(result) => result,
            Err(_) => Err(LibraryError::StaleReplica {
                refname: "refs/heads/main".to_string(),
                required: fence,
                local: self.local_main.borrow().clone(),
            }),
        }
    }

    /// Parks until `refname` resolves to `required` or a descendant of
    /// it, waking the fetcher and polling only on `fetch_generation`
    /// changes (one fetch serving every waiter) rather than fetching
    /// itself. The draft counterpart of [`Self::ensure_main_current`] —
    /// unlike main, a draft ref has no obix fence; `required` is
    /// `changesets.head_oid`, already durable in Postgres, so the wait
    /// only needs to re-resolve the ref on each fetch.
    ///
    /// `Ok(None)` means `refname` resolved to nothing after a fetch — a
    /// genuinely deleted ref, not a replica that is merely behind; the
    /// caller should treat that the same as "missing" today, not as
    /// `StaleReplica`. `Err(StaleReplica)` after `catch_up_timeout`.
    pub async fn wait_for_ref(
        &self,
        refname: &str,
        required: &str,
    ) -> Result<Option<String>, LibraryError> {
        self.commit_notify.notify_one();
        let mut rx = self.fetch_generation.subscribe();
        let mut last_seen: Option<String> = None;
        let waited = tokio::time::timeout(self.catch_up_timeout, async {
            loop {
                // `resolve_current` resolves and classifies `refname`
                // in one blocking call; a separate resolve +
                // descends_from pair here would have the same TOCTOU a
                // concurrent fetch could exploit as the one this
                // method exists to close for its callers (see
                // `resolve_current`'s doc).
                match self.resolve_current(refname, required).await? {
                    None => {
                        last_seen = None;
                        return Ok(None);
                    }
                    Some((tip, true)) => {
                        last_seen = Some(tip.clone());
                        return Ok(Some(tip));
                    }
                    Some((tip, false)) => last_seen = Some(tip),
                }
                rx.changed()
                    .await
                    .map_err(|_| LibraryError::Git("fetch_generation watch closed".into()))?;
            }
        })
        .await;
        match waited {
            Ok(result) => result,
            Err(_) => Err(LibraryError::StaleReplica {
                refname: refname.to_string(),
                required: required.to_string(),
                local: last_seen,
            }),
        }
    }

    /// Read the blob at `path` from HEAD's tree. `Ok(None)` when the
    /// path doesn't exist (or HEAD is unborn).
    #[tracing::instrument(name = "library.git.read_blob_at_head", skip_all, fields(%path))]
    pub async fn read_blob_at_head(&self, path: &str) -> Result<Option<Vec<u8>>, LibraryError> {
        self.ensure_main_current().await?;
        let repo_path = self.repo_path.clone();
        let path = path.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<Vec<u8>>, LibraryError> {
            let repo = git2::Repository::open_bare(&repo_path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            let Some(tree) = Self::head_tree(&repo)? else {
                return Ok(None);
            };
            Self::blob_in_tree(&repo, &tree, &path)
        })
        .await
        .map_err(|e| LibraryError::Git(format!("read_blob_at_head join: {e}")))?
    }

    #[tracing::instrument(name = "library.git.read_blob_at", skip_all, fields(%commit_oid, %path))]
    pub async fn read_blob_at(
        &self,
        commit_oid: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, LibraryError> {
        let repo_path = self.repo_path.clone();
        let commit_oid = commit_oid.to_string();
        let path = path.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<Vec<u8>>, LibraryError> {
            let repo = git2::Repository::open_bare(&repo_path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            let tree = Self::commit_tree(&repo, &commit_oid)?;
            Self::blob_in_tree(&repo, &tree, &path)
        })
        .await
        .map_err(|e| LibraryError::Git(format!("read_blob_at join: {e}")))?
    }

    /// Lists immediate children of `dir_path` at HEAD's tree.
    /// `Ok(None)` when the directory doesn't exist (or HEAD is unborn).
    /// Empty `dir_path` lists the repo root.
    #[tracing::instrument(name = "library.git.list_dir_at_head", skip_all, fields(%dir_path))]
    pub async fn list_dir_at_head(
        &self,
        dir_path: &str,
    ) -> Result<Option<Vec<DirEntry>>, LibraryError> {
        self.ensure_main_current().await?;
        let repo_path = self.repo_path.clone();
        let dir_path = dir_path.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<Vec<DirEntry>>, LibraryError> {
            let repo = git2::Repository::open_bare(&repo_path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            let Some(root) = Self::head_tree(&repo)? else {
                return Ok(None);
            };
            Self::dir_entries(&repo, &root, &dir_path)
        })
        .await
        .map_err(|e| LibraryError::Git(format!("list_dir_at_head join: {e}")))?
    }

    #[tracing::instrument(name = "library.git.list_dir_at", skip_all, fields(%commit_oid, %dir_path))]
    pub async fn list_dir_at(
        &self,
        commit_oid: &str,
        dir_path: &str,
    ) -> Result<Option<Vec<DirEntry>>, LibraryError> {
        let repo_path = self.repo_path.clone();
        let commit_oid = commit_oid.to_string();
        let dir_path = dir_path.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<Vec<DirEntry>>, LibraryError> {
            let repo = git2::Repository::open_bare(&repo_path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            let root = Self::commit_tree(&repo, &commit_oid)?;
            Self::dir_entries(&repo, &root, &dir_path)
        })
        .await
        .map_err(|e| LibraryError::Git(format!("list_dir_at join: {e}")))?
    }

    /// Recursively walk every blob under `dir_path` at HEAD's tree.
    /// Returns `(absolute_path, content)` pairs (paths relative to the
    /// repo root). Empty `dir_path` walks the entire tree; a `dir_path`
    /// naming a blob yields just that blob, so callers can scope a walk
    /// to a single file. `Ok(None)` when the path doesn't exist (or HEAD
    /// is unborn) — distinct from `Ok(Some(vec![]))` for an empty tree.
    #[tracing::instrument(name = "library.git.walk_blobs_at_head", skip_all, fields(%dir_path))]
    pub async fn walk_blobs_at_head(
        &self,
        dir_path: &str,
    ) -> Result<Option<BlobEntries>, LibraryError> {
        self.ensure_main_current().await?;
        let repo_path = self.repo_path.clone();
        let dir_path = dir_path.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<BlobEntries>, LibraryError> {
            let repo = git2::Repository::open_bare(&repo_path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            Self::blobs_at_head(&repo, &dir_path)
        })
        .await
        .map_err(|e| LibraryError::Git(format!("walk_blobs_at_head join: {e}")))?
    }

    #[tracing::instrument(name = "library.git.walk_blobs_at", skip_all, fields(%commit_oid, %dir_path))]
    pub async fn walk_blobs_at(
        &self,
        commit_oid: &str,
        dir_path: &str,
    ) -> Result<Option<BlobEntries>, LibraryError> {
        let repo_path = self.repo_path.clone();
        let commit_oid = commit_oid.to_string();
        let dir_path = dir_path.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<BlobEntries>, LibraryError> {
            let repo = git2::Repository::open_bare(&repo_path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            let tree = Self::commit_tree(&repo, &commit_oid)?;
            Self::blobs_in_tree(&repo, &tree, &dir_path)
        })
        .await
        .map_err(|e| LibraryError::Git(format!("walk_blobs_at join: {e}")))?
    }

    fn head_tree(repo: &git2::Repository) -> Result<Option<git2::Tree<'_>>, LibraryError> {
        let Ok(head) = repo.head() else {
            return Ok(None);
        };
        let tree = head
            .peel_to_commit()
            .and_then(|c| c.tree())
            .map_err(|e| LibraryError::Git(format!("peel head tree: {e}")))?;
        Ok(Some(tree))
    }

    fn commit_tree<'repo>(
        repo: &'repo git2::Repository,
        oid: &str,
    ) -> Result<git2::Tree<'repo>, LibraryError> {
        let parsed = git2::Oid::from_str(oid)
            .map_err(|e| LibraryError::Git(format!("parse commit oid: {e}")))?;
        Self::find_commit_typed(repo, parsed)?
            .tree()
            .map_err(|e| LibraryError::Git(format!("commit tree: {e}")))
    }

    fn find_commit_typed(
        repo: &git2::Repository,
        oid: git2::Oid,
    ) -> Result<git2::Commit<'_>, LibraryError> {
        repo.find_commit(oid).map_err(|e| {
            if e.code() == git2::ErrorCode::NotFound {
                LibraryError::MissingObject {
                    oid: oid.to_string(),
                }
            } else {
                LibraryError::Git(format!("find commit {oid}: {e}"))
            }
        })
    }

    fn blobs_at_head(
        repo: &git2::Repository,
        dir_path: &str,
    ) -> Result<Option<BlobEntries>, LibraryError> {
        let Some(tree) = Self::head_tree(repo)? else {
            return Ok(None);
        };
        Self::blobs_in_tree(repo, &tree, dir_path)
    }

    fn dir_entries(
        repo: &git2::Repository,
        root: &git2::Tree,
        dir_path: &str,
    ) -> Result<Option<Vec<DirEntry>>, LibraryError> {
        let owned;
        let tree: &git2::Tree = if dir_path.is_empty() {
            root
        } else {
            let entry = match root.get_path(Path::new(dir_path)) {
                Ok(e) => e,
                Err(_) => return Ok(None),
            };
            if entry.kind() != Some(git2::ObjectType::Tree) {
                return Ok(None);
            }
            owned = repo
                .find_tree(entry.id())
                .map_err(|e| LibraryError::Git(format!("find subtree: {e}")))?;
            &owned
        };
        let mut out = Vec::with_capacity(tree.iter().count());
        for entry in tree.iter() {
            let Some(name) = entry.name() else { continue };
            out.push(DirEntry {
                name: name.to_string(),
                is_dir: entry.kind() == Some(git2::ObjectType::Tree),
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Some(out))
    }

    fn blobs_in_tree(
        repo: &git2::Repository,
        root: &git2::Tree,
        dir_path: &str,
    ) -> Result<Option<BlobEntries>, LibraryError> {
        let owned;
        let (subtree, prefix): (&git2::Tree, String) = if dir_path.is_empty() {
            (root, String::new())
        } else {
            let Ok(entry) = root.get_path(Path::new(dir_path)) else {
                return Ok(None);
            };
            match entry.kind() {
                Some(git2::ObjectType::Blob) => {
                    let blob = repo
                        .find_blob(entry.id())
                        .map_err(|e| LibraryError::Git(format!("find blob: {e}")))?;
                    return Ok(Some(vec![(dir_path.to_string(), blob.content().to_vec())]));
                }
                Some(git2::ObjectType::Tree) => {
                    owned = repo
                        .find_tree(entry.id())
                        .map_err(|e| LibraryError::Git(format!("find subtree: {e}")))?;
                    (&owned, format!("{dir_path}/"))
                }
                _ => return Ok(None),
            }
        };
        let mut out = Vec::new();
        subtree
            .walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
                if entry.kind() != Some(git2::ObjectType::Blob) {
                    return git2::TreeWalkResult::Ok;
                }
                let Some(name) = entry.name() else {
                    return git2::TreeWalkResult::Ok;
                };
                let rel = format!("{prefix}{dir}{name}");
                if let Ok(blob) = repo.find_blob(entry.id()) {
                    out.push((rel, blob.content().to_vec()));
                }
                git2::TreeWalkResult::Ok
            })
            .map_err(|e| LibraryError::Git(format!("tree walk: {e}")))?;
        Ok(Some(out))
    }

    /// Dates for every blob under `prefix` (repo-relative, trailing
    /// slash optional) at HEAD. `Ok(None)` when HEAD is unborn.
    /// Returned keys — and the cache's — have `prefix` stripped off,
    /// so callers get paths relative to it.
    ///
    /// Served from a per-prefix cache keyed by HEAD; a stale entry is
    /// brought forward by folding only the first-parent commits since
    /// the cached HEAD, rather than re-walking all of history. If the
    /// cached HEAD is no longer an ancestor of the current HEAD (a
    /// force-push to the library, or `main` moved sideways), the
    /// cached entry is discarded and a full walk runs instead —
    /// folding onto a disconnected base would silently attribute
    /// dates to the wrong history.
    #[tracing::instrument(name = "library.git.path_dates_at_head", skip_all, fields(%prefix))]
    pub async fn path_dates_at_head(
        &self,
        prefix: &str,
    ) -> Result<Option<Arc<PathDatesMap>>, LibraryError> {
        self.ensure_main_current().await?;
        let repo_path = self.repo_path.clone();
        let prefix = prefix.to_string();
        let cache = Arc::clone(&self.path_dates);
        tokio::task::spawn_blocking(move || -> Result<Option<Arc<PathDatesMap>>, LibraryError> {
            let repo = git2::Repository::open_bare(&repo_path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            Self::path_dates_blocking(&repo, &prefix, &cache)
        })
        .await
        .map_err(|e| LibraryError::Git(format!("path_dates_at_head join: {e}")))?
    }

    /// Blocking body of [`Self::path_dates_at_head`], factored out so
    /// unit tests can exercise it against a hand-built `git2::Repository`
    /// without a full `GitEngine` (mirrors `walk_blobs_at_head` /
    /// `walk_blobs_at`).
    fn path_dates_blocking(
        repo: &git2::Repository,
        prefix: &str,
        cache: &std::sync::Mutex<HashMap<String, CachedPathDates>>,
    ) -> Result<Option<Arc<PathDatesMap>>, LibraryError> {
        let Ok(head) = repo.head() else {
            return Ok(None);
        };
        let Some(head_oid) = head.target() else {
            return Ok(None);
        };

        let stale = {
            let guard = cache.lock().expect("path_dates cache lock poisoned");
            guard.get(prefix).map(|c| (c.head, Arc::clone(&c.dates)))
        };
        if let Some((cached_head, dates)) = &stale {
            if *cached_head == head_oid {
                return Ok(Some(Arc::clone(dates)));
            }
        }

        let fold_base = match &stale {
            Some((cached_head, dates))
                if repo
                    .graph_descendant_of(head_oid, *cached_head)
                    .map_err(|e| {
                        LibraryError::Git(format!("path_dates graph_descendant_of: {e}"))
                    })? =>
            {
                Some((*cached_head, (**dates).clone()))
            }
            _ => None,
        };

        let mut walk = repo
            .revwalk()
            .map_err(|e| LibraryError::Git(format!("path_dates revwalk: {e}")))?;
        walk.simplify_first_parent()
            .map_err(|e| LibraryError::Git(format!("path_dates simplify: {e}")))?;
        walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::TIME)
            .map_err(|e| LibraryError::Git(format!("path_dates sort: {e}")))?;
        walk.push(head_oid)
            .map_err(|e| LibraryError::Git(format!("path_dates push: {e}")))?;
        if let Some((cached_head, _)) = &fold_base {
            walk.hide(*cached_head)
                .map_err(|e| LibraryError::Git(format!("path_dates hide: {e}")))?;
        }

        let mut oids = Vec::new();
        for oid in walk {
            oids.push(oid.map_err(|e| LibraryError::Git(format!("path_dates next: {e}")))?);
        }
        oids.reverse();

        let strip_prefix = normalize_prefix(prefix);
        let mut map = fold_base.map(|(_, m)| m).unwrap_or_default();
        for oid in oids {
            let commit = repo
                .find_commit(oid)
                .map_err(|e| LibraryError::Git(format!("path_dates find commit: {e}")))?;
            let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
            let commit_tree = commit
                .tree()
                .map_err(|e| LibraryError::Git(format!("path_dates commit tree: {e}")))?;

            let mut opts = git2::DiffOptions::new();
            if !strip_prefix.is_empty() {
                opts.pathspec(&strip_prefix);
            }
            let mut diff = repo
                .diff_tree_to_tree(parent_tree.as_ref(), Some(&commit_tree), Some(&mut opts))
                .map_err(|e| LibraryError::Git(format!("path_dates diff: {e}")))?;
            let mut find_opts = git2::DiffFindOptions::new();
            find_opts.renames(true);
            diff.find_similar(Some(&mut find_opts))
                .map_err(|e| LibraryError::Git(format!("path_dates find_similar: {e}")))?;

            let events: Vec<PathEvent> = diff
                .deltas()
                .filter_map(|delta| match delta.status() {
                    git2::Delta::Added | git2::Delta::Modified => {
                        delta.new_file().path().and_then(|p| p.to_str()).map(|p| {
                            PathEvent::Touched {
                                path: strip(&strip_prefix, p),
                            }
                        })
                    }
                    git2::Delta::Renamed => {
                        let from = delta.old_file().path().and_then(|p| p.to_str());
                        let to = delta.new_file().path().and_then(|p| p.to_str());
                        match (from, to) {
                            (Some(from), Some(to)) => Some(PathEvent::Renamed {
                                from: strip(&strip_prefix, from),
                                to: strip(&strip_prefix, to),
                            }),
                            _ => None,
                        }
                    }
                    git2::Delta::Deleted => {
                        delta.old_file().path().and_then(|p| p.to_str()).map(|p| {
                            PathEvent::Deleted {
                                path: strip(&strip_prefix, p),
                            }
                        })
                    }
                    _ => None,
                })
                .collect();
            if events.is_empty() {
                continue;
            }
            let at = DateTime::<Utc>::from_timestamp(commit.time().seconds(), 0)
                .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
            fold_path_dates(&mut map, at, events);
        }

        let dates = Arc::new(map);
        {
            let mut guard = cache.lock().expect("path_dates cache lock poisoned");
            guard.insert(
                prefix.to_string(),
                CachedPathDates {
                    head: head_oid,
                    dates: Arc::clone(&dates),
                },
            );
        }
        Ok(Some(dates))
    }

    #[tracing::instrument(name = "library.git.fetch_and_head", skip_all)]
    pub async fn fetch_and_head(&self) -> Result<Option<String>, LibraryError> {
        let _guard = self.repo_mutex.lock().await;
        let token = Self::fresh_token(self.github_app.as_ref()).await;
        let path = self.repo_path.clone();

        let head = tokio::task::spawn_blocking(move || -> Result<Option<String>, LibraryError> {
            let repo = git2::Repository::open_bare(&path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            Self::fetch_origin(&repo, token.as_deref())?;
            let head = match repo.head() {
                Ok(r) => r.target().map(|oid| oid.to_string()),
                Err(_) => None,
            };
            Ok(head)
        })
        .await
        .map_err(|e| LibraryError::Git(format!("fetch_and_head join: {e}")))??;

        self.local_main.send_replace(head.clone());
        self.fetch_generation.send_modify(|g| *g += 1);
        Ok(head)
    }

    #[tracing::instrument(name = "library.git.resolve_ref", skip_all, fields(%refname))]
    pub async fn resolve_ref(&self, refname: &str) -> Result<Option<String>, LibraryError> {
        let repo_path = self.repo_path.clone();
        let refname = refname.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<String>, LibraryError> {
            let repo = git2::Repository::open_bare(&repo_path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            let result = match repo.find_reference(&refname) {
                Ok(r) => Ok(r.target().map(|oid| oid.to_string())),
                Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
                Err(e) => Err(LibraryError::Git(format!("resolve_ref: {e}"))),
            };
            result
        })
        .await
        .map_err(|e| LibraryError::Git(format!("resolve_ref join: {e}")))?
    }

    /// Refs whose name starts with `prefix`, as `(name, oid)` pairs. A
    /// local read against this replica's clone; does not go through the
    /// write queue.
    #[tracing::instrument(name = "library.git.list_refs", skip_all, fields(%prefix))]
    pub async fn list_refs(&self, prefix: &str) -> Result<Vec<(String, String)>, LibraryError> {
        let repo_path = self.repo_path.clone();
        let prefix = prefix.to_string();
        tokio::task::spawn_blocking(move || -> Result<Vec<(String, String)>, LibraryError> {
            let repo = git2::Repository::open_bare(&repo_path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            Self::list_refs_blocking(&repo, &prefix)
        })
        .await
        .map_err(|e| LibraryError::Git(format!("list_refs join: {e}")))?
    }

    fn list_refs_blocking(
        repo: &git2::Repository,
        prefix: &str,
    ) -> Result<Vec<(String, String)>, LibraryError> {
        let refs = repo
            .references_glob(&format!("{prefix}*"))
            .map_err(|e| LibraryError::Git(format!("list_refs: {e}")))?;
        let mut out = Vec::new();
        for r in refs {
            let r = r.map_err(|e| LibraryError::Git(format!("list_refs: {e}")))?;
            if let (Some(name), Some(oid)) = (r.name(), r.target()) {
                out.push((name.to_string(), oid.to_string()));
            }
        }
        Ok(out)
    }

    /// Creates `refname` at `oid`, pushed immediately (see
    /// [`Self::apply_create_ref_blocking`]). Routed through the write
    /// queue like every other ref mutation, so it shares the advisory
    /// lock and wakes peer replicas on success.
    #[tracing::instrument(name = "library.git.create_ref", skip_all, fields(%refname, %oid))]
    pub async fn create_ref(&self, refname: &str, oid: &str) -> Result<(), LibraryError> {
        self.enqueue(BatchOp {
            commit_message: String::new(),
            kind: BatchOpKind::CreateRef {
                oid: oid.to_string(),
                push: true,
            },
            attribution: CommitAttribution::library_default(),
            target_ref: Some(refname.to_string()),
            on_committed: None,
        })
        .await
        .map(|_| ())
    }

    #[tracing::instrument(name = "library.git.delete_ref", skip_all, fields(%refname, %push))]
    pub async fn delete_ref(&self, refname: &str, push: bool) -> Result<(), LibraryError> {
        self.enqueue(BatchOp {
            commit_message: String::new(),
            kind: BatchOpKind::DeleteRef { push },
            attribution: CommitAttribution::library_default(),
            target_ref: Some(refname.to_string()),
            on_committed: None,
        })
        .await
        .map(|_| ())
    }

    #[tracing::instrument(name = "library.git.merge_base", skip_all, fields(%a, %b))]
    pub async fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>, LibraryError> {
        let repo_path = self.repo_path.clone();
        let a = a.to_string();
        let b = b.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<String>, LibraryError> {
            let repo = git2::Repository::open_bare(&repo_path)
                .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
            let a_oid =
                git2::Oid::from_str(&a).map_err(|e| LibraryError::Git(format!("parse a: {e}")))?;
            let b_oid =
                git2::Oid::from_str(&b).map_err(|e| LibraryError::Git(format!("parse b: {e}")))?;
            Self::find_commit_typed(&repo, a_oid)?;
            Self::find_commit_typed(&repo, b_oid)?;
            match repo.merge_base(a_oid, b_oid) {
                Ok(oid) => Ok(Some(oid.to_string())),
                Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
                Err(e) => Err(LibraryError::Git(format!("merge_base: {e}"))),
            }
        })
        .await
        .map_err(|e| LibraryError::Git(format!("merge_base join: {e}")))?
    }

    #[tracing::instrument(name = "library.git.merge_trees", skip_all, fields(%base, %ours, %theirs))]
    pub async fn merge_trees(
        &self,
        base: &str,
        ours: &str,
        theirs: &str,
    ) -> Result<Result<String, Vec<String>>, LibraryError> {
        let repo_path = self.repo_path.clone();
        let base = base.to_string();
        let ours = ours.to_string();
        let theirs = theirs.to_string();
        tokio::task::spawn_blocking(
            move || -> Result<Result<String, Vec<String>>, LibraryError> {
                let repo = git2::Repository::open_bare(&repo_path)
                    .map_err(|e| LibraryError::Git(format!("open bare: {e}")))?;
                Self::merge_trees_blocking(&repo, &base, &ours, &theirs)
            },
        )
        .await
        .map_err(|e| LibraryError::Git(format!("merge_trees join: {e}")))?
    }

    fn merge_trees_blocking(
        repo: &git2::Repository,
        base: &str,
        ours: &str,
        theirs: &str,
    ) -> Result<Result<String, Vec<String>>, LibraryError> {
        let base_tree = Self::commit_tree(repo, base)?;
        let ours_tree = Self::commit_tree(repo, ours)?;
        let theirs_tree = Self::commit_tree(repo, theirs)?;
        let mut index = repo
            .merge_trees(&base_tree, &ours_tree, &theirs_tree, None)
            .map_err(|e| LibraryError::Git(format!("merge_trees: {e}")))?;
        if index.has_conflicts() {
            let mut paths: Vec<String> = Vec::new();
            for conflict in index
                .conflicts()
                .map_err(|e| LibraryError::Git(format!("conflicts: {e}")))?
            {
                let conflict = conflict.map_err(|e| LibraryError::Git(format!("conflict: {e}")))?;
                for entry in [conflict.ancestor, conflict.our, conflict.their]
                    .into_iter()
                    .flatten()
                {
                    let path = String::from_utf8_lossy(&entry.path).into_owned();
                    if !paths.contains(&path) {
                        paths.push(path);
                    }
                }
            }
            paths.sort();
            return Ok(Err(paths));
        }
        let tree_oid = index
            .write_tree_to(repo)
            .map_err(|e| LibraryError::Git(format!("write merged tree: {e}")))?;
        Ok(Ok(tree_oid.to_string()))
    }

    async fn plan_merge_into_main(
        &self,
        changeset_tip: &str,
    ) -> Result<(String, Result<String, Vec<String>>), LibraryError> {
        let main_oid = self
            .resolve_ref("refs/heads/main")
            .await?
            .ok_or_else(|| LibraryError::Git("merge_into_main: main has no target".into()))?;
        let base = self
            .merge_base(&main_oid, changeset_tip)
            .await?
            .ok_or_else(|| LibraryError::Git("merge_into_main: no merge base with main".into()))?;
        let merged = self.merge_trees(&base, changeset_tip, &main_oid).await?;
        Ok((base, merged))
    }

    #[tracing::instrument(name = "library.git.merge_into_main", skip_all, fields(%changeset_tip))]
    pub async fn merge_into_main(
        &self,
        changeset_tip: &str,
        message: String,
        attribution: CommitAttribution,
    ) -> Result<String, LibraryError> {
        let (base, merged) = match self.plan_merge_into_main(changeset_tip).await {
            Err(LibraryError::MissingObject { oid }) => {
                tracing::info!(%oid, "merge_into_main: commit missing locally; fetching once");
                self.fetch_and_head().await?;
                self.plan_merge_into_main(changeset_tip).await?
            }
            planned => planned?,
        };
        if let Err(paths) = merged {
            return Err(LibraryError::MergeConflicts { paths });
        }
        let oid = self
            .enqueue(BatchOp {
                commit_message: message,
                kind: BatchOpKind::MergeCommit {
                    base_oid: base,
                    second_parent: changeset_tip.to_string(),
                },
                attribution,
                target_ref: None,
                on_committed: None,
            })
            .await?;
        oid.ok_or_else(|| LibraryError::Git("merge_into_main: produced no commit".into()))
    }

    /// Squash-rebases `refname` onto `onto`, refused unless `refname`'s
    /// tip is `expected_tip` (the caller's last-known head — see
    /// [`Self::apply_rebase_blocking`]). The conflict check here runs
    /// unlocked against whatever this replica's clone currently has, as
    /// a fast fail; it can be stale, since the queued op re-checks the
    /// tip and re-merges after a fetch under the write lock regardless.
    #[tracing::instrument(name = "library.git.rebase_ref", skip_all, fields(%refname, %onto))]
    pub async fn rebase_ref(
        &self,
        refname: &str,
        onto: &str,
        expected_tip: &str,
        message: String,
        attribution: CommitAttribution,
    ) -> Result<Result<(String, String), Vec<String>>, LibraryError> {
        if let Ok(Some(base)) = self.merge_base(expected_tip, onto).await {
            if let Ok(Err(conflicts)) = self.merge_trees(&base, expected_tip, onto).await {
                return Ok(Err(conflicts));
            }
        }

        let result = self
            .enqueue(BatchOp {
                commit_message: message,
                kind: BatchOpKind::Rebase {
                    onto: onto.to_string(),
                    expected_tip: expected_tip.to_string(),
                },
                attribution,
                target_ref: Some(refname.to_string()),
                on_committed: None,
            })
            .await;
        match result {
            Ok(Some(new_head)) => Ok(Ok((onto.to_string(), new_head))),
            Ok(None) => Err(LibraryError::Git("rebase_ref: produced no commit".into())),
            Err(LibraryError::MergeConflicts { paths }) => Ok(Err(paths)),
            Err(e) => Err(e),
        }
    }

    /// Blind overwrite (or create) of `path`.
    #[tracing::instrument(name = "library.git.write_file", skip_all, fields(%path))]
    pub async fn write_file(
        &self,
        path: String,
        content: Vec<u8>,
        commit_message: String,
        attribution: CommitAttribution,
    ) -> Result<(), LibraryError> {
        self.enqueue(BatchOp {
            commit_message,
            kind: BatchOpKind::Write { path, content },
            attribution,
            target_ref: None,
            on_committed: None,
        })
        .await
        .map(|_| ())
    }

    #[tracing::instrument(name = "library.git.write_file_at", skip_all, fields(%path, target_ref = target_ref.as_deref().unwrap_or("refs/heads/main")))]
    pub async fn write_file_at(
        &self,
        target_ref: Option<String>,
        path: String,
        content: Vec<u8>,
        commit_message: String,
        attribution: CommitAttribution,
        on_committed: Option<OnCommitted>,
    ) -> Result<Option<String>, LibraryError> {
        self.enqueue(BatchOp {
            commit_message,
            kind: BatchOpKind::Write { path, content },
            attribution,
            target_ref,
            on_committed,
        })
        .await
    }

    /// Remove `path`. No-op if absent at HEAD.
    #[tracing::instrument(name = "library.git.delete_file", skip_all, fields(%path))]
    pub async fn delete_file(
        &self,
        path: String,
        commit_message: String,
        attribution: CommitAttribution,
    ) -> Result<(), LibraryError> {
        self.enqueue(BatchOp {
            commit_message,
            kind: BatchOpKind::Delete { path },
            attribution,
            target_ref: None,
            on_committed: None,
        })
        .await
        .map(|_| ())
    }

    #[tracing::instrument(name = "library.git.delete_file_at", skip_all, fields(%path, target_ref = target_ref.as_deref().unwrap_or("refs/heads/main")))]
    pub async fn delete_file_at(
        &self,
        target_ref: Option<String>,
        path: String,
        commit_message: String,
        attribution: CommitAttribution,
        on_committed: Option<OnCommitted>,
    ) -> Result<Option<String>, LibraryError> {
        self.enqueue(BatchOp {
            commit_message,
            kind: BatchOpKind::Delete { path },
            attribution,
            target_ref,
            on_committed,
        })
        .await
    }

    /// Read–modify–write at `path`. The closure runs against the
    /// freshest content (parent-commit's tree) and may return
    /// `Err(LibraryError::Validation(_))` to abort just this op.
    #[tracing::instrument(name = "library.git.update_file", skip_all, fields(%path))]
    pub async fn update_file(
        &self,
        path: String,
        update: BatchRmwFn,
        commit_message: String,
        attribution: CommitAttribution,
    ) -> Result<(), LibraryError> {
        self.enqueue(BatchOp {
            commit_message,
            kind: BatchOpKind::Rmw { path, update },
            attribution,
            target_ref: None,
            on_committed: None,
        })
        .await
        .map(|_| ())
    }

    #[tracing::instrument(name = "library.git.update_file_at", skip_all, fields(%path, target_ref = target_ref.as_deref().unwrap_or("refs/heads/main")))]
    pub async fn update_file_at(
        &self,
        target_ref: Option<String>,
        path: String,
        update: BatchRmwFn,
        commit_message: String,
        attribution: CommitAttribution,
        on_committed: Option<OnCommitted>,
    ) -> Result<Option<String>, LibraryError> {
        self.enqueue(BatchOp {
            commit_message,
            kind: BatchOpKind::Rmw { path, update },
            attribution,
            target_ref,
            on_committed,
        })
        .await
    }

    /// Atomically rename `from` → `to`. Errors with `Validation` if
    /// `from` is missing or `to` already exists at the parent commit.
    #[tracing::instrument(name = "library.git.move_file", skip_all, fields(%from, %to))]
    pub async fn move_file(
        &self,
        from: String,
        to: String,
        commit_message: String,
        attribution: CommitAttribution,
    ) -> Result<(), LibraryError> {
        self.enqueue(BatchOp {
            commit_message,
            kind: BatchOpKind::Move { from, to },
            attribution,
            target_ref: None,
            on_committed: None,
        })
        .await
        .map(|_| ())
    }

    #[tracing::instrument(name = "library.git.move_file_at", skip_all, fields(%from, %to, target_ref = target_ref.as_deref().unwrap_or("refs/heads/main")))]
    pub async fn move_file_at(
        &self,
        target_ref: Option<String>,
        from: String,
        to: String,
        commit_message: String,
        attribution: CommitAttribution,
        on_committed: Option<OnCommitted>,
    ) -> Result<Option<String>, LibraryError> {
        self.enqueue(BatchOp {
            commit_message,
            kind: BatchOpKind::Move { from, to },
            attribution,
            target_ref,
            on_committed,
        })
        .await
    }

    /// Delete `from_path` and write `content` at `to_path` in a single
    /// commit. Used by the importer when rewriting an imported file to
    /// canonical form at a new path.
    #[tracing::instrument(name = "library.git.write_with_rename", skip_all, fields(%from_path, %to_path))]
    pub async fn write_with_rename(
        &self,
        from_path: String,
        to_path: String,
        content: Vec<u8>,
        commit_message: String,
        attribution: CommitAttribution,
    ) -> Result<(), LibraryError> {
        self.enqueue(BatchOp {
            commit_message,
            kind: BatchOpKind::WriteWithRename {
                from_path,
                to_path,
                content,
            },
            attribution,
            target_ref: None,
            on_committed: None,
        })
        .await
        .map(|_| ())
    }

    /// Recursively remove every blob under `dir_path` in one commit.
    /// No-op if the directory doesn't exist at HEAD.
    #[tracing::instrument(name = "library.git.delete_dir", skip_all, fields(%dir_path))]
    pub async fn delete_dir(
        &self,
        dir_path: String,
        commit_message: String,
        attribution: CommitAttribution,
    ) -> Result<(), LibraryError> {
        self.enqueue(BatchOp {
            commit_message,
            kind: BatchOpKind::DeleteDir { path: dir_path },
            attribution,
            target_ref: None,
            on_committed: None,
        })
        .await
        .map(|_| ())
    }

    /// Apply multiple `(path, content_opt)` changes in a single commit.
    /// `None` deletes (no-op if absent). No-op overall if the resulting
    /// tree matches HEAD.
    #[tracing::instrument(name = "library.git.commit_changes", skip_all, fields(count = changes.len()))]
    pub async fn commit_changes(
        &self,
        changes: Vec<(String, Option<Vec<u8>>)>,
        commit_message: String,
        attribution: CommitAttribution,
    ) -> Result<(), LibraryError> {
        if changes.is_empty() {
            return Ok(());
        }
        self.enqueue(BatchOp {
            commit_message,
            kind: BatchOpKind::MultiFile { changes },
            attribution,
            target_ref: None,
            on_committed: None,
        })
        .await
        .map(|_| ())
    }

    /// Failure to enqueue (writer task gone) or to receive the response
    /// (response channel closed) collapses to a `Git(_)` error.
    async fn enqueue(&self, op: BatchOp) -> WriteResult {
        let (tx, rx) = oneshot::channel();
        self.write_tx
            .send(QueuedOp { op, response: tx })
            .await
            .map_err(|_| LibraryError::Git("git writer task is gone".into()))?;
        rx.await
            .map_err(|_| LibraryError::Git("git writer dropped response".into()))?
    }

    /// Drains the queue forever: takes the first op, waits up to
    /// [`BATCH_WINDOW`] for siblings, then runs the whole batch as
    /// N commits + 1 push under the [`Self::repo_mutex`].
    #[allow(clippy::too_many_arguments)]
    async fn run_writer(
        repo_path: PathBuf,
        github_app: Option<Arc<GitHubAppTokenProvider>>,
        repo_mutex: Arc<Mutex<()>>,
        commit_notify: Arc<Notify>,
        mut rx: mpsc::Receiver<QueuedOp>,
        pool: PgPool,
        outbox: obix::Outbox<HeadEvent>,
        local_main: tokio::sync::watch::Sender<Option<String>>,
    ) {
        // A ref-level op that arrives mid-collection closes the batch
        // being filled and carries over as the next batch's first op,
        // instead of being interleaved into `batch` below — preserving
        // queue order without a general per-op interleaving scheme.
        let mut pending: Option<QueuedOp> = None;
        loop {
            let first = match pending.take() {
                Some(op) => op,
                None => match rx.recv().await {
                    Some(op) => op,
                    None => return,
                },
            };
            let batch = if first.op.kind.is_ref_level() {
                vec![first]
            } else {
                let mut batch = vec![first];
                let deadline = Instant::now() + BATCH_WINDOW;
                while batch.len() < MAX_BATCH {
                    let now = Instant::now();
                    let timeout = deadline.saturating_duration_since(now);
                    if timeout.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(timeout, rx.recv()).await {
                        Ok(Some(op)) if op.op.kind.is_ref_level() => {
                            pending = Some(op);
                            break;
                        }
                        Ok(Some(op)) => batch.push(op),
                        Ok(None) => return, // channel closed
                        Err(_) => break,    // window elapsed
                    }
                }
                batch
            };
            let any_ok = Self::process_batch(
                &repo_path,
                github_app.as_ref(),
                &repo_mutex,
                &pool,
                &outbox,
                &local_main,
                batch,
            )
            .await;
            if any_ok {
                commit_notify.notify_one();
            }
        }
    }

    #[tracing::instrument(name = "library.git.process_batch", skip_all, fields(n = batch.len()))]
    async fn process_batch(
        repo_path: &Path,
        github_app: Option<&Arc<GitHubAppTokenProvider>>,
        repo_mutex: &Mutex<()>,
        pool: &PgPool,
        outbox: &obix::Outbox<HeadEvent>,
        local_main: &tokio::sync::watch::Sender<Option<String>>,
        batch: Vec<QueuedOp>,
    ) -> bool {
        let _guard = repo_mutex.lock().await;
        // Cluster-wide push serialization (HA): the per-pod `repo_mutex` only
        // orders writes within a pod; this advisory lock ensures at most one
        // pod mutates a given ref at a time, so divergent ephemeral clones
        // can't race the remote into non-ff retries / lost commits. Locks
        // are per-ref (see `LIBRARY_PUSH_LOCK_NAMESPACE`) so unrelated drafts
        // don't serialize behind each other; every ref touched by this batch
        // is locked in sorted order, on this one connection, to avoid
        // deadlocking against another batch locking the same refs.
        //
        // SESSION-scoped (not `xact`): the git fetch/commit/push below runs
        // with no open transaction, so `idle_in_transaction_session_timeout`
        // can't reap it and drop the lock mid-push. Released explicitly after
        // (once per acquisition — these stack — never `pg_advisory_unlock_all`);
        // a crashed/closed connection releases it server-side too. Best
        // effort: a DB hiccup degrades to the prior unlocked behavior rather
        // than wedging all library writes.
        let mut refnames: Vec<String> = batch
            .iter()
            .map(|q| Self::ref_name(q.op.target_ref.as_deref()))
            .collect();
        refnames.sort();
        refnames.dedup();
        let mut lock_conn = Self::acquire_push_locks(pool, &refnames).await;
        let token = Self::fresh_token(github_app).await;
        let path = repo_path.to_path_buf();
        let n = batch.len();
        // Captured before `batch` is consumed below, so a fence-publish
        // failure (after the blocking commit/push closure returns) can be
        // mapped back onto exactly the ops that targeted `refs/heads/main`
        // without threading index/group bookkeeping out of that closure.
        let op_refnames: Vec<String> = batch
            .iter()
            .map(|q| Self::ref_name(q.op.target_ref.as_deref()))
            .collect();
        let (mut ops, responders): (Vec<BatchOp>, Vec<oneshot::Sender<WriteResult>>) =
            batch.into_iter().map(|q| (q.op, q.response)).unzip();
        let callbacks: Vec<Option<OnCommitted>> =
            ops.iter_mut().map(|o| o.on_committed.take()).collect();

        let (mut results, accepted) = tokio::task::spawn_blocking(move || {
            Self::commit_each_then_push_blocking(&path, ops, token.as_deref())
        })
        .await
        .unwrap_or_else(|e| {
            let msg = format!("commit_each_then_push join: {e}");
            (
                (0..n)
                    .map(|_| Err(LibraryError::Git(msg.clone())))
                    .collect(),
                HashMap::new(),
            )
        });

        let any_ok = results.iter().any(|r| r.is_ok());

        // Publish the fence AFTER the push is confirmed upstream (the
        // per-ref lock for `refs/heads/main` is still held here), so the
        // published oid is never ahead of what a reader can actually fetch.
        // One retry per OQ-4; if both attempts fail, the commits are still
        // upstream, but no peer is guaranteed to see them yet, so every
        // `Ok` result from the main group becomes `FencePublish` rather
        // than silently reporting success a peer might not observe.
        if let Some(main_tip) = accepted.get("refs/heads/main") {
            match Self::publish_main_head_with_retry(outbox, main_tip).await {
                Ok(()) => {
                    local_main.send_replace(Some(main_tip.clone()));
                }
                Err(e) => {
                    tracing::error!(error = %e, "library fence publish failed twice; failing the main group's writes");
                    let msg = e.to_string();
                    for (i, refname) in op_refnames.iter().enumerate() {
                        if refname == "refs/heads/main" && results[i].is_ok() {
                            results[i] = Err(LibraryError::FencePublish(msg.clone()));
                        }
                    }
                }
            }
        }

        // Unlike the main fence, nothing downstream relies on this being
        // observed (a draft's fence is `changesets.head_oid`), so a failure
        // only costs peers a ticker interval.
        if let Some((refname, oid)) = accepted
            .iter()
            .filter(|(refname, _)| refname.as_str() != "refs/heads/main")
            .min_by_key(|(refname, _)| refname.as_str())
        {
            if let Err(e) = Self::publish_ref_head(outbox, refname, oid).await {
                tracing::warn!(error = %e, %refname, "library ref-head publish failed; peers fall back to their ticker");
            }
        }

        // Journal the commit while this ref's push lock is still held —
        // the same serialization that orders the pushes also orders these
        // callbacks, so two journal writes for one draft can never
        // collide. Only `Ok(Some(oid))` gets a callback: an `Err` was
        // never pushed, a `None` was a no-op (nothing to journal), and a
        // result the fence-publish block above downgraded to
        // `FencePublish` has no `Ok` left to match either — consistent
        // with how its own caller sees it.
        for (cb, res) in callbacks.into_iter().zip(results.iter()) {
            if let (Some(cb), Ok(Some(oid))) = (cb, res) {
                if let Err(e) = cb(oid.clone()).await {
                    tracing::warn!(error = %e, oid, "git batch: on_committed callback failed; the commit is upstream, the journal will catch up on the next write or observe tick");
                }
            }
        }

        if let Some(mut conn) = lock_conn.take() {
            for refname in refnames.iter().rev() {
                if let Err(e) = sqlx::query("SELECT pg_advisory_unlock($1, hashtext($2))")
                    .bind(LIBRARY_PUSH_LOCK_NAMESPACE)
                    .bind(refname)
                    .execute(&mut *conn)
                    .await
                {
                    tracing::warn!(error = %e, %refname, "library push lock: release failed");
                }
            }
        }
        for (resp, res) in responders.into_iter().zip(results) {
            let _ = resp.send(res);
        }
        any_ok
    }

    /// Acquires the per-ref advisory lock for every name in `refnames`
    /// (already sorted) on one connection, in order. `None` — proceed
    /// unlocked — if the pool can't hand out a connection, or if any
    /// acquisition fails partway (the connection is dropped, which
    /// releases whatever locks this session did take).
    async fn acquire_push_locks(
        pool: &PgPool,
        refnames: &[String],
    ) -> Option<sqlx::pool::PoolConnection<sqlx::Postgres>> {
        let mut conn = match pool.acquire().await {
            Ok(conn) => conn,
            Err(e) => {
                tracing::warn!(error = %e, "library push lock: connection failed; proceeding unlocked");
                return None;
            }
        };
        for refname in refnames {
            if let Err(e) = sqlx::query("SELECT pg_advisory_lock($1, hashtext($2))")
                .bind(LIBRARY_PUSH_LOCK_NAMESPACE)
                .bind(refname)
                .execute(&mut *conn)
                .await
            {
                tracing::warn!(error = %e, %refname, "library push lock: acquire failed; proceeding unlocked");
                return None;
            }
        }
        Some(conn)
    }

    /// Upserts the cross-replica fence row (`event_type` is UNIQUE, so
    /// this overwrites rather than accumulates — see
    /// [`MAIN_HEAD_EVENT`]) and wakes every subscribed peer listener.
    async fn publish_main_head(
        outbox: &obix::Outbox<HeadEvent>,
        oid: &str,
    ) -> Result<(), sqlx::Error> {
        outbox
            .publish_ephemeral(
                MAIN_HEAD_EVENT,
                HeadEvent {
                    oid: oid.to_string(),
                    refname: None,
                },
            )
            .await
    }

    async fn publish_ref_head(
        outbox: &obix::Outbox<HeadEvent>,
        refname: &str,
        oid: &str,
    ) -> Result<(), sqlx::Error> {
        outbox
            .publish_ephemeral(
                REF_HEAD_EVENT,
                HeadEvent {
                    oid: oid.to_string(),
                    refname: Some(refname.to_string()),
                },
            )
            .await
    }

    /// [`Self::publish_main_head`] with one retry (OQ-4) before giving
    /// up. Logs the first failure; the second is left for the caller.
    async fn publish_main_head_with_retry(
        outbox: &obix::Outbox<HeadEvent>,
        oid: &str,
    ) -> Result<(), sqlx::Error> {
        if let Err(e) = Self::publish_main_head(outbox, oid).await {
            tracing::warn!(error = %e, "library fence publish failed; retrying once");
            Self::publish_main_head(outbox, oid).await?;
        }
        Ok(())
    }

    /// Apply N ops as N commits, then push once. On non-FF push, fetch
    /// origin, reset local main, and replay every op against the new
    /// HEAD; second push failure rolls local main back to the
    /// pre-batch HEAD and surfaces `Git("push failed: ...")` on every
    /// op that committed locally so the caller can mark them as
    /// cascaded. Per-op `Validation` errors don't advance HEAD — the
    /// next op layers on the previous successful commit.
    fn commit_each_then_push_blocking(
        repo_path: &Path,
        ops: Vec<BatchOp>,
        token: Option<&str>,
    ) -> (Vec<WriteResult>, AcceptedRefs) {
        if ops.is_empty() {
            return (Vec::new(), AcceptedRefs::new());
        }
        let repo = match git2::Repository::open_bare(repo_path) {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("open bare: {e}");
                return (
                    ops.iter()
                        .map(|_| Err(LibraryError::Git(msg.clone())))
                        .collect(),
                    AcceptedRefs::new(),
                );
            }
        };

        if ops.len() == 1 && ops[0].kind.is_ref_level() {
            let result = Self::apply_ref_level_op_blocking(&repo, token, &ops[0]);
            let mut accepted = AcceptedRefs::new();
            if let Ok(Some(oid)) = &result {
                let refname = Self::ref_name(ops[0].target_ref.as_deref());
                accepted.insert(refname, oid.clone());
            }
            return (vec![result], accepted);
        }

        let mut order: Vec<String> = Vec::new();
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, op) in ops.iter().enumerate() {
            let refname = Self::ref_name(op.target_ref.as_deref());
            groups
                .entry(refname.clone())
                .or_insert_with(|| {
                    order.push(refname.clone());
                    Vec::new()
                })
                .push(i);
        }

        Self::commit_groups_then_push_once_blocking(&repo, &order, &groups, &ops, token)
    }

    /// Commits every group's ops on top of its own ref, then pushes every
    /// touched ref in ONE `remote.push` call instead of one push per ref —
    /// a batch touching K refs used to do K round trips. A multi-refspec
    /// push isn't atomic (some refs can be accepted while others are
    /// rejected as non-fast-forward), so rejections are read per-ref from
    /// the `push_update_reference` callback: only the rejected refs are
    /// refetched, recommitted on the fresh tip and retried — accepted refs
    /// are done. `MAX_ATTEMPTS` and the pre-batch rollback on final
    /// failure match the single-ref behaviour this replaces.
    fn commit_groups_then_push_once_blocking(
        repo: &git2::Repository,
        order: &[String],
        groups: &HashMap<String, Vec<usize>>,
        ops: &[BatchOp],
        token: Option<&str>,
    ) -> (Vec<WriteResult>, AcceptedRefs) {
        const MAX_ATTEMPTS: u32 = 2;

        let mut results: Vec<Option<WriteResult>> = (0..ops.len()).map(|_| None).collect();
        let mut accepted: AcceptedRefs = AcceptedRefs::new();
        let mut initial_oid: HashMap<String, git2::Oid> = HashMap::new();
        let mut pending: Vec<String> = Vec::new();
        for refname in order {
            match Self::ref_oid(repo, refname) {
                Ok(oid) => {
                    initial_oid.insert(refname.clone(), oid);
                    pending.push(refname.clone());
                }
                Err(e) => {
                    // Isolated to this ref's own ops — a missing/foreign ref
                    // (e.g. a discarded draft batched with unrelated writes
                    // in the same 25ms window) must not fail the whole batch.
                    let msg = e.to_string();
                    for &i in &groups[refname] {
                        results[i] = Some(Err(LibraryError::Git(msg.clone())));
                    }
                }
            }
        }

        let mut attempt: u32 = 0;

        fn update_ref_for(refname: &str) -> &str {
            if refname == "refs/heads/main" {
                "HEAD"
            } else {
                refname
            }
        }

        while !pending.is_empty() {
            attempt += 1;

            let mut per_ref: HashMap<String, Vec<WriteResult>> = HashMap::new();
            let mut to_push: Vec<String> = Vec::new();
            let mut tip_after: HashMap<String, git2::Oid> = HashMap::new();
            for refname in &pending {
                let indices = &groups[refname];
                let start_oid = match Self::ref_oid(repo, refname) {
                    Ok(oid) => oid,
                    Err(e) => {
                        let msg = e.to_string();
                        per_ref.insert(
                            refname.clone(),
                            indices
                                .iter()
                                .map(|_| Err(LibraryError::Git(msg.clone())))
                                .collect(),
                        );
                        continue;
                    }
                };
                let mut current = start_oid;
                let mut per_op = Vec::with_capacity(indices.len());
                for &i in indices {
                    match Self::commit_one(repo, update_ref_for(refname), current, &ops[i]) {
                        Ok(Some(new_oid)) => {
                            per_op.push(Ok(Some(new_oid.to_string())));
                            current = new_oid;
                        }
                        Ok(None) => per_op.push(Ok(None)),
                        Err(e) => per_op.push(Err(e)),
                    }
                }
                if current != start_oid {
                    to_push.push(refname.clone());
                }
                tip_after.insert(refname.clone(), current);
                per_ref.insert(refname.clone(), per_op);
            }

            if to_push.is_empty() {
                for refname in &pending {
                    Self::finalize_group(&mut results, &groups[refname], per_ref.remove(refname));
                }
                break;
            }

            let outcomes = Self::push_refs(repo, token, &to_push).unwrap_or_else(|e| {
                let msg = e.to_string();
                to_push
                    .iter()
                    .map(|r| (r.clone(), Some(msg.clone())))
                    .collect()
            });

            let mut next_pending: Vec<String> = Vec::new();
            for refname in &pending {
                let indices = &groups[refname];
                let per_op = per_ref.remove(refname);
                if !to_push.contains(refname) {
                    Self::finalize_group(&mut results, indices, per_op);
                    continue;
                }
                match outcomes.get(refname) {
                    None | Some(None) => {
                        Self::finalize_group(&mut results, indices, per_op);
                        // `to_push` only contains refs that actually got a
                        // new commit (`current != start_oid`), so every
                        // success reaching here is a genuine advance.
                        accepted.insert(refname.clone(), tip_after[refname].to_string());
                    }
                    Some(Some(_)) if attempt < MAX_ATTEMPTS => next_pending.push(refname.clone()),
                    Some(Some(status)) => {
                        let _ = repo.reference(
                            refname,
                            initial_oid[refname],
                            true,
                            "rollback after push failure",
                        );
                        let msg = format!("push failed: {status}");
                        Self::finalize_group(
                            &mut results,
                            indices,
                            per_op.map(|per_op| {
                                per_op
                                    .into_iter()
                                    .map(|r| match r {
                                        Ok(_) => Err(LibraryError::Git(msg.clone())),
                                        Err(e) => Err(e),
                                    })
                                    .collect()
                            }),
                        );
                    }
                }
            }

            if next_pending.is_empty() {
                break;
            }
            tracing::info!(
                attempt,
                refs = ?next_pending,
                "commit_groups_then_push_once: push rejected, refetching and retrying"
            );
            if let Err(e) = Self::fetch_origin(repo, token) {
                let msg = e.to_string();
                for refname in &next_pending {
                    for &i in &groups[refname] {
                        results[i] = Some(Err(LibraryError::Git(msg.clone())));
                    }
                }
                break;
            }
            if next_pending.iter().any(|r| r == "refs/heads/main") {
                if let Err(e) = Self::reset_main_to_origin(repo) {
                    let msg = e.to_string();
                    for &i in &groups["refs/heads/main"] {
                        results[i] = Some(Err(LibraryError::Git(msg.clone())));
                    }
                    next_pending.retain(|r| r != "refs/heads/main");
                }
            }
            pending = next_pending;
        }

        let results = results
            .into_iter()
            .map(|r| r.expect("every op index assigned by its group"))
            .collect();
        (results, accepted)
    }

    /// Writes `per_op`'s results into `results` at `indices`, in order.
    /// `None` (a ref resolved earlier in this same round via a different
    /// code path — never happens today, kept for symmetry) leaves those
    /// slots untouched.
    fn finalize_group(
        results: &mut [Option<WriteResult>],
        indices: &[usize],
        per_op: Option<Vec<WriteResult>>,
    ) {
        let Some(per_op) = per_op else { return };
        for (&i, res) in indices.iter().zip(per_op) {
            results[i] = Some(res);
        }
    }

    /// Pushes every ref in `refnames` (as `{ref}:{ref}`, non-force) in one
    /// `remote.push` call, returning each ref's outcome from the
    /// `push_update_reference` callback: `None` on success, `Some(status)`
    /// on rejection. A ref absent from the map means the transport itself
    /// never got to negotiate it — callers treat that the same as absent
    /// with no explicit success, i.e. not confirmed pushed.
    fn push_refs(
        repo: &git2::Repository,
        token: Option<&str>,
        refnames: &[String],
    ) -> Result<HashMap<String, Option<String>>, LibraryError> {
        let mut remote = repo
            .find_remote("origin")
            .map_err(|e| LibraryError::Git(format!("find origin: {e}")))?;
        let outcomes = std::rc::Rc::new(std::cell::RefCell::new(HashMap::new()));
        let outcomes_cb = std::rc::Rc::clone(&outcomes);
        let mut cb = Self::remote_callbacks(token);
        cb.push_update_reference(move |refname, status| {
            outcomes_cb
                .borrow_mut()
                .insert(refname.to_string(), status.map(str::to_string));
            Ok(())
        });
        let mut po = git2::PushOptions::new();
        po.remote_callbacks(cb);
        let refspecs: Vec<String> = refnames.iter().map(|r| format!("{r}:{r}")).collect();
        remote
            .push(&refspecs, Some(&mut po))
            .map_err(|e| LibraryError::Git(format!("push: {e}")))?;
        drop(remote);
        Ok(std::rc::Rc::try_unwrap(outcomes)
            .map(std::cell::RefCell::into_inner)
            .unwrap_or_default())
    }

    fn ref_name(target_ref: Option<&str>) -> String {
        target_ref.unwrap_or("refs/heads/main").to_string()
    }

    fn ref_oid(repo: &git2::Repository, refname: &str) -> Result<git2::Oid, LibraryError> {
        if refname == "refs/heads/main" {
            repo.head()
                .and_then(|r| r.peel_to_commit())
                .map(|c| c.id())
                .map_err(|e| LibraryError::Git(format!("head: {e}")))
        } else {
            repo.find_reference(refname)
                .and_then(|r| r.peel_to_commit())
                .map(|c| c.id())
                .map_err(|e| LibraryError::Git(format!("resolve {refname}: {e}")))
        }
    }

    /// Runs a solo ref-level op (see [`BatchOpKind::is_ref_level`]) under
    /// the write lock. Each variant does its own fetch/push instead of
    /// going through [`Self::commit_groups_then_push_once_blocking`].
    fn apply_ref_level_op_blocking(
        repo: &git2::Repository,
        token: Option<&str>,
        op: &BatchOp,
    ) -> WriteResult {
        let refname = op
            .target_ref
            .as_deref()
            .expect("ref-level op always carries target_ref");
        match &op.kind {
            BatchOpKind::Rebase { onto, expected_tip } => Self::apply_rebase_blocking(
                repo,
                token,
                refname,
                onto,
                expected_tip,
                &op.commit_message,
                &op.attribution,
            ),
            BatchOpKind::DeleteRef { push } => {
                Self::apply_delete_ref_blocking(repo, token, refname, *push)
            }
            BatchOpKind::CreateRef { oid, push } => {
                Self::apply_create_ref_blocking(repo, token, refname, oid, *push)
            }
            _ => unreachable!("apply_ref_level_op_blocking called with a non-ref-level op"),
        }
    }

    /// Fetches origin, refuses if `refname`'s tip differs from
    /// `expected_tip`, then squash-rebases it onto `onto` and
    /// force-pushes. The fetch heals a replica whose local ref is
    /// merely behind a peer's already-acked push — after it, `refname`
    /// resolves to `expected_tip` and the rebase proceeds against
    /// origin's real tip rather than the stale local one. A genuine
    /// mismatch (origin and `expected_tip` disagree) means a peer wrote
    /// a commit this caller doesn't know about yet: surfaced as
    /// [`LibraryError::RefChanged`] rather than retried, since there is
    /// nothing here for a retry to fix.
    fn apply_rebase_blocking(
        repo: &git2::Repository,
        token: Option<&str>,
        refname: &str,
        onto: &str,
        expected_tip: &str,
        message: &str,
        attribution: &CommitAttribution,
    ) -> WriteResult {
        Self::fetch_origin(repo, token)?;
        let actual_tip = Self::ref_oid(repo, refname)?;
        if actual_tip.to_string() != expected_tip {
            return Err(LibraryError::RefChanged {
                refname: refname.to_string(),
                expected: expected_tip.to_string(),
                actual: actual_tip.to_string(),
            });
        }
        let onto_oid =
            git2::Oid::from_str(onto).map_err(|e| LibraryError::Git(format!("parse onto: {e}")))?;
        let base = repo
            .merge_base(actual_tip, onto_oid)
            .map_err(|e| LibraryError::Git(format!("rebase merge_base: {e}")))?;
        let tree_oid =
            match Self::merge_trees_blocking(repo, &base.to_string(), expected_tip, onto)? {
                Ok(oid) => oid,
                Err(paths) => return Err(LibraryError::MergeConflicts { paths }),
            };
        let onto_commit = repo
            .find_commit(onto_oid)
            .map_err(|e| LibraryError::Git(format!("find onto commit: {e}")))?;
        let tree_oid = git2::Oid::from_str(&tree_oid)
            .map_err(|e| LibraryError::Git(format!("parse tree oid: {e}")))?;
        let tree = repo
            .find_tree(tree_oid)
            .map_err(|e| LibraryError::Git(format!("find tree: {e}")))?;
        let author = git2::Signature::now(&attribution.author_name, &attribution.author_email)
            .map_err(|e| LibraryError::Git(format!("author signature: {e}")))?;
        let committer =
            git2::Signature::now(&attribution.committer_name, &attribution.committer_email)
                .map_err(|e| LibraryError::Git(format!("committer signature: {e}")))?;
        let mut full_message = message.to_string();
        full_message.push_str(&attribution.render_message_suffix());
        // `update_ref: Some(refname)` would make libgit2 require the new
        // commit's first parent to equal refname's CURRENT target — the
        // fast-forward rule for a normal advance. A rebase deliberately
        // replaces history under the ref, so the local ref is force-set by
        // hand, matching the force-push below.
        let new_oid = repo
            .commit(
                None,
                &author,
                &committer,
                &full_message,
                &tree,
                &[&onto_commit],
            )
            .map_err(|e| LibraryError::Git(format!("commit: {e}")))?;
        repo.reference(refname, new_oid, true, "rebase")
            .map_err(|e| LibraryError::Git(format!("update ref after rebase: {e}")))?;
        Self::push_ref_force(repo, token, refname)?;
        Ok(Some(new_oid.to_string()))
    }

    fn apply_delete_ref_blocking(
        repo: &git2::Repository,
        token: Option<&str>,
        refname: &str,
        push: bool,
    ) -> WriteResult {
        if let Ok(mut r) = repo.find_reference(refname) {
            r.delete()
                .map_err(|e| LibraryError::Git(format!("delete ref: {e}")))?;
        }
        if push {
            Self::push_delete_ref(repo, token, refname)?;
        }
        Ok(None)
    }

    /// Creates `refname` at `oid` and, if `push`, pushes it — surviving
    /// a fetch that prunes it before this push lands (step 5 of the
    /// hardening handoff: every draft's ref is pushed the moment it's
    /// created). If origin already has `refname` the push is rejected
    /// as non-fast-forward; a fetch afterwards should then resolve it
    /// locally, and that's treated as success rather than failure.
    fn apply_create_ref_blocking(
        repo: &git2::Repository,
        token: Option<&str>,
        refname: &str,
        oid: &str,
        push: bool,
    ) -> WriteResult {
        let target_oid =
            git2::Oid::from_str(oid).map_err(|e| LibraryError::Git(format!("parse oid: {e}")))?;
        repo.find_commit(target_oid)
            .map_err(|e| LibraryError::Git(format!("find commit: {e}")))?;
        if repo.find_reference(refname).is_err() {
            repo.reference(refname, target_oid, false, "create changeset ref")
                .map_err(|e| LibraryError::Git(format!("create ref: {e}")))?;
        }
        if push {
            if let Err(e) = Self::push_ref(repo, token, refname) {
                tracing::info!(
                    error = %e, %refname,
                    "create_ref: push failed; fetching to check whether origin already has it"
                );
                Self::fetch_origin(repo, token)?;
                if repo.find_reference(refname).is_err() {
                    return Err(LibraryError::Git(format!(
                        "create_ref: push failed and ref still absent after fetch: {e}"
                    )));
                }
            }
        }
        Ok(None)
    }

    /// `Ok(Some(oid))` = real commit; `Ok(None)` = tree unchanged;
    /// `Err(_)` = per-op validation or git failure (skip, don't advance).
    fn commit_one(
        repo: &git2::Repository,
        update_ref: &str,
        parent_oid: git2::Oid,
        op: &BatchOp,
    ) -> Result<Option<git2::Oid>, LibraryError> {
        let parent_commit = repo
            .find_commit(parent_oid)
            .map_err(|e| LibraryError::Git(format!("find parent commit: {e}")))?;
        let parent_tree = parent_commit
            .tree()
            .map_err(|e| LibraryError::Git(format!("parent tree: {e}")))?;

        let mut second_parent: Option<git2::Commit> = None;

        let new_tree_oid = match &op.kind {
            BatchOpKind::Write { path, content } => {
                Self::apply_edit(repo, &parent_tree, path, Some(content.clone()))?
            }
            BatchOpKind::Delete { path } => match Self::blob_in_tree(repo, &parent_tree, path)? {
                Some(_) => Self::apply_edit(repo, &parent_tree, path, None)?,
                None => parent_tree.id(),
            },
            BatchOpKind::Rmw { path, update } => {
                let current = Self::blob_in_tree(repo, &parent_tree, path)?;
                let new_content = update(current.as_deref())?;
                Self::apply_edit(repo, &parent_tree, path, new_content)?
            }
            BatchOpKind::Move { from, to } => {
                if from == to {
                    return Err(LibraryError::Validation(format!(
                        "move: src and dest are the same: {from}"
                    )));
                }
                let from_content =
                    Self::blob_in_tree(repo, &parent_tree, from)?.ok_or_else(|| {
                        LibraryError::Validation(format!("move: src does not exist: {from}"))
                    })?;
                if Self::blob_in_tree(repo, &parent_tree, to)?.is_some() {
                    return Err(LibraryError::Validation(format!(
                        "move: dest already exists: {to}"
                    )));
                }
                let intermediate_oid = Self::apply_edit(repo, &parent_tree, from, None)?;
                let intermediate_tree = repo
                    .find_tree(intermediate_oid)
                    .map_err(|e| LibraryError::Git(format!("find intermediate: {e}")))?;
                Self::apply_edit(repo, &intermediate_tree, to, Some(from_content))?
            }
            BatchOpKind::WriteWithRename {
                from_path,
                to_path,
                content,
            } => {
                let intermediate_oid = if from_path == to_path {
                    parent_tree.id()
                } else {
                    Self::apply_edit(repo, &parent_tree, from_path, None)?
                };
                let intermediate_tree = repo
                    .find_tree(intermediate_oid)
                    .map_err(|e| LibraryError::Git(format!("find intermediate: {e}")))?;
                Self::apply_edit(repo, &intermediate_tree, to_path, Some(content.clone()))?
            }
            BatchOpKind::DeleteDir { path } => {
                let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
                if segments.is_empty() {
                    return Err(LibraryError::Git("empty dir_path".into()));
                }
                Self::remove_dir_recursive(repo, Some(&parent_tree), &segments)?
            }
            BatchOpKind::MultiFile { changes } => {
                let mut current_oid = parent_tree.id();
                for (path, content) in changes {
                    let current_tree = repo
                        .find_tree(current_oid)
                        .map_err(|e| LibraryError::Git(format!("find tree: {e}")))?;
                    current_oid = Self::apply_edit(repo, &current_tree, path, content.clone())?;
                }
                current_oid
            }
            BatchOpKind::MergeCommit {
                base_oid,
                second_parent: sp,
            } => {
                let sp_oid = git2::Oid::from_str(sp)
                    .map_err(|e| LibraryError::Git(format!("parse second parent: {e}")))?;
                let sp_commit = repo
                    .find_commit(sp_oid)
                    .map_err(|e| LibraryError::Git(format!("find second parent: {e}")))?;
                second_parent = Some(sp_commit);
                match Self::merge_trees_blocking(repo, base_oid, sp, &parent_oid.to_string())? {
                    Ok(tree_oid) => git2::Oid::from_str(&tree_oid)
                        .map_err(|e| LibraryError::Git(format!("parse tree oid: {e}")))?,
                    Err(paths) => return Err(LibraryError::MergeConflicts { paths }),
                }
            }
            BatchOpKind::Rebase { .. }
            | BatchOpKind::DeleteRef { .. }
            | BatchOpKind::CreateRef { .. } => {
                return Err(LibraryError::Git(
                    "ref-level batch op routed through commit_one".into(),
                ))
            }
        };

        if second_parent.is_none() && new_tree_oid == parent_tree.id() {
            return Ok(None);
        }

        let new_tree = repo
            .find_tree(new_tree_oid)
            .map_err(|e| LibraryError::Git(format!("find tree: {e}")))?;
        let author =
            git2::Signature::now(&op.attribution.author_name, &op.attribution.author_email)
                .map_err(|e| LibraryError::Git(format!("author signature: {e}")))?;
        let committer = git2::Signature::now(
            &op.attribution.committer_name,
            &op.attribution.committer_email,
        )
        .map_err(|e| LibraryError::Git(format!("committer signature: {e}")))?;
        let mut message = op.commit_message.clone();
        message.push_str(&op.attribution.render_message_suffix());
        let parents: Vec<&git2::Commit> = match &second_parent {
            Some(sp) => vec![&parent_commit, sp],
            None => vec![&parent_commit],
        };
        let commit_oid = repo
            .commit(
                Some(update_ref),
                &author,
                &committer,
                &message,
                &new_tree,
                &parents,
            )
            .map_err(|e| LibraryError::Git(format!("commit: {e}")))?;
        Ok(Some(commit_oid))
    }

    fn remove_dir_recursive(
        repo: &git2::Repository,
        dir_tree: Option<&git2::Tree>,
        segments: &[&str],
    ) -> Result<git2::Oid, LibraryError> {
        let mut tb = repo
            .treebuilder(dir_tree)
            .map_err(|e| LibraryError::Git(format!("treebuilder: {e}")))?;

        let head = segments[0];
        if segments.len() == 1 {
            if dir_tree.and_then(|t| t.get_name(head)).is_some() {
                tb.remove(head)
                    .map_err(|e| LibraryError::Git(format!("remove dir: {e}")))?;
            }
        } else {
            let sub = dir_tree
                .and_then(|t| t.get_name(head))
                .filter(|e| e.kind() == Some(git2::ObjectType::Tree))
                .and_then(|e| repo.find_tree(e.id()).ok());
            let Some(sub_tree) = sub else {
                return Ok(dir_tree.map(|t| t.id()).unwrap_or_else(git2::Oid::zero));
            };
            let new_sub_oid = Self::remove_dir_recursive(repo, Some(&sub_tree), &segments[1..])?;
            let new_sub = repo
                .find_tree(new_sub_oid)
                .map_err(|e| LibraryError::Git(format!("find sub: {e}")))?;
            const MODE_TREE: i32 = 0o040000;
            if new_sub.iter().count() == 0 {
                tb.remove(head)
                    .map_err(|e| LibraryError::Git(format!("remove dir: {e}")))?;
            } else {
                tb.insert(head, new_sub_oid, MODE_TREE)
                    .map_err(|e| LibraryError::Git(format!("insert dir: {e}")))?;
            }
        }

        tb.write()
            .map_err(|e| LibraryError::Git(format!("tree write: {e}")))
    }

    fn blob_in_tree(
        repo: &git2::Repository,
        tree: &git2::Tree,
        path: &str,
    ) -> Result<Option<Vec<u8>>, LibraryError> {
        match tree.get_path(Path::new(path)) {
            Ok(entry) => {
                if entry.kind() != Some(git2::ObjectType::Blob) {
                    return Err(LibraryError::Validation(format!(
                        "path is a directory; create a file inside it: {path}"
                    )));
                }
                let blob = repo
                    .find_blob(entry.id())
                    .map_err(|e| LibraryError::Git(format!("find blob: {e}")))?;
                Ok(Some(blob.content().to_vec()))
            }
            Err(_) => Ok(None),
        }
    }

    fn apply_edit(
        repo: &git2::Repository,
        tree: &git2::Tree,
        path: &str,
        content: Option<Vec<u8>>,
    ) -> Result<git2::Oid, LibraryError> {
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segments.is_empty() {
            return Err(LibraryError::Git(format!("invalid empty path: {path}")));
        }
        Self::apply_edit_recursive(repo, Some(tree), &segments, content)
    }

    fn apply_edit_recursive(
        repo: &git2::Repository,
        dir_tree: Option<&git2::Tree>,
        segments: &[&str],
        content: Option<Vec<u8>>,
    ) -> Result<git2::Oid, LibraryError> {
        const MODE_BLOB: i32 = 0o100644;
        const MODE_TREE: i32 = 0o040000;

        let mut tb = repo
            .treebuilder(dir_tree)
            .map_err(|e| LibraryError::Git(format!("treebuilder: {e}")))?;

        if segments.len() == 1 {
            let name = segments[0];
            match content {
                Some(bytes) => {
                    if let Some(existing) = dir_tree.and_then(|t| t.get_name(name)) {
                        if existing.kind() == Some(git2::ObjectType::Tree) {
                            return Err(LibraryError::Validation(format!(
                                "path is a directory; create a file inside it: {name}"
                            )));
                        }
                    }
                    let blob = repo
                        .blob(&bytes)
                        .map_err(|e| LibraryError::Git(format!("blob: {e}")))?;
                    tb.insert(name, blob, MODE_BLOB)
                        .map_err(|e| LibraryError::Git(format!("insert blob: {e}")))?;
                }
                None => {
                    if dir_tree.and_then(|t| t.get_name(name)).is_some() {
                        tb.remove(name)
                            .map_err(|e| LibraryError::Git(format!("remove blob: {e}")))?;
                    }
                }
            }
        } else {
            let head = segments[0];
            let rest = &segments[1..];

            let sub_tree = dir_tree
                .and_then(|t| t.get_name(head))
                .filter(|e| e.kind() == Some(git2::ObjectType::Tree))
                .and_then(|e| repo.find_tree(e.id()).ok());

            let new_sub_oid = Self::apply_edit_recursive(repo, sub_tree.as_ref(), rest, content)?;
            let new_sub = repo
                .find_tree(new_sub_oid)
                .map_err(|e| LibraryError::Git(format!("find sub: {e}")))?;

            if new_sub.iter().count() == 0 {
                if dir_tree.and_then(|t| t.get_name(head)).is_some() {
                    tb.remove(head)
                        .map_err(|e| LibraryError::Git(format!("remove dir: {e}")))?;
                }
            } else {
                tb.insert(head, new_sub_oid, MODE_TREE)
                    .map_err(|e| LibraryError::Git(format!("insert dir: {e}")))?;
            }
        }

        tb.write()
            .map_err(|e| LibraryError::Git(format!("tree write: {e}")))
    }

    fn push_ref(
        repo: &git2::Repository,
        token: Option<&str>,
        refname: &str,
    ) -> Result<(), LibraryError> {
        let mut remote = repo
            .find_remote("origin")
            .map_err(|e| LibraryError::Git(format!("find origin: {e}")))?;
        let mut po = git2::PushOptions::new();
        po.remote_callbacks(Self::remote_callbacks(token));
        let spec = format!("{refname}:{refname}");
        remote
            .push(&[spec], Some(&mut po))
            .map_err(|e| LibraryError::Git(format!("push: {e}")))
    }

    fn push_ref_force(
        repo: &git2::Repository,
        token: Option<&str>,
        refname: &str,
    ) -> Result<(), LibraryError> {
        let mut remote = repo
            .find_remote("origin")
            .map_err(|e| LibraryError::Git(format!("find origin: {e}")))?;
        let mut po = git2::PushOptions::new();
        po.remote_callbacks(Self::remote_callbacks(token));
        let spec = format!("+{refname}:{refname}");
        remote
            .push(&[spec], Some(&mut po))
            .map_err(|e| LibraryError::Git(format!("push: {e}")))
    }

    fn push_delete_ref(
        repo: &git2::Repository,
        token: Option<&str>,
        refname: &str,
    ) -> Result<(), LibraryError> {
        let mut remote = repo
            .find_remote("origin")
            .map_err(|e| LibraryError::Git(format!("find origin: {e}")))?;
        let mut po = git2::PushOptions::new();
        po.remote_callbacks(Self::remote_callbacks(token));
        let spec = format!(":{refname}");
        remote
            .push(&[spec], Some(&mut po))
            .map_err(|e| LibraryError::Git(format!("push delete: {e}")))
    }

    fn reset_main_to_origin(repo: &git2::Repository) -> Result<(), LibraryError> {
        let origin_main = repo
            .find_reference("refs/remotes/origin/main")
            .map_err(|e| LibraryError::Git(format!("find origin/main: {e}")))?;
        let oid = origin_main
            .target()
            .ok_or_else(|| LibraryError::Git("origin/main has no target".into()))?;
        repo.reference("refs/heads/main", oid, true, "reset to origin/main")
            .map_err(|e| LibraryError::Git(format!("update refs/heads/main: {e}")))?;
        Ok(())
    }

    async fn fresh_token(provider: Option<&Arc<GitHubAppTokenProvider>>) -> Option<String> {
        let provider = provider?;
        match provider.generate_token().await {
            Ok(t) => Some(t.token),
            Err(e) => {
                tracing::warn!(error = %e, "failed to generate GitHub App token for git engine");
                None
            }
        }
    }

    fn open_or_clone(
        url: &str,
        path: &Path,
        token: Option<&str>,
    ) -> Result<git2::Repository, LibraryError> {
        if let Ok(repo) = git2::Repository::open_bare(path) {
            Self::fetch_origin(&repo, token)?;
            Self::reset_main_to_origin(&repo)?;
            return Ok(repo);
        }

        if let Some(parent) = path.parent() {
            if !parent.exists() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| LibraryError::Io(format!("create_dir_all: {e}")))?;
            }
        }
        if path.exists() {
            std::fs::remove_dir_all(path)
                .map_err(|e| LibraryError::Io(format!("remove stale dir: {e}")))?;
        }

        let mut fo = git2::FetchOptions::new();
        fo.remote_callbacks(Self::remote_callbacks(token));

        git2::build::RepoBuilder::new()
            .bare(true)
            .fetch_options(fo)
            .clone(url, path)
            .map_err(|e| LibraryError::Git(format!("clone bare: {e}")))
    }

    fn fetch_origin(repo: &git2::Repository, token: Option<&str>) -> Result<(), LibraryError> {
        let mut remote = repo
            .find_remote("origin")
            .map_err(|e| LibraryError::Git(format!("find origin: {e}")))?;

        let mut fo = git2::FetchOptions::new();
        fo.remote_callbacks(Self::remote_callbacks(token));
        fo.prune(git2::FetchPrune::On);

        // Mirror refspec — write directly to local heads so HEAD advances
        // with origin (the default bare-clone refspec only updates the
        // remote-tracking refs).
        remote
            .fetch(&["+refs/heads/*:refs/heads/*"], Some(&mut fo), None)
            .map_err(|e| LibraryError::Git(format!("fetch: {e}")))
    }

    fn remote_callbacks(token: Option<&str>) -> git2::RemoteCallbacks<'static> {
        let mut cb = git2::RemoteCallbacks::new();
        let token = token.map(str::to_string);
        // Auth strategy:
        // - HTTPS with a token (GitHub App in prod): send as basic auth.
        // - SSH (gitconfig insteadOf rewrites https→ssh in dev): try
        //   ssh-agent first, then fall back to common `~/.ssh/id_*`
        //   files. The agent is often empty on macOS even when SSH
        //   itself works (lazy-loaded from Keychain), so the file
        //   fallback is what makes "it just works" for dev without
        //   requiring `ssh-add` first.
        // libgit2 calls credentials() repeatedly until one succeeds or
        // we return Err; we step through the strategies in order and
        // bail when exhausted.
        let mut ssh_attempt: usize = 0;
        let mut tried_userpass = false;
        cb.credentials(move |_url, username_from_url, allowed| {
            if allowed.contains(git2::CredentialType::USERNAME) {
                return git2::Cred::username(username_from_url.unwrap_or("git"));
            }
            if allowed.contains(git2::CredentialType::SSH_KEY) {
                let username = username_from_url.unwrap_or("git");
                if ssh_attempt == 0 {
                    ssh_attempt = 1;
                    return git2::Cred::ssh_key_from_agent(username);
                }
                // Agent failed (no keys, or no matching key). Walk the
                // common `~/.ssh/id_*` paths and return the first one
                // that exists. Skipping happens inline so libgit2 only
                // sees credentials it can actually try.
                let home = dirs::home_dir()
                    .ok_or_else(|| git2::Error::from_str("could not determine home directory"))?;
                let candidates = ["id_ed25519", "id_ecdsa", "id_rsa"];
                while let Some(name) = candidates.get(ssh_attempt - 1) {
                    ssh_attempt += 1;
                    let key = home.join(".ssh").join(name);
                    if key.exists() {
                        return git2::Cred::ssh_key(username, None, &key, None);
                    }
                }
                return Err(git2::Error::from_str(
                    "ssh authentication failed (agent empty and no usable ~/.ssh/id_* keys; \
                     run `ssh-add <your-key>` or configure a GitHub App)",
                ));
            }
            if allowed.contains(git2::CredentialType::USER_PASS_PLAINTEXT) {
                if tried_userpass {
                    return Err(git2::Error::from_str(
                        "userpass authentication failed (token rejected)",
                    ));
                }
                tried_userpass = true;
                if let Some(t) = token.as_deref() {
                    return git2::Cred::userpass_plaintext("x-access-token", t);
                }
            }
            git2::Cred::default()
        });
        cb
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "drua-git-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn commit_file(
        repo: &git2::Repository,
        parent: Option<git2::Oid>,
        path: &str,
        content: &[u8],
        committer_email: &str,
        message: &str,
    ) -> git2::Oid {
        let base = parent.map(|p| repo.find_commit(p).unwrap().tree().unwrap());
        let mut tb = repo.treebuilder(base.as_ref()).unwrap();
        let blob = repo.blob(content).unwrap();
        tb.insert(path, blob, 0o100644).unwrap();
        let tree = repo.find_tree(tb.write().unwrap()).unwrap();
        let sig = git2::Signature::now("tester", committer_email).unwrap();
        let parents: Vec<git2::Commit> = parent
            .into_iter()
            .map(|p| repo.find_commit(p).unwrap())
            .collect();
        let parent_refs: Vec<&git2::Commit> = parents.iter().collect();
        repo.commit(None, &sig, &sig, message, &tree, &parent_refs)
            .unwrap()
    }

    fn projection_msg() -> String {
        format!(
            "msg\n\n{}: true",
            crate::attribution::PROJECTION_TRAILER_KEY
        )
    }

    const LIB_BOT: &str = crate::attribution::LIBRARY_BOT_EMAIL;

    #[test]
    fn external_deltas_skips_projections_keeps_authoring() {
        let dir = unique_dir("echo");
        let repo = git2::Repository::init_bare(&dir).unwrap();

        let c0 = commit_file(&repo, None, "a.yml", b"v0", "human@example.com", "init");
        // drua forward-sync projection (committer drua + trailer) → dropped.
        let c1 = commit_file(&repo, Some(c0), "a.yml", b"v1", LIB_BOT, &projection_msg());
        // drua authoring write (e.g. `spaces edit`, committer drua, NO trailer)
        // → kept, so space-authored docs still import.
        let c2 = commit_file(&repo, Some(c1), "note.md", b"hi", LIB_BOT, "spaces: edit");

        let deltas =
            GitEngine::external_deltas(&repo, Some(&c0.to_string()), &c2.to_string()).unwrap();

        let paths: std::collections::BTreeSet<&str> =
            deltas.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(
            paths,
            ["note.md"].into_iter().collect(),
            "projection dropped, authoring kept"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_deltas_ignores_forged_projection_trailer() {
        let dir = unique_dir("forge");
        let repo = git2::Repository::init_bare(&dir).unwrap();
        let c0 = commit_file(&repo, None, "a.yml", b"v0", "human@example.com", "init");
        // Non-drua committer carrying the trailer must NOT be suppressed.
        let c1 = commit_file(
            &repo,
            Some(c0),
            "b.yml",
            b"b",
            "attacker@example.com",
            &projection_msg(),
        );

        let deltas =
            GitEngine::external_deltas(&repo, Some(&c0.to_string()), &c1.to_string()).unwrap();

        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].path, "b.yml");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_deltas_snapshots_without_checkpoint() {
        let dir = unique_dir("snapshot");
        let repo = git2::Repository::init_bare(&dir).unwrap();
        // Even a projection commit is desired state on initial snapshot.
        let c0 = commit_file(&repo, None, "a.yml", b"v0", LIB_BOT, &projection_msg());

        let deltas = GitEngine::external_deltas(&repo, None, &c0.to_string()).unwrap();

        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].path, "a.yml");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_deltas_force_push_bounds_by_merge_base_and_filters_projections() {
        let dir = unique_dir("forcepush");
        let repo = git2::Repository::init_bare(&dir).unwrap();
        let c0 = commit_file(&repo, None, "a.yml", b"v0", "human@example.com", "init");
        // New `main` since divergence: a drua projection then an external edit.
        let c1 = commit_file(
            &repo,
            Some(c0),
            "proj.yml",
            b"p",
            LIB_BOT,
            &projection_msg(),
        );
        let to = commit_file(
            &repo,
            Some(c1),
            "ext.yml",
            b"e",
            "human@example.com",
            "edit",
        );
        // Stale checkpoint on an abandoned branch — not an ancestor of `to`.
        let stale_from = commit_file(&repo, Some(c0), "gone.yml", b"g", "human@example.com", "y");

        let deltas =
            GitEngine::external_deltas(&repo, Some(&stale_from.to_string()), &to.to_string())
                .unwrap();

        // Walk is bounded by the merge-base (c0), so only the new-main commits
        // are considered; the projection is still filtered and the abandoned
        // branch's file is not replayed.
        let paths: std::collections::BTreeSet<&str> =
            deltas.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, ["ext.yml"].into_iter().collect());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleted_delta_carries_removed_blob() {
        let dir = unique_dir("del");
        let repo = git2::Repository::init_bare(&dir).unwrap();
        let c0 = commit_file(
            &repo,
            None,
            "a.yml",
            b"removed-bytes",
            "human@example.com",
            "init",
        );
        // c1 removes a.yml (external human commit → empty tree).
        let c1 = {
            let tb = repo.treebuilder(None).unwrap();
            let tree = repo.find_tree(tb.write().unwrap()).unwrap();
            let sig = git2::Signature::now("tester", "human@example.com").unwrap();
            let parent = repo.find_commit(c0).unwrap();
            repo.commit(None, &sig, &sig, "rm", &tree, &[&parent])
                .unwrap()
        };

        let deltas =
            GitEngine::external_deltas(&repo, Some(&c0.to_string()), &c1.to_string()).unwrap();

        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].path, "a.yml");
        assert!(matches!(deltas[0].kind, DeltaKind::Deleted));
        // The removed blob is carried so the importer can do an id-aware delete.
        assert_eq!(deltas[0].content, b"removed-bytes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_deltas_fails_on_missing_checkpoint() {
        let dir = unique_dir("missing");
        let repo = git2::Repository::init_bare(&dir).unwrap();
        let c0 = commit_file(&repo, None, "a.yml", b"v0", "human@example.com", "init");
        // Checkpoint OID that doesn't exist in the repo (GC'd / force-pushed
        // away). Must error so the tick keeps the checkpoint instead of
        // silently resyncing from an empty tree and dropping deletions.
        let missing = "1111111111111111111111111111111111111111";
        let res = GitEngine::external_deltas(&repo, Some(missing), &c0.to_string());
        assert!(res.is_err(), "missing checkpoint must fail the tick");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bare repo with `spaces/s/README.md` + `spaces/s/research/a.md`,
    /// committed on HEAD so the `*_at_head` readers can see it.
    fn repo_with_space_tree(tag: &str) -> (PathBuf, git2::Repository) {
        let dir = unique_dir(tag);
        let repo = git2::Repository::init_bare(&dir).unwrap();
        let mut idx = repo.index().unwrap();
        for (path, content) in [
            ("spaces/s/README.md", &b"# s\nobix here\n"[..]),
            ("spaces/s/research/a.md", &b"deeper obix\n"[..]),
        ] {
            let oid = repo.blob(content).unwrap();
            let mut entry = index_entry(path);
            entry.id = oid;
            entry.file_size = content.len() as u32;
            idx.add(&entry).unwrap();
        }
        let tree = repo.find_tree(idx.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("tester", "tester@example.com").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        drop(tree);
        (dir, repo)
    }

    fn index_entry(path: &str) -> git2::IndexEntry {
        git2::IndexEntry {
            ctime: git2::IndexTime::new(0, 0),
            mtime: git2::IndexTime::new(0, 0),
            dev: 0,
            ino: 0,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            file_size: 0,
            id: git2::Oid::zero(),
            flags: 0,
            flags_extended: 0,
            path: path.as_bytes().to_vec(),
        }
    }

    #[test]
    fn walk_blobs_at_dir_walks_recursively() {
        let (dir, repo) = repo_with_space_tree("walk-dir");
        let blobs = GitEngine::blobs_at_head(&repo, "spaces/s")
            .unwrap()
            .unwrap();
        let paths: std::collections::BTreeSet<&str> =
            blobs.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            ["spaces/s/README.md", "spaces/s/research/a.md"]
                .into_iter()
                .collect()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn walk_blobs_at_file_yields_that_file() {
        let (dir, repo) = repo_with_space_tree("walk-file");
        let blobs = GitEngine::blobs_at_head(&repo, "spaces/s/README.md")
            .unwrap()
            .unwrap();
        assert_eq!(blobs.len(), 1, "a file path scopes the walk to that file");
        assert_eq!(blobs[0].0, "spaces/s/README.md");
        assert_eq!(blobs[0].1, b"# s\nobix here\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn walk_blobs_at_missing_path_is_none() {
        let (dir, repo) = repo_with_space_tree("walk-missing");
        // `None`, not an empty Vec: callers surface it as an error instead
        // of a silent "no matches".
        assert!(GitEngine::blobs_at_head(&repo, "spaces/s/nope.md")
            .unwrap()
            .is_none());
        assert!(GitEngine::blobs_at_head(&repo, "spaces/other")
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn walk_blobs_at_unborn_head_is_none() {
        let dir = unique_dir("walk-unborn");
        let repo = git2::Repository::init_bare(&dir).unwrap();
        assert!(GitEngine::blobs_at_head(&repo, "").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn t(secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(secs, 0).unwrap()
    }

    #[test]
    fn fold_touch_touch_keeps_first_created() {
        let mut map = PathDatesMap::new();
        fold_path_dates(
            &mut map,
            t(100),
            vec![PathEvent::Touched {
                path: "a.md".into(),
            }],
        );
        fold_path_dates(
            &mut map,
            t(200),
            vec![PathEvent::Touched {
                path: "a.md".into(),
            }],
        );
        let dates = map["a.md"];
        assert_eq!(dates.created, t(100));
        assert_eq!(dates.modified, t(200));
    }

    #[test]
    fn fold_rename_preserves_created_moves_modified() {
        let mut map = PathDatesMap::new();
        fold_path_dates(
            &mut map,
            t(100),
            vec![PathEvent::Touched {
                path: "old.md".into(),
            }],
        );
        fold_path_dates(
            &mut map,
            t(300),
            vec![PathEvent::Renamed {
                from: "old.md".into(),
                to: "new.md".into(),
            }],
        );
        assert!(!map.contains_key("old.md"));
        let dates = map["new.md"];
        assert_eq!(dates.created, t(100));
        assert_eq!(dates.modified, t(300));
    }

    #[test]
    fn fold_delete_then_readd_restarts_created() {
        let mut map = PathDatesMap::new();
        fold_path_dates(
            &mut map,
            t(100),
            vec![PathEvent::Touched {
                path: "a.md".into(),
            }],
        );
        fold_path_dates(
            &mut map,
            t(200),
            vec![PathEvent::Deleted {
                path: "a.md".into(),
            }],
        );
        assert!(!map.contains_key("a.md"));
        fold_path_dates(
            &mut map,
            t(300),
            vec![PathEvent::Touched {
                path: "a.md".into(),
            }],
        );
        let dates = map["a.md"];
        assert_eq!(dates.created, t(300));
        assert_eq!(dates.modified, t(300));
    }

    #[test]
    fn fold_rename_of_unseen_source_uses_commit_time() {
        let mut map = PathDatesMap::new();
        fold_path_dates(
            &mut map,
            t(400),
            vec![PathEvent::Renamed {
                from: "ghost.md".into(),
                to: "new.md".into(),
            }],
        );
        let dates = map["new.md"];
        assert_eq!(dates.created, t(400));
        assert_eq!(dates.modified, t(400));
    }

    #[test]
    fn normalize_prefix_adds_trailing_slash() {
        assert_eq!(normalize_prefix("spaces/s"), "spaces/s/");
        assert_eq!(normalize_prefix("spaces/s/"), "spaces/s/");
        assert_eq!(normalize_prefix(""), "");
    }

    #[test]
    fn strip_removes_normalized_prefix() {
        assert_eq!(strip("spaces/s/", "spaces/s/a.md"), "a.md");
        assert_eq!(
            strip("spaces/s/", "spaces/s/research/a.md"),
            "research/a.md"
        );
        // Defensive fallback when the path doesn't carry the prefix.
        assert_eq!(strip("spaces/s/", "elsewhere/a.md"), "elsewhere/a.md");
    }

    /// Rename tracking itself is exercised end-to-end by the
    /// `move_keeps_created` integration test (`space_path_dates.rs`),
    /// against the production `Spaces::move_file` commit shape. This
    /// covers the plainer diff/revwalk mechanics: `created` pins to
    /// the first commit that touches a path, `modified` follows the
    /// last.
    #[test]
    fn path_dates_blocking_pins_created_follows_modified() {
        let dir = unique_dir("pd-happy");
        let repo = git2::Repository::init_bare(&dir).unwrap();
        let cache: std::sync::Mutex<HashMap<String, CachedPathDates>> =
            std::sync::Mutex::new(HashMap::new());

        // `commit_file`'s treebuilder only supports single-level names,
        // so this exercises the fold/revwalk mechanics at the repo
        // root (prefix ""); `normalize_prefix`/`strip` above cover the
        // `spaces/<slug>/` scoping in isolation, and the DB-backed
        // `space_path_dates.rs` integration tests exercise the real
        // `spaces/<slug>/...` layout end to end.
        let c0 = commit_file(&repo, None, "a.md", b"v0", "human@example.com", "add a.md");
        let c1 = commit_file(
            &repo,
            Some(c0),
            "a.md",
            b"v1",
            "human@example.com",
            "edit a.md",
        );
        repo.set_head_detached(c1).unwrap();

        let dates = GitEngine::path_dates_blocking(&repo, "", &cache)
            .unwrap()
            .unwrap();
        let a = dates["a.md"];
        assert_eq!(a.created, a_time(&repo, c0));
        assert_eq!(a.modified, a_time(&repo, c1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Simulates the hidden-commit caveat (§2.2 of the handoff): a
    /// cached entry whose HEAD is no longer an ancestor of the current
    /// HEAD — e.g. a force-push, or `main` reset sideways — must be
    /// discarded rather than folded onto, which would silently
    /// attribute dates to a disconnected base.
    #[test]
    fn path_dates_blocking_discards_cache_when_stale_head_not_ancestor() {
        let dir = unique_dir("pd-nonancestor");
        let repo = git2::Repository::init_bare(&dir).unwrap();
        let cache: std::sync::Mutex<HashMap<String, CachedPathDates>> =
            std::sync::Mutex::new(HashMap::new());

        // History A: c0 -> c1. Populate the cache at HEAD = c1.
        let c0 = commit_file(&repo, None, "a.md", b"v0", "human@example.com", "add a.md");
        let c1 = commit_file(
            &repo,
            Some(c0),
            "b.md",
            b"v0",
            "human@example.com",
            "add b.md",
        );
        repo.set_head_detached(c1).unwrap();
        let first = GitEngine::path_dates_blocking(&repo, "", &cache)
            .unwrap()
            .unwrap();
        assert!(first.contains_key("a.md"));
        assert!(first.contains_key("b.md"));

        // History B: an unrelated root commit. HEAD moves sideways —
        // c1 is not an ancestor of it (equivalent to an abandoned
        // branch after a force-push / reset).
        let d0 = commit_file(
            &repo,
            None,
            "c.md",
            b"v0",
            "human@example.com",
            "unrelated root",
        );
        repo.set_head_detached(d0).unwrap();
        assert!(!repo.graph_descendant_of(d0, c1).unwrap());

        let second = GitEngine::path_dates_blocking(&repo, "", &cache)
            .unwrap()
            .unwrap();
        assert!(second.contains_key("c.md"));
        assert!(
            !second.contains_key("a.md") && !second.contains_key("b.md"),
            "folding onto the disconnected stale base must not resurrect history A: {second:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn a_time(repo: &git2::Repository, oid: git2::Oid) -> DateTime<Utc> {
        let commit = repo.find_commit(oid).unwrap();
        DateTime::<Utc>::from_timestamp(commit.time().seconds(), 0).unwrap()
    }

    fn origin_and_clone(tag: &str) -> (PathBuf, PathBuf, git2::Repository) {
        let origin_dir = unique_dir(&format!("{tag}-origin"));
        {
            let origin = git2::Repository::init_bare(&origin_dir).unwrap();
            let sig = git2::Signature::now("tester", "tester@example.com").unwrap();
            let tree = origin
                .find_tree(origin.treebuilder(None).unwrap().write().unwrap())
                .unwrap();
            origin
                .commit(Some("refs/heads/main"), &sig, &sig, "init", &tree, &[])
                .unwrap();
            origin.set_head("refs/heads/main").unwrap();
        }

        let local_dir = unique_dir(&format!("{tag}-local"));
        let local_repo = git2::build::RepoBuilder::new()
            .bare(true)
            .clone(&origin_dir.to_string_lossy(), &local_dir)
            .unwrap();
        (origin_dir, local_dir, local_repo)
    }

    #[test]
    fn write_to_drua_ref_leaves_main_untouched_and_visible_at_tip() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("write-ref");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        local_repo
            .reference("refs/heads/drua/x", main_oid, false, "test create")
            .unwrap();

        let op = BatchOp {
            commit_message: "changeset: add file".into(),
            kind: BatchOpKind::Write {
                path: "note.md".into(),
                content: b"hi".to_vec(),
            },
            attribution: CommitAttribution::library_default(),
            target_ref: Some("refs/heads/drua/x".into()),
            on_committed: None,
        };
        let (mut results, _accepted) =
            GitEngine::commit_each_then_push_blocking(&local_dir, vec![op], None);
        let new_oid = results.remove(0).unwrap().expect("real commit");

        let origin_repo = git2::Repository::open_bare(&origin_dir).unwrap();
        let origin_main = origin_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        assert_eq!(
            origin_main, main_oid,
            "main on origin must be untouched by a drua/* write"
        );

        let origin_branch = origin_repo
            .find_reference("refs/heads/drua/x")
            .unwrap()
            .target()
            .unwrap();
        assert_eq!(origin_branch.to_string(), new_oid);

        let tip_tree = origin_repo
            .find_commit(origin_branch)
            .unwrap()
            .tree()
            .unwrap();
        assert_eq!(
            GitEngine::blob_in_tree(&origin_repo, &tip_tree, "note.md").unwrap(),
            Some(b"hi".to_vec())
        );
        let main_tree = origin_repo
            .find_commit(origin_main)
            .unwrap()
            .tree()
            .unwrap();
        assert!(GitEngine::blob_in_tree(&origin_repo, &main_tree, "note.md")
            .unwrap()
            .is_none());

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn two_refs_in_one_batch_push_independently() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("two-refs");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        local_repo
            .reference("refs/heads/drua/y", main_oid, false, "test create")
            .unwrap();

        let op_main = BatchOp {
            commit_message: "main: add a".into(),
            kind: BatchOpKind::Write {
                path: "a.md".into(),
                content: b"a".to_vec(),
            },
            attribution: CommitAttribution::library_default(),
            target_ref: None,
            on_committed: None,
        };
        let op_branch = BatchOp {
            commit_message: "changeset: add b".into(),
            kind: BatchOpKind::Write {
                path: "b.md".into(),
                content: b"b".to_vec(),
            },
            attribution: CommitAttribution::library_default(),
            target_ref: Some("refs/heads/drua/y".into()),
            on_committed: None,
        };
        let (results, accepted) =
            GitEngine::commit_each_then_push_blocking(&local_dir, vec![op_main, op_branch], None);
        assert_eq!(results.len(), 2);
        assert!(results[0].as_ref().unwrap().is_some(), "main op committed");
        assert!(
            results[1].as_ref().unwrap().is_some(),
            "branch op committed"
        );
        assert_eq!(
            accepted.get("refs/heads/main"),
            results[0].as_ref().unwrap().as_ref(),
            "accepted carries main's pushed tip"
        );
        assert_eq!(
            accepted.get("refs/heads/drua/y"),
            results[1].as_ref().unwrap().as_ref(),
            "accepted carries the branch's pushed tip"
        );

        let origin_repo = git2::Repository::open_bare(&origin_dir).unwrap();
        let main_tree = origin_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .peel_to_tree()
            .unwrap();
        assert!(
            main_tree.get_path(Path::new("a.md")).is_ok(),
            "main got its own op"
        );
        assert!(
            main_tree.get_path(Path::new("b.md")).is_err(),
            "main must not see the branch's op"
        );

        let branch_tree = origin_repo
            .find_reference("refs/heads/drua/y")
            .unwrap()
            .peel_to_tree()
            .unwrap();
        assert!(
            branch_tree.get_path(Path::new("b.md")).is_ok(),
            "branch got its own op"
        );
        assert!(
            branch_tree.get_path(Path::new("a.md")).is_err(),
            "branch must not see main's op"
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn a_rejection_on_one_ref_in_a_batch_does_not_fail_the_others() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("multi-ref-rejection");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        local_repo
            .reference("refs/heads/drua/clean", main_oid, false, "test create")
            .unwrap();
        local_repo
            .reference("refs/heads/drua/stale", main_oid, false, "test create")
            .unwrap();
        GitEngine::push_ref(&local_repo, None, "refs/heads/drua/clean").unwrap();
        GitEngine::push_ref(&local_repo, None, "refs/heads/drua/stale").unwrap();

        // Advance drua/stale on origin behind this clone's back, so pushing
        // it from `local_repo` is rejected as non-fast-forward. main and
        // drua/clean are untouched on origin — a clean fast-forward for
        // each once this batch commits its own op onto them.
        let origin_repo = git2::Repository::open_bare(&origin_dir).unwrap();
        let external_oid = commit_file(
            &origin_repo,
            Some(main_oid),
            "external.md",
            b"human",
            "human@example.com",
            "human push",
        );
        origin_repo
            .reference(
                "refs/heads/drua/stale",
                external_oid,
                true,
                "simulate a peer's push this clone hasn't fetched",
            )
            .unwrap();

        let op_main = BatchOp {
            commit_message: "main: add a".into(),
            kind: BatchOpKind::Write {
                path: "a.md".into(),
                content: b"a".to_vec(),
            },
            attribution: CommitAttribution::library_default(),
            target_ref: None,
            on_committed: None,
        };
        let op_clean = BatchOp {
            commit_message: "changeset: add b".into(),
            kind: BatchOpKind::Write {
                path: "b.md".into(),
                content: b"b".to_vec(),
            },
            attribution: CommitAttribution::library_default(),
            target_ref: Some("refs/heads/drua/clean".into()),
            on_committed: None,
        };
        let op_stale = BatchOp {
            commit_message: "changeset: add c".into(),
            kind: BatchOpKind::Write {
                path: "c.md".into(),
                content: b"c".to_vec(),
            },
            attribution: CommitAttribution::library_default(),
            target_ref: Some("refs/heads/drua/stale".into()),
            on_committed: None,
        };
        let (mut results, accepted) = GitEngine::commit_each_then_push_blocking(
            &local_dir,
            vec![op_main, op_clean, op_stale],
            None,
        );
        let stale_oid = results
            .remove(2)
            .unwrap()
            .expect("stale ref replays and lands");
        let clean_oid = results
            .remove(1)
            .unwrap()
            .expect("clean ref unaffected by the other ref's rejection");
        let main_after_oid = results
            .remove(0)
            .unwrap()
            .expect("main unaffected by the other ref's rejection");
        // All three eventually land (the stale ref via refetch-and-retry),
        // so `accepted` carries the FINAL tip for each — not the oid from
        // the rejected first attempt.
        assert_eq!(accepted.get("refs/heads/main"), Some(&main_after_oid));
        assert_eq!(accepted.get("refs/heads/drua/clean"), Some(&clean_oid));
        assert_eq!(accepted.get("refs/heads/drua/stale"), Some(&stale_oid));

        let main_tree = origin_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .peel_to_tree()
            .unwrap();
        assert!(main_tree.get_path(Path::new("a.md")).is_ok());
        assert_eq!(
            origin_repo
                .find_reference("refs/heads/main")
                .unwrap()
                .target()
                .unwrap()
                .to_string(),
            main_after_oid
        );

        let clean_tree = origin_repo
            .find_reference("refs/heads/drua/clean")
            .unwrap()
            .peel_to_tree()
            .unwrap();
        assert!(clean_tree.get_path(Path::new("b.md")).is_ok());
        assert_eq!(
            origin_repo
                .find_reference("refs/heads/drua/clean")
                .unwrap()
                .target()
                .unwrap()
                .to_string(),
            clean_oid
        );

        let stale_tip = origin_repo
            .find_reference("refs/heads/drua/stale")
            .unwrap()
            .target()
            .unwrap();
        assert_eq!(stale_tip.to_string(), stale_oid);
        let stale_tree = origin_repo.find_commit(stale_tip).unwrap().tree().unwrap();
        assert!(
            stale_tree.get_path(Path::new("external.md")).is_ok(),
            "the human's write survives the replay"
        );
        assert!(
            stale_tree.get_path(Path::new("c.md")).is_ok(),
            "this batch's write lands too, after replay"
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn a_missing_ref_in_a_batch_fails_only_that_refs_ops() {
        let (origin_dir, local_dir, _local_repo) = origin_and_clone("missing-ref-batch");

        let op_main = BatchOp {
            commit_message: "main: add a".into(),
            kind: BatchOpKind::Write {
                path: "a.md".into(),
                content: b"a".to_vec(),
            },
            attribution: CommitAttribution::library_default(),
            target_ref: None,
            on_committed: None,
        };
        // A discarded/never-created draft's ref, batched alongside a main
        // write in the same 25ms window: its ops must fail in isolation.
        let op_gone = BatchOp {
            commit_message: "changeset: add b".into(),
            kind: BatchOpKind::Write {
                path: "b.md".into(),
                content: b"b".to_vec(),
            },
            attribution: CommitAttribution::library_default(),
            target_ref: Some("refs/heads/drua/never-created".into()),
            on_committed: None,
        };
        let (mut results, accepted) =
            GitEngine::commit_each_then_push_blocking(&local_dir, vec![op_main, op_gone], None);
        let gone_result = results.remove(1);
        let main_result = results.remove(0);

        assert!(gone_result.is_err(), "the missing ref's own op fails");
        let main_oid = main_result
            .expect("main's op is unaffected by the other ref's failure")
            .expect("real commit");
        assert_eq!(
            accepted.get("refs/heads/main"),
            Some(&main_oid),
            "accepted carries the ref that actually pushed"
        );
        assert!(
            !accepted.contains_key("refs/heads/drua/never-created"),
            "a ref that never resolved is never in the accepted set"
        );

        let origin_repo = git2::Repository::open_bare(&origin_dir).unwrap();
        assert_eq!(
            origin_repo
                .find_reference("refs/heads/main")
                .unwrap()
                .target()
                .unwrap()
                .to_string(),
            main_oid,
            "main's write actually landed on origin"
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn non_ff_push_to_drua_ref_replays_after_fetch() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("non-ff");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        local_repo
            .reference("refs/heads/drua/z", main_oid, false, "test create")
            .unwrap();
        GitEngine::push_ref(&local_repo, None, "refs/heads/drua/z").unwrap();

        let origin_repo = git2::Repository::open_bare(&origin_dir).unwrap();
        let external_oid = commit_file(
            &origin_repo,
            Some(main_oid),
            "external.md",
            b"human",
            "human@example.com",
            "human push",
        );
        origin_repo
            .reference(
                "refs/heads/drua/z",
                external_oid,
                true,
                "simulate human push",
            )
            .unwrap();

        let op = BatchOp {
            commit_message: "changeset: add x".into(),
            kind: BatchOpKind::Write {
                path: "x.md".into(),
                content: b"x".to_vec(),
            },
            attribution: CommitAttribution::library_default(),
            target_ref: Some("refs/heads/drua/z".into()),
            on_committed: None,
        };
        let (mut results, _accepted) =
            GitEngine::commit_each_then_push_blocking(&local_dir, vec![op], None);
        let new_oid = results
            .remove(0)
            .unwrap()
            .expect("real commit after replay");

        let tip = origin_repo
            .find_reference("refs/heads/drua/z")
            .unwrap()
            .target()
            .unwrap();
        assert_eq!(tip.to_string(), new_oid);
        let tip_commit = origin_repo.find_commit(tip).unwrap();
        assert_eq!(tip_commit.parent_id(0).unwrap(), external_oid);
        let tree = tip_commit.tree().unwrap();
        assert!(
            tree.get_path(Path::new("external.md")).is_ok(),
            "human's file survives the replay"
        );
        assert!(
            tree.get_path(Path::new("x.md")).is_ok(),
            "replayed write lands too"
        );

        let main_after = origin_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        assert_eq!(main_after, main_oid, "main untouched throughout");

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn rebase_heals_a_stale_local_ref_via_fetch_then_succeeds() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("rebase-heal");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        local_repo
            .reference("refs/heads/drua/heal", main_oid, false, "test create")
            .unwrap();
        GitEngine::push_ref(&local_repo, None, "refs/heads/drua/heal").unwrap();

        // A peer replica advances the ref on origin; `local_repo` never fetches it,
        // so its own resolve of the ref still returns the stale `main_oid`.
        let origin_repo = git2::Repository::open_bare(&origin_dir).unwrap();
        let peer_tip = commit_file(
            &origin_repo,
            Some(main_oid),
            "peer.md",
            b"from peer",
            "peer@example.com",
            "peer push",
        );
        origin_repo
            .reference("refs/heads/drua/heal", peer_tip, true, "simulate peer push")
            .unwrap();

        let result = GitEngine::apply_rebase_blocking(
            &local_repo,
            None,
            "refs/heads/drua/heal",
            &main_oid.to_string(),
            &peer_tip.to_string(),
            "changeset: rebase",
            &CommitAttribution::library_default(),
        )
        .expect("rebase against the healed tip succeeds");
        let new_head = result.expect("real commit");

        let origin_tip = origin_repo
            .find_reference("refs/heads/drua/heal")
            .unwrap()
            .target()
            .unwrap();
        assert_eq!(origin_tip.to_string(), new_head, "the rebase was pushed");
        let tree = origin_repo.find_commit(origin_tip).unwrap().tree().unwrap();
        assert!(
            tree.get_path(Path::new("peer.md")).is_ok(),
            "rebased onto the peer's real (fetched) tip, not the stale local one"
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn rebase_refused_when_origin_tip_differs_from_expected() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("rebase-mismatch");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        local_repo
            .reference("refs/heads/drua/mismatch", main_oid, false, "test create")
            .unwrap();
        GitEngine::push_ref(&local_repo, None, "refs/heads/drua/mismatch").unwrap();

        let origin_repo = git2::Repository::open_bare(&origin_dir).unwrap();
        let external_tip = commit_file(
            &origin_repo,
            Some(main_oid),
            "external.md",
            b"someone else's write",
            "human@example.com",
            "external push",
        );
        origin_repo
            .reference(
                "refs/heads/drua/mismatch",
                external_tip,
                true,
                "simulate an unrecorded external push",
            )
            .unwrap();

        // `expected_tip` is what the caller (Postgres) believes the ref is at —
        // stale relative to origin's real tip, and NOT the result of the fetch
        // healing a merely-behind replica (that case is the previous test).
        let err = GitEngine::apply_rebase_blocking(
            &local_repo,
            None,
            "refs/heads/drua/mismatch",
            &main_oid.to_string(),
            &main_oid.to_string(),
            "changeset: rebase",
            &CommitAttribution::library_default(),
        )
        .expect_err("a real tip mismatch must be refused");
        assert!(
            matches!(err, LibraryError::RefChanged { .. }),
            "expected RefChanged, got {err:?}"
        );

        let origin_tip_after = origin_repo
            .find_reference("refs/heads/drua/mismatch")
            .unwrap()
            .target()
            .unwrap();
        assert_eq!(
            origin_tip_after, external_tip,
            "a refused rebase must not push"
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn apply_rebase_blocking_reports_conflicts_as_a_typed_error() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("rebase-conflict");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        let draft_tip = commit_file(
            &local_repo,
            Some(main_oid),
            "shared.md",
            b"draft version\n",
            "agent@example.com",
            "draft edit",
        );
        local_repo
            .reference("refs/heads/drua/conflict", draft_tip, false, "test create")
            .unwrap();
        GitEngine::push_ref(&local_repo, None, "refs/heads/drua/conflict").unwrap();

        let new_main_tip = commit_file(
            &local_repo,
            Some(main_oid),
            "shared.md",
            b"main version\n",
            "human@example.com",
            "conflicting main edit",
        );
        local_repo
            .reference("refs/heads/main", new_main_tip, true, "advance main")
            .unwrap();

        let err = GitEngine::apply_rebase_blocking(
            &local_repo,
            None,
            "refs/heads/drua/conflict",
            &new_main_tip.to_string(),
            &draft_tip.to_string(),
            "changeset: rebase",
            &CommitAttribution::library_default(),
        )
        .expect_err("a conflicting rebase must fail");
        assert!(
            matches!(&err, LibraryError::MergeConflicts { paths } if paths == &vec!["shared.md".to_string()]),
            "expected MergeConflicts([\"shared.md\"]), got: {err:?}"
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn create_ref_with_push_survives_a_pruning_fetch() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("create-survives-prune");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();

        GitEngine::apply_create_ref_blocking(
            &local_repo,
            None,
            "refs/heads/drua/fresh",
            &main_oid.to_string(),
            true,
        )
        .expect("create with push succeeds");

        // The mirror-fetch prunes any local branch absent from origin (see
        // `fetch_prune_removes_local_branch_absent_from_origin`); pushing the
        // ref at creation time is what makes this fetch keep it.
        GitEngine::fetch_origin(&local_repo, None).unwrap();

        assert!(
            local_repo.find_reference("refs/heads/drua/fresh").is_ok(),
            "a ref pushed at creation survives a pruning fetch"
        );
        let origin_repo = git2::Repository::open_bare(&origin_dir).unwrap();
        assert!(origin_repo.find_reference("refs/heads/drua/fresh").is_ok());

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn create_ref_with_push_reuses_an_existing_origin_ref_instead_of_failing() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("create-existing");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();

        let origin_repo = git2::Repository::open_bare(&origin_dir).unwrap();
        let already_there = commit_file(
            &origin_repo,
            Some(main_oid),
            "already.md",
            b"beat us to it",
            "peer@example.com",
            "peer created the ref first",
        );
        origin_repo
            .reference(
                "refs/heads/drua/race",
                already_there,
                false,
                "peer created first",
            )
            .unwrap();

        GitEngine::apply_create_ref_blocking(
            &local_repo,
            None,
            "refs/heads/drua/race",
            &main_oid.to_string(),
            true,
        )
        .expect("create_ref falls back to the existing origin ref instead of erroring");

        // The local ref must resolve to the peer's real oid, not the one we
        // asked for (main_oid) — a caller trusting the requested oid instead
        // of re-resolving would read/write against the wrong tip.
        let resolved = local_repo
            .find_reference("refs/heads/drua/race")
            .unwrap()
            .target()
            .unwrap();
        assert_eq!(
            resolved, already_there,
            "must resolve to the peer's oid, not the requested one"
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    async fn test_pool() -> PgPool {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://user:password@localhost:5432/drua".to_string());
        PgPool::connect(&url).await.expect("connect to pg")
    }

    #[tokio::test]
    #[ignore = "requires postgres; run with --ignored"]
    async fn push_locks_serialize_a_ref_but_not_distinct_refs() {
        let pool = test_pool().await;

        // Distinct refs: both acquire without blocking each other.
        let lock_a = GitEngine::acquire_push_locks(&pool, &["refs/heads/drua/lock-a".to_string()])
            .await
            .expect("lock a");
        let lock_b = GitEngine::acquire_push_locks(&pool, &["refs/heads/drua/lock-b".to_string()])
            .await
            .expect("lock b (a different ref; must not block on a)");
        drop(lock_a);
        drop(lock_b);

        // Same ref: held by `holder`, so a non-blocking try-lock for it must fail.
        let refname = "refs/heads/drua/lock-c";
        let holder = GitEngine::acquire_push_locks(&pool, &[refname.to_string()])
            .await
            .expect("lock c");
        let mut probe = pool.acquire().await.expect("acquire probe conn");
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1, hashtext($2))")
            .bind(LIBRARY_PUSH_LOCK_NAMESPACE)
            .bind(refname)
            .fetch_one(&mut *probe)
            .await
            .expect("try_lock probe");
        assert!(!acquired, "the same ref must still be locked by `holder`");
        if acquired {
            let _ = sqlx::query("SELECT pg_advisory_unlock($1, hashtext($2))")
                .bind(LIBRARY_PUSH_LOCK_NAMESPACE)
                .bind(refname)
                .execute(&mut *probe)
                .await;
        }
        drop(holder);
    }

    #[test]
    fn head_event_deserializes_a_payload_without_refname() {
        let ev: HeadEvent = serde_json::from_str(r#"{"oid": "abc123"}"#).unwrap();
        assert_eq!(ev.oid, "abc123");
        assert_eq!(ev.refname, None);
    }

    /// Rows written before `HeadEvent` gained `refname` (and by peers still
    /// running that code) must keep deserializing, through the fence loader.
    #[tokio::test]
    #[ignore = "requires postgres; run with --ignored"]
    async fn fence_loader_reads_a_pre_rename_main_head_row() {
        let pool = test_pool().await;
        sqlx::query("DELETE FROM ephemeral_outbox_events WHERE event_type = 'library_main_head'")
            .execute(&pool)
            .await
            .expect("clear fence row");
        sqlx::query(
            "INSERT INTO ephemeral_outbox_events (event_type, payload) \
             VALUES ('library_main_head', '{\"oid\": \"abc123\"}'::jsonb)",
        )
        .execute(&pool)
        .await
        .expect("insert legacy row");
        let outbox =
            obix::Outbox::<HeadEvent>::init(&pool, obix::MailboxConfig::builder().build().unwrap())
                .await
                .expect("outbox init");

        let row = GitEngine::load_main_head_row(&outbox, &pool)
            .await
            .expect("load")
            .expect("row present");
        assert_eq!(row.oid, "abc123");
        assert_eq!(row.refname, None);
    }

    #[tokio::test]
    #[ignore = "requires postgres; run with --ignored"]
    async fn draft_ref_push_publishes_ref_head_event() {
        let pool = test_pool().await;
        for event_type in ["library_main_head", "library_ref_head"] {
            sqlx::query("DELETE FROM ephemeral_outbox_events WHERE event_type = $1")
                .bind(event_type)
                .execute(&pool)
                .await
                .expect("clear event rows");
        }
        let (origin_dir, _local_dir, _local_repo) = origin_and_clone("ref-head-event");
        let data_dir = unique_dir("ref-head-event-engine");
        let engine = GitEngine::init(
            &origin_dir.to_string_lossy(),
            data_dir.clone(),
            None,
            pool.clone(),
            5_000,
        )
        .await
        .expect("engine init");

        engine
            .write_file(
                "a.md".into(),
                b"main".to_vec(),
                "add a".into(),
                CommitAttribution::library_default(),
            )
            .await
            .expect("main write");
        let main_row_before: serde_json::Value = sqlx::query_scalar(
            "SELECT payload FROM ephemeral_outbox_events WHERE event_type = 'library_main_head'",
        )
        .fetch_one(&pool)
        .await
        .expect("main fence row");
        let ref_rows_after_main: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM ephemeral_outbox_events WHERE event_type = 'library_ref_head'",
        )
        .fetch_one(&pool)
        .await
        .expect("count ref-head rows");
        assert_eq!(ref_rows_after_main, 0, "a main push publishes no ref-head");

        let main_oid = engine
            .resolve_ref("refs/heads/main")
            .await
            .unwrap()
            .expect("main");
        let draft_ref = format!("refs/heads/drua/{}", uuid::Uuid::new_v4());
        engine
            .create_ref(&draft_ref, &main_oid)
            .await
            .expect("create draft ref");
        let draft_tip = engine
            .enqueue(BatchOp {
                commit_message: "draft write".into(),
                kind: BatchOpKind::Write {
                    path: "note.md".into(),
                    content: b"draft".to_vec(),
                },
                attribution: CommitAttribution::library_default(),
                target_ref: Some(draft_ref.clone()),
                on_committed: None,
            })
            .await
            .expect("draft write")
            .expect("real commit");

        let ref_rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM ephemeral_outbox_events WHERE event_type = 'library_ref_head'",
        )
        .fetch_one(&pool)
        .await
        .expect("count ref-head rows");
        assert_eq!(ref_rows, 1);
        let ref_payload: serde_json::Value = sqlx::query_scalar(
            "SELECT payload FROM ephemeral_outbox_events WHERE event_type = 'library_ref_head'",
        )
        .fetch_one(&pool)
        .await
        .expect("ref-head row");
        assert_eq!(ref_payload["refname"], draft_ref.as_str());
        assert_eq!(ref_payload["oid"], draft_tip.as_str());

        let main_row_after: serde_json::Value = sqlx::query_scalar(
            "SELECT payload FROM ephemeral_outbox_events WHERE event_type = 'library_main_head'",
        )
        .fetch_one(&pool)
        .await
        .expect("main fence row");
        assert_eq!(
            main_row_before, main_row_after,
            "a draft push must not move the main fence"
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    #[ignore = "requires postgres; run with --ignored"]
    async fn publish_main_head_upserts_the_fence_row() {
        let pool = test_pool().await;
        sqlx::query("DELETE FROM ephemeral_outbox_events WHERE event_type = 'library_main_head'")
            .execute(&pool)
            .await
            .expect("clear fence row");
        let outbox =
            obix::Outbox::<HeadEvent>::init(&pool, obix::MailboxConfig::builder().build().unwrap())
                .await
                .expect("outbox init");

        GitEngine::publish_main_head(&outbox, "deadbeef00000000000000000000000000000000")
            .await
            .expect("publish");
        let payload: serde_json::Value = sqlx::query_scalar(
            "SELECT payload FROM ephemeral_outbox_events WHERE event_type = 'library_main_head'",
        )
        .fetch_one(&pool)
        .await
        .expect("fence row exists");
        assert_eq!(payload["oid"], "deadbeef00000000000000000000000000000000");

        // `event_type` is UNIQUE and the insert is `ON CONFLICT DO UPDATE`
        // (obix-macros/src/tables.rs:166 at obix 0.9.0) — a second publish
        // overwrites the row rather than accumulating a second one.
        GitEngine::publish_main_head(&outbox, "cafef00d00000000000000000000000000000000")
            .await
            .expect("publish again");
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM ephemeral_outbox_events WHERE event_type = 'library_main_head'",
        )
        .fetch_one(&pool)
        .await
        .expect("count rows");
        assert_eq!(rows, 1, "the fence row is an upsert, not an accumulation");
        let payload: serde_json::Value = sqlx::query_scalar(
            "SELECT payload FROM ephemeral_outbox_events WHERE event_type = 'library_main_head'",
        )
        .fetch_one(&pool)
        .await
        .expect("fence row exists");
        assert_eq!(payload["oid"], "cafef00d00000000000000000000000000000000");
    }

    /// Replica B has not fetched a commit a peer pushed to a draft ref:
    /// `merge_base` must say so with a typed error (not `Ok(None)` or an
    /// opaque git string), and `merge_into_main` must fetch once and merge.
    #[tokio::test]
    #[ignore = "requires postgres; run with --ignored"]
    async fn merge_base_reports_missing_object_as_typed_error() {
        let pool = test_pool().await;
        let (origin_dir, _local_dir, _local_repo) = origin_and_clone("missing-object-origin");
        let data_dir = unique_dir("missing-object-engine-b");
        let engine_b = GitEngine::init(
            &origin_dir.to_string_lossy(),
            data_dir.clone(),
            None,
            pool.clone(),
            5_000,
        )
        .await
        .expect("engine B init");
        let main_oid = engine_b
            .resolve_ref("refs/heads/main")
            .await
            .expect("resolve main")
            .expect("main exists");

        let clone_a_dir = unique_dir("missing-object-clone-a");
        let clone_a = git2::build::RepoBuilder::new()
            .bare(true)
            .clone(&origin_dir.to_string_lossy(), &clone_a_dir)
            .unwrap();
        let tip = commit_file(
            &clone_a,
            Some(git2::Oid::from_str(&main_oid).unwrap()),
            "note.md",
            b"from A",
            "a@example.com",
            "draft work",
        );
        clone_a
            .reference("refs/heads/drua/missing", tip, true, "test")
            .unwrap();
        clone_a
            .find_remote("origin")
            .unwrap()
            .push(&["refs/heads/drua/missing:refs/heads/drua/missing"], None)
            .unwrap();

        let err = engine_b
            .merge_base(&main_oid, &tip.to_string())
            .await
            .expect_err("B does not hold the commit");
        assert!(
            matches!(&err, LibraryError::MissingObject { oid } if *oid == tip.to_string()),
            "expected MissingObject, got: {err}"
        );

        let merge_oid = engine_b
            .merge_into_main(
                &tip.to_string(),
                "merge draft".into(),
                CommitAttribution::library_default(),
            )
            .await
            .expect("merge_into_main fetches once and merges");
        let main_after = engine_b.resolve_ref("refs/heads/main").await.unwrap();
        assert_eq!(main_after.as_deref(), Some(merge_oid.as_str()));
        assert_ne!(main_after.as_deref(), Some(main_oid.as_str()));

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&clone_a_dir);
    }

    #[tokio::test]
    #[ignore = "requires postgres; run with --ignored"]
    async fn local_main_tracks_fetch_and_push() {
        let pool = test_pool().await;
        let (origin_dir, _local_dir, local_repo) = origin_and_clone("local-main-tracking");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap()
            .to_string();

        let data_dir = unique_dir("local-main-tracking-engine");
        let engine = GitEngine::init(
            &origin_dir.to_string_lossy(),
            data_dir.clone(),
            None,
            pool.clone(),
            5_000,
        )
        .await
        .expect("engine init");

        // `init` clones but never fetches again on its own, and no write
        // has gone through the writer yet.
        assert_eq!(*engine.local_main.borrow(), None, "unset before any fetch");
        assert_eq!(*engine.fetch_generation.borrow(), 0);

        let fetched = engine.fetch_and_head().await.expect("fetch");
        assert_eq!(fetched.as_deref(), Some(main_oid.as_str()));
        assert_eq!(
            engine.local_main.borrow().clone(),
            fetched,
            "fetch_and_head updates local_main"
        );
        assert_eq!(
            *engine.fetch_generation.borrow(),
            1,
            "fetch_and_head bumps fetch_generation"
        );

        engine
            .write_file(
                "a.md".into(),
                b"hi".to_vec(),
                "add a".into(),
                CommitAttribution::library_default(),
            )
            .await
            .expect("write");
        // `write_file`'s response is only sent after `process_batch` has
        // already updated `local_main` (on a successful fence publish),
        // so no polling is needed here — the push's enqueue/response
        // round trip IS the synchronization.
        let after_write = engine.local_main.borrow().clone();
        assert!(
            after_write.is_some() && after_write.as_deref() != Some(main_oid.as_str()),
            "the writer's own push updates local_main to the new tip, not just a fetch"
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn merge_trees_blocking_reports_conflict_paths() {
        let dir = unique_dir("merge-conflict");
        let repo = git2::Repository::init_bare(&dir).unwrap();
        let base = commit_file(&repo, None, "a.md", b"base\n", "human@example.com", "base");
        let ours = commit_file(
            &repo,
            Some(base),
            "a.md",
            b"ours\n",
            "human@example.com",
            "ours edits a",
        );
        let theirs = commit_file(
            &repo,
            Some(base),
            "a.md",
            b"theirs\n",
            "human@example.com",
            "theirs edits a",
        );

        let result = GitEngine::merge_trees_blocking(
            &repo,
            &base.to_string(),
            &ours.to_string(),
            &theirs.to_string(),
        )
        .unwrap();
        let conflicts = result.expect_err("both sides edited a.md");
        assert_eq!(conflicts, vec!["a.md".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_trees_blocking_clean_merge_combines_disjoint_edits() {
        let dir = unique_dir("merge-clean");
        let repo = git2::Repository::init_bare(&dir).unwrap();
        let base = commit_file(&repo, None, "a.md", b"base\n", "human@example.com", "base");
        let ours = commit_file(
            &repo,
            Some(base),
            "b.md",
            b"ours-new-file\n",
            "human@example.com",
            "ours adds b",
        );
        let theirs = commit_file(
            &repo,
            Some(base),
            "c.md",
            b"theirs-new-file\n",
            "human@example.com",
            "theirs adds c",
        );

        let tree_oid = GitEngine::merge_trees_blocking(
            &repo,
            &base.to_string(),
            &ours.to_string(),
            &theirs.to_string(),
        )
        .unwrap()
        .expect("disjoint edits merge cleanly");
        let tree = repo
            .find_tree(git2::Oid::from_str(&tree_oid).unwrap())
            .unwrap();
        assert!(tree.get_path(Path::new("a.md")).is_ok());
        assert!(tree.get_path(Path::new("b.md")).is_ok());
        assert!(tree.get_path(Path::new("c.md")).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_refs_blocking_returns_only_refs_under_the_prefix() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("list-refs");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        local_repo
            .reference("refs/heads/drua/a", main_oid, false, "test create")
            .unwrap();
        local_repo
            .reference("refs/heads/drua/b", main_oid, false, "test create")
            .unwrap();

        let mut refs = GitEngine::list_refs_blocking(&local_repo, "refs/heads/drua/").unwrap();
        refs.sort();
        assert_eq!(
            refs,
            vec![
                ("refs/heads/drua/a".to_string(), main_oid.to_string()),
                ("refs/heads/drua/b".to_string(), main_oid.to_string()),
            ]
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn list_refs_blocking_is_empty_when_no_ref_matches() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("list-refs-empty");
        assert_eq!(
            GitEngine::list_refs_blocking(&local_repo, "refs/heads/drua/").unwrap(),
            Vec::<(String, String)>::new()
        );
        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn merge_commit_op_produces_two_parent_commit_with_merged_tree() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("merge-into-main");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        let changeset_tip = commit_file(
            &local_repo,
            Some(main_oid),
            "feature.md",
            b"feature\n",
            "agent@example.com",
            "changeset edit",
        );

        let tree_oid = GitEngine::merge_trees_blocking(
            &local_repo,
            &main_oid.to_string(),
            &changeset_tip.to_string(),
            &main_oid.to_string(),
        )
        .unwrap()
        .expect("clean merge onto unmoved main");

        let op = BatchOp {
            commit_message: "changeset: land feature".into(),
            kind: BatchOpKind::MergeCommit {
                base_oid: main_oid.to_string(),
                second_parent: changeset_tip.to_string(),
            },
            attribution: CommitAttribution::library_default(),
            target_ref: None,
            on_committed: None,
        };
        let (mut results, _accepted) =
            GitEngine::commit_each_then_push_blocking(&local_dir, vec![op], None);
        let merge_oid = results.remove(0).unwrap().expect("merge produced a commit");

        let origin_repo = git2::Repository::open_bare(&origin_dir).unwrap();
        let merge_commit = origin_repo
            .find_commit(git2::Oid::from_str(&merge_oid).unwrap())
            .unwrap();
        assert_eq!(merge_commit.parent_count(), 2);
        assert_eq!(merge_commit.parent_id(0).unwrap(), main_oid);
        assert_eq!(merge_commit.parent_id(1).unwrap(), changeset_tip);
        assert_eq!(merge_commit.tree_id().to_string(), tree_oid);

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn merge_commit_op_preserves_a_main_commit_that_lands_after_the_op_was_built() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("merge-concurrent-main");
        let base_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        let changeset_tip = commit_file(
            &local_repo,
            Some(base_oid),
            "feature.md",
            b"feature\n",
            "agent@example.com",
            "changeset edit",
        );

        let concurrent_main_tip = commit_file(
            &local_repo,
            Some(base_oid),
            "concurrent.md",
            b"concurrent\n",
            "other-writer@example.com",
            "unrelated concurrent main write",
        );
        local_repo
            .reference(
                "refs/heads/main",
                concurrent_main_tip,
                true,
                "advance main past base_oid",
            )
            .unwrap();

        let op = BatchOp {
            commit_message: "changeset: land feature".into(),
            kind: BatchOpKind::MergeCommit {
                base_oid: base_oid.to_string(),
                second_parent: changeset_tip.to_string(),
            },
            attribution: CommitAttribution::library_default(),
            target_ref: None,
            on_committed: None,
        };
        let (mut results, _accepted) =
            GitEngine::commit_each_then_push_blocking(&local_dir, vec![op], None);
        let merge_oid = results.remove(0).unwrap().expect("merge produced a commit");

        let origin_repo = git2::Repository::open_bare(&origin_dir).unwrap();
        let merge_commit = origin_repo
            .find_commit(git2::Oid::from_str(&merge_oid).unwrap())
            .unwrap();
        assert_eq!(merge_commit.parent_id(0).unwrap(), concurrent_main_tip);
        assert_eq!(merge_commit.parent_id(1).unwrap(), changeset_tip);

        let tree = merge_commit.tree().unwrap();
        assert!(
            tree.get_path(Path::new("feature.md")).is_ok(),
            "the changeset's own edit must be in the merged tree"
        );
        assert!(
            tree.get_path(Path::new("concurrent.md")).is_ok(),
            "a main commit that landed after the op was built must survive the merge, not be dropped"
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn merge_commit_op_reports_conflicts_as_a_typed_error() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("merge-into-main-conflict");
        let base_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        let changeset_tip = commit_file(
            &local_repo,
            Some(base_oid),
            "feature.md",
            b"changeset version\n",
            "agent@example.com",
            "changeset edit",
        );
        let main_tip = commit_file(
            &local_repo,
            Some(base_oid),
            "feature.md",
            b"main version\n",
            "other-writer@example.com",
            "conflicting main edit",
        );
        local_repo
            .reference(
                "refs/heads/main",
                main_tip,
                true,
                "advance main past base_oid",
            )
            .unwrap();

        let op = BatchOp {
            commit_message: "changeset: land feature".into(),
            kind: BatchOpKind::MergeCommit {
                base_oid: base_oid.to_string(),
                second_parent: changeset_tip.to_string(),
            },
            attribution: CommitAttribution::library_default(),
            target_ref: None,
            on_committed: None,
        };
        let (mut results, _accepted) =
            GitEngine::commit_each_then_push_blocking(&local_dir, vec![op], None);
        let err = results.remove(0).expect_err("conflicting merge must fail");
        assert!(
            matches!(&err, LibraryError::MergeConflicts { paths } if paths == &vec!["feature.md".to_string()]),
            "expected MergeConflicts([\"feature.md\"]), got: {err:?}"
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn fetch_prune_removes_local_branch_absent_from_origin() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("prune-remove");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        local_repo
            .reference("refs/heads/drua/gone", main_oid, false, "local only")
            .unwrap();
        assert!(local_repo.find_reference("refs/heads/drua/gone").is_ok());

        GitEngine::fetch_origin(&local_repo, None).unwrap();

        assert!(
            local_repo.find_reference("refs/heads/drua/gone").is_err(),
            "prune removes a local branch absent from origin"
        );
        assert!(
            local_repo.find_reference("refs/heads/main").is_ok(),
            "main, which IS on origin, survives"
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn fetch_prune_keeps_branches_still_present_on_origin() {
        let (origin_dir, local_dir, local_repo) = origin_and_clone("prune-keep");
        let main_oid = local_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .target()
            .unwrap();
        local_repo
            .reference("refs/heads/drua/kept", main_oid, false, "local")
            .unwrap();
        GitEngine::push_ref(&local_repo, None, "refs/heads/drua/kept").unwrap();

        GitEngine::fetch_origin(&local_repo, None).unwrap();

        assert!(
            local_repo.find_reference("refs/heads/drua/kept").is_ok(),
            "a branch that IS on origin must survive prune"
        );

        let _ = std::fs::remove_dir_all(&origin_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn commit_delta_serializes_content_as_base64_string() {
        let delta = CommitDelta {
            path: "runtime/projects/p/workflows/w.yml".to_string(),
            kind: DeltaKind::Deleted,
            file_hash: GitFileHash::new("abc123"),
            content: b"id: 123\nname: cleanup\n".to_vec(),
        };
        let value = serde_json::to_value(&delta).unwrap();
        assert!(value["content"].is_string());
        let decoded: CommitDelta = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.path, delta.path);
        assert_eq!(decoded.kind, DeltaKind::Deleted);
        assert_eq!(decoded.content, delta.content);
    }

    #[test]
    fn tree_diff_deltas_orders_adds_before_deletes_for_renames() {
        let dir = std::env::temp_dir().join(format!(
            "drua-library-rename-order-{}",
            uuid::Uuid::new_v4()
        ));
        let repo = git2::Repository::init_bare(&dir).unwrap();
        let sig = git2::Signature::now("test", "test@example.com").unwrap();

        let blob = repo.blob(b"id: wf-1\nname: old\n").unwrap();
        let mut tb1 = repo.treebuilder(None).unwrap();
        tb1.insert("a.yml", blob, 0o100644).unwrap();
        let t1 = repo.find_tree(tb1.write().unwrap()).unwrap();
        let c1 = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "add a", &t1, &[])
            .unwrap();

        let blob2 = repo.blob(b"id: wf-1\nname: new\n").unwrap();
        let mut tb2 = repo.treebuilder(None).unwrap();
        tb2.insert("z.yml", blob2, 0o100644).unwrap();
        let t2 = repo.find_tree(tb2.write().unwrap()).unwrap();
        let p1 = repo.find_commit(c1).unwrap();
        let c2 = repo
            .commit(
                Some("refs/heads/main"),
                &sig,
                &sig,
                "rename a to z",
                &t2,
                &[&p1],
            )
            .unwrap();

        let deltas =
            GitEngine::external_deltas(&repo, Some(&c1.to_string()), &c2.to_string()).unwrap();
        assert_eq!(deltas.len(), 2);
        assert_eq!(deltas[0].path, "z.yml");
        assert_eq!(deltas[0].kind, DeltaKind::Added);
        assert_eq!(deltas[1].path, "a.yml");
        assert_eq!(deltas[1].kind, DeltaKind::Deleted);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
