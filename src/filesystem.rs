//! Files in a sandbox: upload and download over envd's HTTP `/files` API
//! (in memory or streamed), metadata operations and directory watching over the
//! `filesystem.Filesystem` Connect service.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_compression::tokio::bufread::GzipEncoder;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::{TryFutureExt, TryStreamExt};
use reqwest::Method;
use reqwest::header::{CONTENT_ENCODING, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use tokio::io::{AsyncBufRead, AsyncRead, BufReader};
use tokio_util::io::ReaderStream;

use crate::config::{RequestTimeout, no_limit_if_zero};
use crate::envd::connect::{ConnectStream, Empty};
use crate::envd::filesystem_pb::{
    self, EntryInfoWire, EntryResponse, ListDirRequest, ListDirResponse, MoveRequest, PathRequest,
    WatchDirRequest, WatchDirResponse,
};
use crate::envd::{EnvdClient, EnvdVersion, envd_http_error, keepalive_headers};
use crate::error::{ConnectCode, Error, Result};
use crate::wire::{EnumValue, deserialize_null_as_default};

/// envd's file transfer route (`e2b/envd/api.py:21`).
pub(crate) const FILES_ROUTE: &str = "/files";

/// The header-name prefix that carries one metadata pair on an upload
/// (`X-Metadata-<key>: <value>`, `e2b/sandbox/filesystem/filesystem.py:342`).
/// Lowercase, because `HeaderName` stores names lowercased and HTTP header
/// names are case-insensitive.
const METADATA_HEADER_PREFIX: &str = "x-metadata-";

/// The punctuation an HTTP token (and so a metadata key) may contain besides
/// ASCII letters and digits (RFC 7230 `tchar`,
/// `e2b/sandbox/filesystem/filesystem.py:344-348`).
const TOKEN_PUNCTUATION: &[u8] = b"!#$%&'*+-.^_`|~";

/// The SDKs' default bound on a directory watch (`timeout=60`,
/// `e2b/sandbox_async/filesystem/filesystem.py:685`).
pub const DEFAULT_WATCH_TIMEOUT: Duration = Duration::from_secs(60);

/// How many octet-stream or gzip uploads [`Filesystem::write_files`] keeps in
/// flight by default ([`WriteOptions::max_concurrency`]). The SDK starts them
/// all at once (`asyncio.gather`); a cap keeps a large batch from opening
/// one connection per file.
pub const DEFAULT_UPLOAD_CONCURRENCY: usize = 8;

/// What kind of filesystem entry something is.
///
/// # Examples
///
/// ```no_run
/// use e2b_client::{FileType, ListOptions, Sandbox};
///
/// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
/// for entry in sandbox.files().list("/home/user", &ListOptions::new()).await? {
///     match entry.file_type {
///         FileType::Directory => println!("{}/", entry.name),
///         FileType::Symlink => println!("{} -> {:?}", entry.name, entry.symlink_target),
///         _ => println!("{}", entry.name),
///     }
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FileType {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// A symbolic link.
    Symlink,
    /// A type this crate does not know, or none reported.
    Unknown,
}

impl FileType {
    /// Maps the proto enum (`filesystem.FileType`, by name or number) and the
    /// HTTP API's lowercase spelling (`"file"`, `"dir"`) to a [`FileType`].
    fn from_wire(value: Option<&EnumValue>) -> Self {
        match value {
            Some(EnumValue::Name(name)) => match name.as_str() {
                "FILE_TYPE_FILE" | "file" => Self::File,
                "FILE_TYPE_DIRECTORY" | "dir" | "directory" => Self::Directory,
                "FILE_TYPE_SYMLINK" | "symlink" => Self::Symlink,
                _ => Self::Unknown,
            },
            Some(EnumValue::Number(1)) => Self::File,
            Some(EnumValue::Number(2)) => Self::Directory,
            Some(EnumValue::Number(3)) => Self::Symlink,
            Some(EnumValue::Number(_)) | None => Self::Unknown,
        }
    }
}

/// Metadata about a file or directory (`filesystem.EntryInfo`).
///
/// # Examples
///
/// ```no_run
/// use e2b_client::{FileOptions, Sandbox};
///
/// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
/// let entry = sandbox.files().get_info("/etc/hostname", &FileOptions::new()).await?;
/// println!("{} bytes, {} {}, mode {:o}", entry.size, entry.owner, entry.group, entry.mode);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EntryInfo {
    /// The base name.
    pub name: String,
    /// File, directory or symlink. A symbolic link is `Symlink` on every
    /// envd version, never its target's type.
    pub file_type: FileType,
    /// The absolute path.
    pub path: String,
    /// Size in bytes.
    pub size: i64,
    /// Unix mode bits.
    pub mode: u32,
    /// Permissions in `ls -l` form, e.g. `-rw-r--r--`.
    pub permissions: String,
    /// Owning user.
    pub owner: String,
    /// Owning group.
    pub group: String,
    /// Last modification time, when reported and parseable.
    pub modified_time: Option<DateTime<Utc>>,
    /// The link target, for symlinks.
    pub symlink_target: Option<String>,
    /// User metadata stored on the file as `user.e2b.*` extended attributes
    /// (set with [`WriteOptions::metadata`]; envd lowercases the keys). Empty
    /// when none is set.
    pub metadata: HashMap<String, String>,
}

impl From<EntryInfoWire> for EntryInfo {
    fn from(wire: EntryInfoWire) -> Self {
        Self {
            // A link's own type, as the SDK reports it
            // (`e2b/sandbox/filesystem/filesystem.py:130-148`): `is_symlink`
            // wins, else the reported type, which is how older envd says it.
            file_type: if wire.is_symlink {
                FileType::Symlink
            } else {
                FileType::from_wire(wire.file_type.as_ref())
            },
            modified_time: wire
                .modified_time
                .as_deref()
                .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
                .map(|time| time.with_timezone(&Utc)),
            name: wire.name,
            path: wire.path,
            size: wire.size,
            mode: wire.mode,
            permissions: wire.permissions,
            owner: wire.owner,
            group: wire.group,
            symlink_target: wire.symlink_target,
            metadata: wire.metadata,
        }
    }
}

/// What envd reports about an uploaded file.
///
/// # Examples
///
/// ```no_run
/// use e2b_client::{Sandbox, WriteOptions};
///
/// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
/// let written = sandbox.files().write("/tmp/a.txt", "alpha", &WriteOptions::new()).await?;
/// println!("wrote {} ({:?})", written.path, written.file_type);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WriteInfo {
    /// The base name.
    pub name: String,
    /// The absolute path written.
    pub path: String,
    /// The entry type.
    pub file_type: FileType,
    /// The user metadata envd stored on the file, as sent with
    /// [`WriteOptions::metadata`] (keys lowercased by envd). Empty when none
    /// is set.
    pub metadata: HashMap<String, String>,
}

/// One element of the `/files` upload response (envd OpenAPI `EntryInfo`).
#[derive(Debug, Deserialize)]
struct UploadedEntry {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default, rename = "type")]
    file_type: Option<EnumValue>,
    #[serde(default, deserialize_with = "deserialize_null_as_default")]
    metadata: HashMap<String, String>,
}

impl From<UploadedEntry> for WriteInfo {
    fn from(entry: UploadedEntry) -> Self {
        Self {
            file_type: FileType::from_wire(entry.file_type.as_ref()),
            name: entry.name,
            path: entry.path,
            metadata: entry.metadata,
        }
    }
}

/// One file for [`Filesystem::write_files`]: where to write, and what.
///
/// # Examples
///
/// ```
/// use e2b_client::WriteEntry;
///
/// let entries = [
///     WriteEntry::new("/home/user/a.txt", "alpha"),
///     WriteEntry::new("/home/user/b.bin", vec![0_u8, 1, 2]),
/// ];
/// # let _ = entries;
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteEntry {
    path: String,
    data: Bytes,
}

impl WriteEntry {
    /// Creates an entry.
    ///
    /// # Arguments
    ///
    /// * `path` - where to write.
    /// * `data` - the content (`&'static str`, `String`, `Vec<u8>`, `Bytes`...).
    ///
    /// # Returns
    ///
    /// The entry.
    #[must_use]
    pub fn new(path: impl Into<String>, data: impl Into<Bytes>) -> Self {
        Self {
            path: path.into(),
            data: data.into(),
        }
    }
}

/// Options for the filesystem calls that take only a user and a request
/// timeout: [`Filesystem::read`], [`read_to_string`](Filesystem::read_to_string),
/// [`read_stream`](Filesystem::read_stream), [`get_info`](Filesystem::get_info),
/// [`exists`](Filesystem::exists), [`make_dir`](Filesystem::make_dir),
/// [`rename`](Filesystem::rename) and [`remove`](Filesystem::remove).
///
/// Python note: these are the SDK's `user=` and `request_timeout=` keyword
/// arguments, gathered in one value so more can be added without breaking
/// callers.
///
/// # Examples
///
/// ```
/// use std::time::Duration;
/// use e2b_client::FileOptions;
///
/// let defaults = FileOptions::default();
/// let as_root = FileOptions::new()
///     .user("root")
///     .request_timeout(Some(Duration::from_secs(5)));
/// # let _ = (defaults, as_root);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileOptions {
    user: Option<String>,
    request_timeout: RequestTimeout,
}

impl FileOptions {
    /// The defaults: the sandbox's default user and the configured request
    /// timeout.
    ///
    /// # Returns
    ///
    /// The options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Acts as `user` instead of the sandbox's default user, which also
    /// decides how relative paths resolve.
    ///
    /// # Arguments
    ///
    /// * `user` - the user name, e.g. `"root"`.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn user(mut self, user: impl Into<String>) -> Self {
        self.user = Some(user.into());
        self
    }

    /// Bounds this call in place of the configured request timeout
    /// ([`crate::ConnectionConfigBuilder::request_timeout`]); `None`, or a
    /// zero duration, for no limit. For [`Filesystem::read_stream`], which
    /// has no timeout by default, it bounds the whole download.
    ///
    /// # Arguments
    ///
    /// * `timeout` - the per-call request timeout.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn request_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.request_timeout = RequestTimeout::set(timeout);
        self
    }
}

/// Options for [`Filesystem::list`]: how deep to list, as which user, and a
/// per-call request timeout.
///
/// # Examples
///
/// ```
/// use e2b_client::ListOptions;
///
/// // Direct children and grandchildren, as root.
/// let options = ListOptions::new().depth(2).user("root");
/// # let _ = options;
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListOptions {
    depth: u32,
    /// The user and request timeout, shared with [`FileOptions`] so the two
    /// setters are written once.
    file: FileOptions,
}

impl Default for ListOptions {
    fn default() -> Self {
        Self {
            // The SDK's `depth: Optional[int] = 1`
            // (`e2b/sandbox_async/filesystem/filesystem.py:494`).
            depth: 1,
            file: FileOptions::default(),
        }
    }
}

impl ListOptions {
    /// The defaults: depth 1 (direct children), the sandbox's default user
    /// and the configured request timeout.
    ///
    /// # Returns
    ///
    /// The options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many levels to descend; 1 lists only direct children. 0 is
    /// refused by [`Filesystem::list`] before any request.
    ///
    /// # Arguments
    ///
    /// * `depth` - the depth, at least 1.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn depth(mut self, depth: u32) -> Self {
        self.depth = depth;
        self
    }

    /// Lists as `user` instead of the sandbox's default user.
    ///
    /// # Arguments
    ///
    /// * `user` - the user name, e.g. `"root"`.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn user(mut self, user: impl Into<String>) -> Self {
        self.file = self.file.user(user);
        self
    }

    /// Bounds this call in place of the configured request timeout; `None`,
    /// or a zero duration, for no limit.
    ///
    /// # Arguments
    ///
    /// * `timeout` - the per-call request timeout.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn request_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.file = self.file.request_timeout(timeout);
        self
    }
}

/// How [`Filesystem::write`], [`Filesystem::write_files`] and
/// [`Filesystem::write_stream`] upload: as which user, with which encoding,
/// with which user metadata, and within which request timeout.
///
/// By default [`Filesystem::write_files`] uploads are `multipart/form-data`,
/// the SDKs' default for in-memory data, with all files in one request.
/// Octet-stream and gzip send one request per file, and need envd 0.5.7 or
/// newer: on older envd they fall back to uncompressed multipart, as the SDKs
/// do. [`Filesystem::write_stream`] always uses octet-stream where envd
/// supports it, so only `user`, `gzip`, `metadata` and `request_timeout`
/// matter there.
///
/// `request_timeout` bounds each in-memory upload request;
/// [`Filesystem::write_stream`] has no timeout unless one is set here.
///
/// # Examples
///
/// ```
/// use e2b_client::WriteOptions;
///
/// // Gzip-compressed octet-stream uploads, written as root, tagged with
/// // metadata (envd 0.6.2 or newer).
/// let options = WriteOptions::default()
///     .gzip(true)
///     .user("root")
///     .metadata("team", "m2");
/// # let _ = options;
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOptions {
    user: Option<String>,
    request_timeout: RequestTimeout,
    octet_stream: bool,
    gzip: bool,
    /// Sorted (a `BTreeMap`, unlike Python's insertion-ordered `dict`), so the
    /// `X-Metadata-*` headers always go out in the same order.
    metadata: BTreeMap<String, String>,
    max_concurrency: usize,
}

// Written by hand rather than derived: a derived `Default` would set the cap
// to `usize::default()`, which is 0.
impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            user: None,
            request_timeout: RequestTimeout::default(),
            octet_stream: false,
            gzip: false,
            metadata: BTreeMap::new(),
            max_concurrency: DEFAULT_UPLOAD_CONCURRENCY,
        }
    }
}

impl WriteOptions {
    /// The default options: the sandbox's default user, multipart upload,
    /// no gzip, no metadata, at most [`DEFAULT_UPLOAD_CONCURRENCY`] uploads
    /// in flight and the configured request timeout. The same as
    /// [`WriteOptions::default`].
    ///
    /// # Returns
    ///
    /// The options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Writes as `user` (who will own the files) instead of the sandbox's
    /// default user.
    ///
    /// # Arguments
    ///
    /// * `user` - the user name, e.g. `"root"`.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn user(mut self, user: impl Into<String>) -> Self {
        self.user = Some(user.into());
        self
    }

    /// Bounds each upload request in place of the configured request
    /// timeout; `None`, or a zero duration, for no limit. For
    /// [`Filesystem::write_stream`], which has no timeout by default, it
    /// bounds the whole transfer.
    ///
    /// # Arguments
    ///
    /// * `timeout` - the per-call request timeout.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn request_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.request_timeout = RequestTimeout::set(timeout);
        self
    }

    /// Uploads each file as its own `application/octet-stream` request
    /// instead of one multipart request. Needs envd 0.5.7 or newer; older
    /// envd gets multipart.
    ///
    /// # Arguments
    ///
    /// * `octet_stream` - whether to use octet-stream uploads.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn octet_stream(mut self, octet_stream: bool) -> Self {
        self.octet_stream = octet_stream;
        self
    }

    /// Gzip-compresses each file's body and sends `Content-Encoding: gzip`.
    /// Implies octet-stream, because the encoding applies to the whole
    /// request body. Needs envd 0.5.7 or newer; older envd gets
    /// *uncompressed* multipart, as in the SDKs.
    ///
    /// # Arguments
    ///
    /// * `gzip` - whether to compress uploads.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn gzip(mut self, gzip: bool) -> Self {
        self.gzip = gzip;
        self
    }

    /// How many octet-stream or gzip uploads [`Filesystem::write_files`]
    /// keeps in flight at once; the rest start as earlier ones finish.
    /// Defaults to [`DEFAULT_UPLOAD_CONCURRENCY`] (8). Multipart sends one
    /// request for the whole batch, and [`Filesystem::write_stream`] uploads
    /// one file, so the cap does not limit either.
    ///
    /// # Arguments
    ///
    /// * `max_concurrency` - at least 1. A zero is bad input whatever the
    ///   encoding: [`Filesystem::write_files`] and [`Filesystem::write`]
    ///   fail with [`Error::InvalidArgument`] before any request, multipart
    ///   included (the default encoding, and envd older than 0.5.7).
    ///   [`Filesystem::write_stream`] ignores the value.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn max_concurrency(mut self, max_concurrency: usize) -> Self {
        self.max_concurrency = max_concurrency;
        self
    }

    /// Adds one pair of user metadata, stored on every written file as a
    /// `user.e2b.<key>` extended attribute and reported back in
    /// [`WriteInfo::metadata`] and [`EntryInfo::metadata`]. It is sent as an
    /// `X-Metadata-<key>: <value>` header on every upload request. The key
    /// is lowercased (ASCII only) here, as envd would store it, so setting a
    /// key again replaces its value even when the case differs: the last call
    /// wins.
    ///
    /// The pairs are validated when the write is called, before any request:
    /// a key must be a non-empty HTTP token (ASCII letters, digits and
    /// ``!#$%&'*+-.^_`|~``), a value printable US-ASCII (`0x20..=0x7e`).
    /// Metadata needs envd 0.6.2 or newer.
    ///
    /// # Arguments
    ///
    /// * `key` - the metadata key, e.g. `"team"` (`"Team"` is the same key).
    /// * `value` - its value.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let mut key = key.into();
        // In place, so the `String` is not copied; non-ASCII bytes are left
        // as they are, for validation to reject.
        key.make_ascii_lowercase();
        self.metadata.insert(key, value.into());
        self
    }

    /// The `X-Metadata-*` headers for this upload's metadata, after checking
    /// that `version` supports metadata and that every pair is valid
    /// (`e2b/sandbox/filesystem/filesystem.py:342-373`,
    /// `e2b/sandbox_async/filesystem/filesystem.py:363-367`).
    ///
    /// # Arguments
    ///
    /// * `version` - the sandbox's envd version.
    ///
    /// # Returns
    ///
    /// One header per pair, in key order; empty when no metadata is set (on
    /// any envd version).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for an invalid key or value (checked
    /// first, as in the SDK), or for metadata on envd older than 0.6.2.
    fn metadata_headers(&self, version: EnvdVersion) -> Result<HeaderMap> {
        if self.metadata.is_empty() {
            return Ok(HeaderMap::new());
        }
        let mut headers = HeaderMap::with_capacity(self.metadata.len());
        for (key, value) in &self.metadata {
            let valid_key = !key.is_empty()
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || TOKEN_PUNCTUATION.contains(&byte));
            if !valid_key {
                return Err(Error::InvalidArgument(format!(
                    "invalid metadata key {key:?}: keys must be non-empty and use only HTTP \
                     token characters (letters, digits and !#$%&'*+-.^_`|~)"
                )));
            }
            // `(0x20..=0x7e).contains(&byte)` is Python's `0x20 <= byte <= 0x7e`.
            if !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
                return Err(Error::InvalidArgument(format!(
                    "invalid metadata value for key {key:?}: values must be printable US-ASCII"
                )));
            }
            // Both conversions re-check what was validated above, so their
            // errors cannot occur; they are mapped rather than unwrapped.
            let name = HeaderName::from_bytes(format!("{METADATA_HEADER_PREFIX}{key}").as_bytes())
                .map_err(|err| Error::InvalidArgument(format!("metadata key {key:?}: {err}")))?;
            let value = HeaderValue::from_str(value)
                .map_err(|err| Error::InvalidArgument(format!("metadata key {key:?}: {err}")))?;
            headers.insert(name, value);
        }
        if version < EnvdVersion::FILE_METADATA {
            return Err(Error::InvalidArgument(format!(
                "file metadata needs envd {} or newer; this sandbox runs envd {version}",
                EnvdVersion::FILE_METADATA
            )));
        }
        Ok(headers)
    }
}

/// What happened to a watched entry (`filesystem.EventType`).
///
/// # Examples
///
/// ```no_run
/// use e2b_client::{FilesystemEventType, Sandbox, WatchOptions};
///
/// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
/// let mut watch = sandbox.files().watch_dir("/tmp", &WatchOptions::new()).await?;
/// while let Some(event) = watch.next_event().await? {
///     if event.event_type == FilesystemEventType::Create {
///         println!("created {}", event.name);
///     }
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FilesystemEventType {
    /// The entry was created.
    Create,
    /// The entry was written to.
    Write,
    /// The entry was removed.
    Remove,
    /// The entry was renamed.
    Rename,
    /// The entry's permissions changed.
    Chmod,
}

impl FilesystemEventType {
    /// Maps the proto enum, by name or number, to an event type.
    ///
    /// # Arguments
    ///
    /// * `value` - the `type` field of a `filesystem.FilesystemEvent`.
    ///
    /// # Returns
    ///
    /// The event type, or `None` for `EVENT_TYPE_UNSPECIFIED`, a missing
    /// type or one this crate does not know: the SDKs drop such events
    /// (`e2b/sandbox/filesystem/watch_handle.py:36-46`).
    fn from_wire(value: Option<&EnumValue>) -> Option<Self> {
        // `value?` returns `None` from the function when there is no type,
        // like an early `if value is None: return None` in Python.
        match value? {
            EnumValue::Name(name) => match name.as_str() {
                "EVENT_TYPE_CREATE" => Some(Self::Create),
                "EVENT_TYPE_WRITE" => Some(Self::Write),
                "EVENT_TYPE_REMOVE" => Some(Self::Remove),
                "EVENT_TYPE_RENAME" => Some(Self::Rename),
                "EVENT_TYPE_CHMOD" => Some(Self::Chmod),
                _ => None,
            },
            EnumValue::Number(1) => Some(Self::Create),
            EnumValue::Number(2) => Some(Self::Write),
            EnumValue::Number(3) => Some(Self::Remove),
            EnumValue::Number(4) => Some(Self::Rename),
            EnumValue::Number(5) => Some(Self::Chmod),
            EnumValue::Number(_) => None,
        }
    }
}

/// One change in a watched directory (`filesystem.FilesystemEvent`).
///
/// # Examples
///
/// ```no_run
/// use e2b_client::{Sandbox, WatchOptions};
///
/// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
/// let options = WatchOptions::new().recursive(true).include_entry(true);
/// let mut watch = sandbox.files().watch_dir("/home/user", &options).await?;
/// if let Some(event) = watch.next_event().await? {
///     println!("{:?} {} {:?}", event.event_type, event.name, event.entry.map(|e| e.size));
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FilesystemEvent {
    /// The entry's path relative to the watched directory.
    pub name: String,
    /// What happened.
    pub event_type: FilesystemEventType,
    /// The entry's info, when the watch asked for it with
    /// [`WatchOptions::include_entry`] and envd had it. Often `None` for
    /// removals and renames away, where the entry no longer exists.
    pub entry: Option<EntryInfo>,
}

/// Options for [`Filesystem::watch_dir`].
///
/// # Examples
///
/// ```
/// use std::time::Duration;
/// use e2b_client::WatchOptions;
///
/// let options = WatchOptions::default()
///     .recursive(true)
///     .include_entry(true)
///     .user("root")
///     .timeout(Some(Duration::from_secs(300)));
/// # let _ = options;
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchOptions {
    recursive: bool,
    include_entry: bool,
    allow_network_mounts: bool,
    user: Option<String>,
    timeout: Option<Duration>,
    request_timeout: RequestTimeout,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            recursive: false,
            include_entry: false,
            allow_network_mounts: false,
            user: None,
            timeout: Some(DEFAULT_WATCH_TIMEOUT),
            request_timeout: RequestTimeout::default(),
        }
    }
}

impl WatchOptions {
    /// The default options: not recursive, no entries in events, no
    /// network mounts, the sandbox's default user, the
    /// [`DEFAULT_WATCH_TIMEOUT`] deadline and the configured request
    /// timeout. The same as [`WatchOptions::default`].
    ///
    /// # Returns
    ///
    /// The options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Also watches subdirectories. Needs envd 0.1.4 or newer.
    ///
    /// # Arguments
    ///
    /// * `recursive` - whether to watch the whole tree.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn recursive(mut self, recursive: bool) -> Self {
        self.recursive = recursive;
        self
    }

    /// Asks envd to attach the entry's info to each event, when it has it.
    /// Needs envd 0.6.3 or newer.
    ///
    /// # Arguments
    ///
    /// * `include_entry` - whether events carry [`FilesystemEvent::entry`].
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn include_entry(mut self, include_entry: bool) -> Self {
        self.include_entry = include_entry;
        self
    }

    /// Allows watching a directory on a network mount (NFS, CIFS, SMB,
    /// FUSE), which envd refuses by default. Events there may be unreliable
    /// or missing. Needs envd 0.6.4 or newer.
    ///
    /// # Arguments
    ///
    /// * `allow_network_mounts` - whether network mounts may be watched.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn allow_network_mounts(mut self, allow_network_mounts: bool) -> Self {
        self.allow_network_mounts = allow_network_mounts;
        self
    }

    /// Watches as `user` instead of the sandbox's default user.
    ///
    /// # Arguments
    ///
    /// * `user` - the user name, e.g. `"root"`.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn user(mut self, user: impl Into<String>) -> Self {
        self.user = Some(user.into());
        self
    }

    /// Bounds the whole watch; `None`, or a zero duration (the SDK's
    /// `timeout=0`), for no limit. Defaults to [`DEFAULT_WATCH_TIMEOUT`]
    /// (60 s), as in the SDKs. The deadline counts from when the watch opens,
    /// not from the last event.
    ///
    /// # Arguments
    ///
    /// * `timeout` - the stream deadline.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = no_limit_if_zero(timeout);
        self
    }

    /// Bounds how long the watch may take to open (envd's start event) in
    /// place of the configured request timeout; `None`, or a zero duration,
    /// for no limit. The watch itself is bounded by
    /// [`timeout`](Self::timeout).
    ///
    /// # Arguments
    ///
    /// * `timeout` - the per-call request timeout.
    ///
    /// # Returns
    ///
    /// The options, for chaining.
    #[must_use]
    pub fn request_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.request_timeout = RequestTimeout::set(timeout);
        self
    }

    /// Refuses an option the sandbox's envd is too old for, as the SDKs do
    /// before sending anything
    /// (`e2b/sandbox_async/filesystem/filesystem.py:705-721`).
    ///
    /// # Arguments
    ///
    /// * `version` - the sandbox's envd version.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] naming the first option that needs a newer
    /// envd.
    fn check_supported(&self, version: EnvdVersion) -> Result<()> {
        let gates = [
            (
                self.recursive,
                EnvdVersion::RECURSIVE_WATCH,
                "recursive watching",
            ),
            (
                self.include_entry,
                EnvdVersion::FS_EVENT_ENTRY_INFO,
                "entry info on watch events",
            ),
            (
                self.allow_network_mounts,
                EnvdVersion::WATCH_NETWORK_MOUNTS,
                "watching network mounts",
            ),
        ];
        // `find` stops at the first gate that fails, like Python's
        // `next((g for g in gates if ...), None)`.
        match gates
            .into_iter()
            .find(|&(wanted, needs, _)| wanted && version < needs)
        {
            Some((_, needs, what)) => Err(Error::InvalidArgument(format!(
                "{what} needs envd {needs} or newer; this sandbox runs envd {version}"
            ))),
            None => Ok(()),
        }
    }
}

/// An open directory watch. Pull events with
/// [`next_event`](Self::next_event); drop the handle to stop watching.
///
/// Python note: there are no `on_event`/`on_exit` callbacks. Loop with
/// `while let Some(event) = watch.next_event().await? { ... }`, and dropping
/// the handle (letting it go out of scope) is the SDK's `stop()`: it closes
/// the HTTP stream, which ends the watch in envd.
///
/// # Examples
///
/// ```no_run
/// use e2b_client::{Sandbox, WatchOptions, WriteOptions};
///
/// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
/// let mut watch = sandbox.files().watch_dir("/tmp", &WatchOptions::new()).await?;
/// sandbox.files().write("/tmp/new.txt", "x", &WriteOptions::new()).await?;
/// let event = watch.next_event().await?.expect("an event before the deadline");
/// println!("{:?} {}", event.event_type, event.name);
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct WatchHandle {
    stream: ConnectStream<WatchDirResponse>,
}

impl WatchHandle {
    /// Waits for the next filesystem event. Keepalives, unspecified event
    /// types and types this crate does not know are skipped.
    ///
    /// # Returns
    ///
    /// `Some(event)` per change, `None` once envd ends the watch cleanly.
    ///
    /// # Errors
    ///
    /// [`Error::Timeout`] when the watch timeout passes, [`Error::Rpc`] if
    /// envd ends the watch with an error, [`Error::Protocol`],
    /// [`Error::Decode`] or [`Error::Transport`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn demo(sandbox: e2b_client::Sandbox) -> e2b_client::Result<()> {
    /// use e2b_client::{FilesystemEventType, WatchOptions};
    ///
    /// let mut watch = sandbox.files().watch_dir("/tmp", &WatchOptions::default()).await?;
    /// let mut created = Vec::new();
    /// while let Some(event) = watch.next_event().await? {
    ///     if event.event_type == FilesystemEventType::Create {
    ///         created.push(event.name);
    ///     }
    /// }
    /// # let _ = created;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn next_event(&mut self) -> Result<Option<FilesystemEvent>> {
        while let Some(response) = self.stream.next().await? {
            // `let ... else { continue }` skips responses that are not a
            // filesystem event (keepalives) or carry an unknown type.
            let Some(event) = response.filesystem else {
                continue;
            };
            let Some(event_type) = FilesystemEventType::from_wire(event.event_type.as_ref()) else {
                continue;
            };
            return Ok(Some(FilesystemEvent {
                name: event.name,
                event_type,
                entry: event.entry.map(EntryInfo::from),
            }));
        }
        Ok(None)
    }
}

/// A file being downloaded, from [`Filesystem::read_stream`].
///
/// Python note: this is the SDK's `read(format="stream")` iterator. Pull
/// chunks with `while let Some(chunk) = stream.next_chunk().await? { ... }`;
/// dropping the stream (letting it go out of scope) closes the connection.
///
/// # Examples
///
/// ```no_run
/// use e2b_client::{FileOptions, Sandbox};
///
/// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
/// let mut download = sandbox.files().read_stream("/var/log/big.log", &FileOptions::new()).await?;
/// let mut total = 0;
/// while let Some(chunk) = download.next_chunk().await? {
///     total += chunk.len();
/// }
/// println!("{total} bytes");
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct FileStream {
    response: reqwest::Response,
}

impl FileStream {
    /// Waits for the next chunk of the file. Chunk sizes are whatever the
    /// connection delivers; only their concatenation is meaningful.
    ///
    /// # Returns
    ///
    /// `Some(chunk)` until the file ends, then `None`.
    ///
    /// # Errors
    ///
    /// [`Error::Transport`] if the connection fails mid-file.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use e2b_client::FileOptions;
    ///
    /// # async fn demo(sandbox: e2b_client::Sandbox) -> e2b_client::Result<()> {
    /// let files = sandbox.files();
    /// let mut stream = files.read_stream("/home/user/big.log", &FileOptions::default()).await?;
    /// let mut total = 0;
    /// while let Some(chunk) = stream.next_chunk().await? {
    ///     total += chunk.len();
    /// }
    /// # let _ = total;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn next_chunk(&mut self) -> Result<Option<Bytes>> {
        self.response.chunk().await.map_err(Error::transport)
    }
}

/// The filesystem service of one sandbox. Get it from
/// [`crate::Sandbox::files`].
///
/// Every method takes an options value with the sandbox user to act as
/// (which also decides how relative paths resolve; unset uses the sandbox
/// default) and a per-call request timeout ([`FileOptions`],
/// [`ListOptions`], [`WriteOptions`], [`WatchOptions`]).
///
/// # Examples
///
/// ```no_run
/// use e2b_client::{FileOptions, Sandbox, WriteOptions};
///
/// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
/// let files = sandbox.files();
/// files.write("/tmp/greeting.txt", "hello", &WriteOptions::new()).await?;
/// assert_eq!(files.read_to_string("/tmp/greeting.txt", &FileOptions::new()).await?, "hello");
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Filesystem {
    envd: Arc<EnvdClient>,
}

impl Filesystem {
    pub(crate) fn new(envd: Arc<EnvdClient>) -> Self {
        Self { envd }
    }

    /// The `/files` query for a read: `path`, plus `username` when a user
    /// applies.
    fn file_query<'a>(&self, path: &'a str, user: Option<&'a str>) -> Vec<(&'static str, &'a str)> {
        self.upload_query(Some(path), user)
    }

    /// The `/files` query for an upload: `path` when given (a multipart
    /// upload of several files has none), plus `username` when a user
    /// applies.
    ///
    /// # Arguments
    ///
    /// * `path` - the target path, if the request names one.
    /// * `user` - the caller's user, resolved with `effective_user`.
    ///
    /// # Returns
    ///
    /// The query pairs, borrowed from the arguments.
    fn upload_query<'a>(
        &self,
        path: Option<&'a str>,
        user: Option<&'a str>,
    ) -> Vec<(&'static str, &'a str)> {
        let mut query = Vec::with_capacity(2);
        // `extend` with an `Option` adds its value when it is `Some`, like
        // appending only when the value is not `None` in Python.
        query.extend(path.map(|path| ("path", path)));
        query.extend(
            self.envd
                .effective_user(user)
                .map(|user| ("username", user)),
        );
        query
    }

    /// Whether an upload with `options` goes as octet-stream: asked for
    /// (gzip implies it) and supported by this sandbox's envd
    /// (`e2b/sandbox_async/filesystem/filesystem.py:369-384`).
    fn uses_octet_stream(&self, options: &WriteOptions) -> bool {
        (options.octet_stream || options.gzip)
            && self.envd.version() >= EnvdVersion::OCTET_STREAM_UPLOAD
    }

    /// Uploads one file as an `application/octet-stream` body
    /// (`POST /files?path=<p>`), with `Content-Encoding: gzip` when
    /// `options.gzip` is set (the caller compresses `body`), and the
    /// `X-Metadata-*` headers.
    ///
    /// # Arguments
    ///
    /// * `path` - where to write.
    /// * `body` - the request body.
    /// * `options` - user and gzip.
    /// * `metadata` - the validated `X-Metadata-*` headers, from
    ///   `WriteOptions::metadata_headers`.
    /// * `timeout` - the whole-request deadline, or `None` for none.
    ///
    /// # Returns
    ///
    /// What envd reports about the written file.
    ///
    /// # Errors
    ///
    /// As [`Filesystem::write`].
    async fn post_octet_stream(
        &self,
        path: &str,
        body: reqwest::Body,
        options: &WriteOptions,
        metadata: &HeaderMap,
        timeout: Option<Duration>,
    ) -> Result<Vec<WriteInfo>> {
        // `HeaderMap::clone` copies a few small headers, once per request.
        let mut request = self
            .envd
            .http_request_with_timeout(Method::POST, FILES_ROUTE, timeout)
            .query(&self.upload_query(Some(path), options.user.as_deref()))
            .headers(metadata.clone())
            .header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
        if options.gzip {
            request = request.header(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        }
        written_entries(request.body(body).send().await.map_err(Error::transport)?).await
    }

    /// Uploads a multipart form of `file` parts (`POST /files`), with the
    /// `X-Metadata-*` headers, which apply to every file in the form.
    ///
    /// # Arguments
    ///
    /// * `form` - the parts, each named `file` with the target path as its
    ///   filename.
    /// * `path` - the `path` query, sent only for a single-file upload.
    /// * `options` - the user.
    /// * `metadata` - the validated `X-Metadata-*` headers, from
    ///   `WriteOptions::metadata_headers`.
    /// * `timeout` - the whole-request deadline, or `None` for none.
    ///
    /// # Returns
    ///
    /// What envd reports about each written file.
    ///
    /// # Errors
    ///
    /// As [`Filesystem::write`].
    async fn post_multipart(
        &self,
        form: Form,
        path: Option<&str>,
        options: &WriteOptions,
        metadata: &HeaderMap,
        timeout: Option<Duration>,
    ) -> Result<Vec<WriteInfo>> {
        let response = self
            .envd
            .http_request_with_timeout(Method::POST, FILES_ROUTE, timeout)
            .query(&self.upload_query(path, options.user.as_deref()))
            .headers(metadata.clone())
            .multipart(form)
            .send()
            .await
            .map_err(Error::transport)?;
        written_entries(response).await
    }

    /// Downloads a file (`GET /files?path=...`).
    ///
    /// # Arguments
    ///
    /// * `path` - the file to read.
    /// * `options` - the user and the request timeout.
    ///
    /// # Returns
    ///
    /// The file's bytes.
    ///
    /// # Errors
    ///
    /// [`Error::Envd`] (404 when the file does not exist), or
    /// [`Error::Transport`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use e2b_client::{FileOptions, Sandbox};
    ///
    /// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
    /// let bytes = sandbox.files().read("/bin/true", &FileOptions::new().user("root")).await?;
    /// assert_eq!(&bytes[..4], b"\x7fELF");
    /// # Ok(())
    /// # }
    /// ```
    pub async fn read(&self, path: &str, options: &FileOptions) -> Result<Bytes> {
        let response = self
            .envd
            .http_request(Method::GET, FILES_ROUTE, options.request_timeout)
            .query(&self.file_query(path, options.user.as_deref()))
            .send()
            .await
            .map_err(Error::transport)?;
        if !response.status().is_success() {
            return Err(envd_http_error(response).await);
        }
        response.bytes().await.map_err(Error::transport)
    }

    /// Downloads a file and decodes it as UTF-8, replacing invalid sequences.
    ///
    /// # Arguments
    ///
    /// * `path` - the file to read.
    /// * `options` - the user and the request timeout.
    ///
    /// # Returns
    ///
    /// The file's text.
    ///
    /// # Errors
    ///
    /// As [`Filesystem::read`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::time::Duration;
    ///
    /// use e2b_client::{FileOptions, Sandbox};
    ///
    /// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
    /// let options = FileOptions::new().request_timeout(Some(Duration::from_secs(5)));
    /// let hostname = sandbox.files().read_to_string("/etc/hostname", &options).await?;
    /// println!("{}", hostname.trim());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn read_to_string(&self, path: &str, options: &FileOptions) -> Result<String> {
        let bytes = self.read(path, options).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Downloads a file as a stream of chunks (`GET /files?path=...`),
    /// without holding the whole file in memory.
    ///
    /// No timeout applies by default, including the wait for envd's response
    /// headers, because a deadline would cut off any download that outlasts
    /// it; this is the SDK's default. A server that accepts the connection
    /// and never answers therefore hangs this call. Set
    /// [`FileOptions::request_timeout`] to bound the whole download, or wrap
    /// this call and [`FileStream::next_chunk`] in `tokio::time::timeout`.
    ///
    /// # Arguments
    ///
    /// * `path` - the file to read.
    /// * `options` - the user and the request timeout.
    ///
    /// # Returns
    ///
    /// A [`FileStream`] positioned at the start of the file. envd's status
    /// is checked here, so a missing file fails this call, not the first
    /// chunk.
    ///
    /// # Errors
    ///
    /// [`Error::Envd`] (404 when the file does not exist), or
    /// [`Error::Transport`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use e2b_client::{FileOptions, Sandbox};
    ///
    /// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
    /// let mut stream = sandbox.files().read_stream("/tmp/big.bin", &FileOptions::new()).await?;
    /// while let Some(chunk) = stream.next_chunk().await? {
    ///     println!("{} bytes", chunk.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn read_stream(&self, path: &str, options: &FileOptions) -> Result<FileStream> {
        // No timeout unless the caller set one: `resolve(None)`.
        let timeout = options.request_timeout.resolve(None);
        let response = self
            .envd
            .http_request_with_timeout(Method::GET, FILES_ROUTE, timeout)
            .query(&self.file_query(path, options.user.as_deref()))
            .send()
            .await
            .map_err(Error::transport)?;
        if !response.status().is_success() {
            return Err(envd_http_error(response).await);
        }
        Ok(FileStream { response })
    }

    /// Uploads a file, creating parent directories and overwriting any
    /// existing file (`POST /files?path=...`, multipart field `file`, the SDKs'
    /// default upload encoding: JS `dist/index.js:2226-2249`). It is a
    /// one-entry [`Filesystem::write_files`] with `options`, so octet-stream,
    /// gzip and metadata apply to it too.
    ///
    /// # Arguments
    ///
    /// * `path` - where to write.
    /// * `data` - the content (`&'static str`, `String`, `Vec<u8>`, `Bytes`...).
    /// * `options` - the user, encoding, metadata and request timeout.
    ///
    /// # Returns
    ///
    /// What envd reports about the written file.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for invalid metadata (see
    /// [`WriteOptions::metadata`]) or a zero
    /// [`WriteOptions::max_concurrency`], [`Error::Envd`] for a non-2xx answer,
    /// [`Error::Protocol`] if envd reports no written file, [`Error::Decode`]
    /// or [`Error::Transport`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use e2b_client::{Sandbox, WriteOptions};
    ///
    /// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
    /// let options = WriteOptions::new().user("root");
    /// sandbox.files().write("/etc/motd", "welcome\n", &options).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn write(
        &self,
        path: &str,
        data: impl Into<Bytes>,
        options: &WriteOptions,
    ) -> Result<WriteInfo> {
        self.write_files(&[WriteEntry::new(path, data)], options)
            .await?
            .into_iter()
            .next()
            .ok_or_else(no_written_file)
    }

    /// Writes several files (`POST /files`), creating parent directories and
    /// overwriting existing files.
    ///
    /// Multipart (the default) sends all files in one request, with the
    /// `path` query only when there is exactly one file. Octet-stream and
    /// gzip send one request per file, concurrently; on envd older than
    /// 0.5.7 they fall back to uncompressed multipart. Every request is
    /// bounded by the request timeout ([`WriteOptions::request_timeout`],
    /// else the configured one).
    ///
    /// The octet-stream requests run concurrently, at most
    /// [`WriteOptions::max_concurrency`] at a time (8 by default), where the
    /// SDK's `asyncio.gather` starts them all at once. Results come back in
    /// the order of `entries` whatever order the uploads finish in.
    ///
    /// # Arguments
    ///
    /// * `entries` - the files.
    /// * `options` - user, encoding, metadata, request timeout and upload
    ///   concurrency.
    ///
    /// # Returns
    ///
    /// What envd reports about each written file, in envd's order (for
    /// octet-stream, the order of `entries`). An empty `entries` returns an
    /// empty list without a request (and without checking the metadata, as
    /// in the SDK, or the concurrency cap).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for invalid metadata, or metadata on envd
    /// older than 0.6.2, before any request is sent (see
    /// [`WriteOptions::metadata`]). [`Error::InvalidArgument`] for a zero
    /// [`WriteOptions::max_concurrency`], before any request. Otherwise as
    /// [`Filesystem::write`]. With
    /// octet-stream, the first failing
    /// upload's error is returned, and the other uploads are dropped
    /// (cancelled) where still running.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use e2b_client::{Sandbox, WriteEntry, WriteOptions};
    ///
    /// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
    /// let entries = [
    ///     WriteEntry::new("/home/user/a.txt", "alpha"),
    ///     WriteEntry::new("/home/user/sub/b.txt", "beta"),
    /// ];
    /// let written = sandbox.files().write_files(&entries, &WriteOptions::default()).await?;
    /// assert_eq!(written.len(), 2);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn write_files(
        &self,
        entries: &[WriteEntry],
        options: &WriteOptions,
    ) -> Result<Vec<WriteInfo>> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let metadata = options.metadata_headers(self.envd.version())?;
        if options.max_concurrency == 0 {
            return Err(Error::InvalidArgument(
                "max_concurrency should be at least 1".into(),
            ));
        }
        let timeout = self.envd.timeout_for(options.request_timeout);
        if self.uses_octet_stream(options) {
            // `Bytes::clone` is a reference-count bump, not a copy of the data.
            // `stream::iter` yields one not-yet-started upload per entry, and
            // `try_buffer_unordered(n)` runs at most `n` of them at once, like a
            // bounded `asyncio.gather`. It yields each result as it finishes,
            // so an error surfaces at once even while an earlier entry is
            // still uploading (`try_buffered` would hold it back until every
            // earlier entry answered). `try_for_each` stops at the first error
            // and drops the stream, which cancels the uploads still in flight;
            // each result is stored at its entry's index to keep entry order.
            // Map owned indices: with `entries.iter().enumerate()`, the map
            // closure takes a borrowed WriteEntry and rustc cannot prove it
            // works for every borrow lifetime when checking that the async
            // write is Send (rust-lang/rust#64552). Borrowing inside the
            // closure keeps upload preparation lazy without that bound.
            let uploads = futures_util::stream::iter((0..entries.len()).map(|index| {
                let entry = &entries[index];
                let body = if options.gzip {
                    gzip_body(std::io::Cursor::new(entry.data.clone()))
                } else {
                    reqwest::Body::from(entry.data.clone())
                };
                let upload = self.post_octet_stream(&entry.path, body, options, &metadata, timeout);
                // The stream must yield `Result<future, error>`; `map_ok` tags
                // the upload's answer with its entry index. `move` copies
                // `index` (a `usize`) into the closure.
                Ok(upload.map_ok(move |infos| (index, infos)))
            }));
            // `Vec::new` does not allocate, so this costs one slot per entry.
            let mut written: Vec<Vec<WriteInfo>> = std::iter::repeat_with(Vec::new)
                .take(entries.len())
                .collect();
            uploads
                .try_buffer_unordered(options.max_concurrency)
                .try_for_each(|(index, infos)| {
                    written[index] = infos;
                    std::future::ready(Ok(()))
                })
                .await?;
            return Ok(written.into_iter().flatten().collect());
        }
        let form = entries.iter().fold(Form::new(), |form, entry| {
            // `u64::try_from` cannot fail for an in-memory buffer on 64-bit targets.
            let length = u64::try_from(entry.data.len()).unwrap_or(u64::MAX);
            let part =
                Part::stream_with_length(entry.data.clone(), length).file_name(entry.path.clone());
            form.part("file", part)
        });
        // A slice pattern: `[only]` matches a slice of exactly one element.
        let single_path = match entries {
            [only] => Some(only.path.as_str()),
            _ => None,
        };
        self.post_multipart(form, single_path, options, &metadata, timeout)
            .await
    }

    /// Uploads a file from a reader without loading it into memory
    /// (`POST /files?path=...`, `application/octet-stream`), creating parent
    /// directories and overwriting any existing file.
    ///
    /// No request timeout applies unless [`WriteOptions::request_timeout`]
    /// sets one, because a deadline would cut off any transfer that outlasts
    /// it; this matches the SDKs. On envd older than
    /// 0.5.7 the upload falls back to a streamed multipart body, uncompressed,
    /// as in the SDKs.
    ///
    /// # Arguments
    ///
    /// * `path` - where to write.
    /// * `reader` - the content, read to its end (a socket, a byte slice, a
    ///   `tokio::fs::File`...). It must be `Send + 'static` because the HTTP
    ///   client may poll the body on another task, so it cannot borrow local data.
    /// * `options` - user, gzip, metadata and request timeout (`octet_stream`
    ///   is implied).
    ///
    /// # Returns
    ///
    /// What envd reports about the written file.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for invalid metadata, or metadata on envd
    /// older than 0.6.2, before any request is sent and before `reader` is
    /// read. Otherwise as [`Filesystem::write`]; a read error from `reader`
    /// surfaces as [`Error::Transport`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use e2b_client::{Sandbox, WriteOptions};
    ///
    /// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
    /// // Any `AsyncRead` works: a `tokio::fs::File`, a socket, a byte slice.
    /// let data: &'static [u8] = b"a,b\n1,2\n";
    /// let options = WriteOptions::default().gzip(true);
    /// sandbox.files().write_stream("/home/user/data.csv", data, &options).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn write_stream(
        &self,
        path: &str,
        reader: impl AsyncRead + Send + 'static,
        options: &WriteOptions,
    ) -> Result<WriteInfo> {
        let metadata = options.metadata_headers(self.envd.version())?;
        // No timeout unless the caller set one: `resolve(None)`.
        let timeout = options.request_timeout.resolve(None);
        // `BufReader` adds the buffered-read interface (`AsyncBufRead`) the
        // gzip encoder needs; reads still happen only as the body is sent.
        let reader = BufReader::new(reader);
        let written = if self.envd.version() >= EnvdVersion::OCTET_STREAM_UPLOAD {
            let body = if options.gzip {
                gzip_body(reader)
            } else {
                reqwest::Body::wrap_stream(ReaderStream::new(reader))
            };
            self.post_octet_stream(path, body, options, &metadata, timeout)
                .await?
        } else {
            // `Part::stream` has no length, so the part is sent chunked.
            // `post_multipart` reads only the user from `options`, so gzip is
            // dropped on this path, as in the SDKs.
            let body = reqwest::Body::wrap_stream(ReaderStream::new(reader));
            let part = Part::stream(body).file_name(path.to_owned());
            let form = Form::new().part("file", part);
            self.post_multipart(form, Some(path), options, &metadata, timeout)
                .await?
        };
        written.into_iter().next().ok_or_else(no_written_file)
    }

    /// Lists a directory (`ListDir`).
    ///
    /// # Arguments
    ///
    /// * `path` - the directory.
    /// * `options` - the depth (default 1, direct children only), the user
    ///   and the request timeout.
    ///
    /// # Returns
    ///
    /// The entries.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if the depth is 0
    /// (`e2b/sandbox_async/filesystem/filesystem.py:508-509`), [`Error::Rpc`]
    /// (`not_found` for a missing directory), or [`Error::Transport`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use e2b_client::{ListOptions, Sandbox};
    ///
    /// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
    /// // Two levels deep: the directory's entries and theirs.
    /// let entries = sandbox.files().list("/home/user", &ListOptions::new().depth(2)).await?;
    /// for entry in entries {
    ///     println!("{}", entry.path);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn list(&self, path: &str, options: &ListOptions) -> Result<Vec<EntryInfo>> {
        if options.depth == 0 {
            return Err(Error::InvalidArgument("depth should be at least 1".into()));
        }
        let response: ListDirResponse = self
            .envd
            .unary(
                filesystem_pb::SERVICE,
                "ListDir",
                &ListDirRequest {
                    path,
                    depth: options.depth,
                },
                self.envd.user_headers(options.file.user.as_deref())?,
                options.file.request_timeout,
            )
            .await?;
        Ok(response.entries.into_iter().map(EntryInfo::from).collect())
    }

    /// Gets metadata about a path (`Stat`).
    ///
    /// # Arguments
    ///
    /// * `path` - the path.
    /// * `options` - the user and the request timeout.
    ///
    /// # Returns
    ///
    /// The entry.
    ///
    /// # Errors
    ///
    /// [`Error::Rpc`] (`not_found` for a missing path), [`Error::Protocol`]
    /// if envd returns no entry, or [`Error::Transport`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use e2b_client::{FileOptions, FileType, Sandbox};
    ///
    /// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
    /// let info = sandbox.files().get_info("/home/user", &FileOptions::new()).await?;
    /// assert_eq!(info.file_type, FileType::Directory);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_info(&self, path: &str, options: &FileOptions) -> Result<EntryInfo> {
        let response: EntryResponse = self
            .envd
            .unary(
                filesystem_pb::SERVICE,
                "Stat",
                &PathRequest { path },
                self.envd.user_headers(options.user.as_deref())?,
                options.request_timeout,
            )
            .await?;
        entry_of(response)
    }

    /// Whether a path exists.
    ///
    /// # Arguments
    ///
    /// * `path` - the path.
    /// * `options` - the user and the request timeout.
    ///
    /// # Returns
    ///
    /// `true` if it exists.
    ///
    /// # Errors
    ///
    /// Errors of [`Filesystem::get_info`] other than `not_found`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use e2b_client::{FileOptions, Sandbox};
    ///
    /// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
    /// if !sandbox.files().exists("/home/user/.cache", &FileOptions::new()).await? {
    ///     println!("no cache yet");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn exists(&self, path: &str, options: &FileOptions) -> Result<bool> {
        match self.get_info(path, options).await {
            Ok(_) => Ok(true),
            Err(Error::Rpc {
                code: ConnectCode::NotFound,
                ..
            }) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Creates a directory and any missing parents (`MakeDir`).
    ///
    /// # Arguments
    ///
    /// * `path` - the directory to create.
    /// * `options` - the user and the request timeout.
    ///
    /// # Returns
    ///
    /// `true` if it was created, `false` if it already existed
    /// (`e2b/sandbox_async/filesystem/filesystem.py:663-676`).
    ///
    /// # Errors
    ///
    /// [`Error::Rpc`] other than `already_exists`, or [`Error::Transport`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use e2b_client::{FileOptions, Sandbox};
    ///
    /// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
    /// let created = sandbox.files().make_dir("/home/user/out/logs", &FileOptions::new()).await?;
    /// println!("created now: {created}");
    /// # Ok(())
    /// # }
    /// ```
    pub async fn make_dir(&self, path: &str, options: &FileOptions) -> Result<bool> {
        let result: Result<EntryResponse> = self
            .envd
            .unary(
                filesystem_pb::SERVICE,
                "MakeDir",
                &PathRequest { path },
                self.envd.user_headers(options.user.as_deref())?,
                options.request_timeout,
            )
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(Error::Rpc {
                code: ConnectCode::AlreadyExists,
                ..
            }) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Moves or renames a file or directory (`Move`).
    ///
    /// # Arguments
    ///
    /// * `source` - the current path.
    /// * `destination` - the new path.
    /// * `options` - the user and the request timeout.
    ///
    /// # Returns
    ///
    /// The entry at its new path.
    ///
    /// # Errors
    ///
    /// [`Error::Rpc`] (`not_found` for a missing source), [`Error::Protocol`]
    /// if envd returns no entry, or [`Error::Transport`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use e2b_client::{FileOptions, Sandbox};
    ///
    /// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
    /// let moved = sandbox
    ///     .files()
    ///     .rename("/tmp/report.txt", "/home/user/report.txt", &FileOptions::new())
    ///     .await?;
    /// assert_eq!(moved.path, "/home/user/report.txt");
    /// # Ok(())
    /// # }
    /// ```
    pub async fn rename(
        &self,
        source: &str,
        destination: &str,
        options: &FileOptions,
    ) -> Result<EntryInfo> {
        let response: EntryResponse = self
            .envd
            .unary(
                filesystem_pb::SERVICE,
                "Move",
                &MoveRequest {
                    source,
                    destination,
                },
                self.envd.user_headers(options.user.as_deref())?,
                options.request_timeout,
            )
            .await?;
        entry_of(response)
    }

    /// Removes a file or directory (recursively) (`Remove`).
    ///
    /// # Arguments
    ///
    /// * `path` - the path to remove.
    /// * `options` - the user and the request timeout.
    ///
    /// # Errors
    ///
    /// [`Error::Rpc`] (`not_found` for a missing path) or [`Error::Transport`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use e2b_client::{FileOptions, Sandbox};
    ///
    /// # async fn demo(sandbox: Sandbox) -> e2b_client::Result<()> {
    /// // Removes a file, or a directory with everything in it.
    /// sandbox.files().remove("/tmp/scratch", &FileOptions::new()).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn remove(&self, path: &str, options: &FileOptions) -> Result<()> {
        let _: Empty = self
            .envd
            .unary(
                filesystem_pb::SERVICE,
                "Remove",
                &PathRequest { path },
                self.envd.user_headers(options.user.as_deref())?,
                options.request_timeout,
            )
            .await?;
        Ok(())
    }

    /// Watches a directory for changes (`WatchDir`).
    ///
    /// The watch is open once envd confirms it with a start event, awaited
    /// within the request timeout ([`WatchOptions::request_timeout`], else
    /// the configured one). It then lasts until the handle is
    /// dropped or the watch timeout of `options` passes. Version gates are
    /// checked first, so an option the sandbox's envd is too old for sends
    /// nothing.
    ///
    /// # Arguments
    ///
    /// * `path` - the directory to watch.
    /// * `options` - recursion, entry info, network mounts, user, timeout and
    ///   request timeout.
    ///
    /// # Returns
    ///
    /// A [`WatchHandle`] to pull events from.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when an option needs a newer envd (nothing
    /// is sent), [`Error::Timeout`] if the watch does not open within the
    /// request timeout, [`Error::Protocol`] if it does not open with a start
    /// event, [`Error::Rpc`] (`not_found` for a missing directory) or
    /// [`Error::Transport`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn demo(sandbox: e2b_client::Sandbox) -> e2b_client::Result<()> {
    /// use e2b_client::{WatchOptions, WriteOptions};
    ///
    /// let files = sandbox.files();
    /// let mut watch = files.watch_dir("/tmp", &WatchOptions::default().recursive(true)).await?;
    /// files.write("/tmp/new.txt", "x", &WriteOptions::default()).await?;
    /// let first = watch.next_event().await?;
    /// # let _ = first;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn watch_dir(&self, path: &str, options: &WatchOptions) -> Result<WatchHandle> {
        options.check_supported(self.envd.version())?;
        let request = WatchDirRequest {
            path,
            recursive: options.recursive,
            include_entry: options.include_entry,
            allow_network_mounts: options.allow_network_mounts,
        };
        let mut headers = self.envd.user_headers(options.user.as_deref())?;
        headers.extend(keepalive_headers());
        let stream = self
            .envd
            .within_request_timeout(options.request_timeout, async {
                let mut stream: ConnectStream<WatchDirResponse> = self
                    .envd
                    .server_stream(
                        filesystem_pb::SERVICE,
                        "WatchDir",
                        &request,
                        headers,
                        options.timeout,
                    )
                    .await?;
                match stream.next().await? {
                    Some(WatchDirResponse { start: Some(_), .. }) => Ok(stream),
                    _ => Err(Error::Protocol(
                        "WatchDir stream did not open with a start event".into(),
                    )),
                }
            })
            .await?;
        Ok(WatchHandle { stream })
    }
}

/// The error for an upload answer that lists no written file
/// (`e2b/sandbox_async/filesystem/filesystem.py:424-428`).
fn no_written_file() -> Error {
    Error::Protocol("envd reported no written file".into())
}

/// Reads an upload response: the JSON array of written entries.
///
/// # Arguments
///
/// * `response` - envd's answer to a `POST /files`.
///
/// # Returns
///
/// One [`WriteInfo`] per entry, in envd's order.
///
/// # Errors
///
/// [`Error::Envd`] for a non-2xx status, [`Error::Protocol`] for an empty
/// array, [`Error::Decode`] or [`Error::Transport`].
async fn written_entries(response: reqwest::Response) -> Result<Vec<WriteInfo>> {
    if !response.status().is_success() {
        return Err(envd_http_error(response).await);
    }
    let body = response.bytes().await.map_err(Error::transport)?;
    let entries: Vec<UploadedEntry> = serde_json::from_slice(&body)?;
    if entries.is_empty() {
        return Err(no_written_file());
    }
    Ok(entries.into_iter().map(WriteInfo::from).collect())
}

/// A request body that gzip-compresses `source` as it is sent, so the
/// compressed data is never held whole in memory.
///
/// # Arguments
///
/// * `source` - the plain bytes, as a buffered async reader. It must be
///   `Send + 'static` because reqwest may poll the body on another task.
///
/// # Returns
///
/// A streamed body (sent with chunked transfer encoding).
fn gzip_body(source: impl AsyncBufRead + Send + 'static) -> reqwest::Body {
    reqwest::Body::wrap_stream(ReaderStream::new(GzipEncoder::new(source)))
}

fn entry_of(response: EntryResponse) -> Result<EntryInfo> {
    response
        .entry
        .map(EntryInfo::from)
        .ok_or_else(|| Error::Protocol("envd returned no entry".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_type_mapping() {
        let name = |raw: &str| FileType::from_wire(Some(&EnumValue::Name(raw.into())));
        assert_eq!(name("FILE_TYPE_FILE"), FileType::File);
        assert_eq!(name("dir"), FileType::Directory);
        assert_eq!(name("FILE_TYPE_SYMLINK"), FileType::Symlink);
        assert_eq!(name("FILE_TYPE_UNSPECIFIED"), FileType::Unknown);
        assert_eq!(
            FileType::from_wire(Some(&EnumValue::Number(2))),
            FileType::Directory
        );
        assert_eq!(FileType::from_wire(None), FileType::Unknown);
    }

    #[test]
    fn event_type_mapping_drops_unspecified_and_unknown() {
        let name = |raw: &str| FilesystemEventType::from_wire(Some(&EnumValue::Name(raw.into())));
        let number = |raw: i64| FilesystemEventType::from_wire(Some(&EnumValue::Number(raw)));
        let all = [
            FilesystemEventType::Create,
            FilesystemEventType::Write,
            FilesystemEventType::Remove,
            FilesystemEventType::Rename,
            FilesystemEventType::Chmod,
        ];
        let names = [
            "EVENT_TYPE_CREATE",
            "EVENT_TYPE_WRITE",
            "EVENT_TYPE_REMOVE",
            "EVENT_TYPE_RENAME",
            "EVENT_TYPE_CHMOD",
        ];
        // `zip` pairs the two arrays element by element, like Python's `zip`;
        // the proto numbers are 1 to 5 in the same order.
        for ((expected, raw), wire_number) in all.into_iter().zip(names).zip(1..) {
            assert_eq!(name(raw), Some(expected), "{raw}");
            assert_eq!(number(wire_number), Some(expected), "{wire_number}");
        }
        assert_eq!(name("EVENT_TYPE_UNSPECIFIED"), None);
        assert_eq!(name("EVENT_TYPE_SOMETHING_NEW"), None);
        assert_eq!(number(0), None);
        assert_eq!(number(6), None);
        assert_eq!(FilesystemEventType::from_wire(None), None);
    }

    #[test]
    fn watch_options_default_and_version_gates() {
        let defaults = WatchOptions::default();
        assert_eq!(defaults.timeout, Some(DEFAULT_WATCH_TIMEOUT));
        assert!(!defaults.recursive && !defaults.include_entry && !defaults.allow_network_mounts);
        let oldest = EnvdVersion::new(0, 0, 1);
        assert!(defaults.check_supported(oldest).is_ok());

        let all = WatchOptions::default()
            .recursive(true)
            .include_entry(true)
            .allow_network_mounts(true);
        assert!(
            all.check_supported(EnvdVersion::WATCH_NETWORK_MOUNTS)
                .is_ok()
        );
        let err = all
            .check_supported(EnvdVersion::new(0, 1, 3))
            .expect_err("recursive on 0.1.3");
        assert!(
            matches!(&err, Error::InvalidArgument(message) if message.contains("recursive")),
            "{err:?}"
        );
        let err = all
            .check_supported(EnvdVersion::new(0, 6, 3))
            .expect_err("network mounts on 0.6.3");
        assert!(
            matches!(&err, Error::InvalidArgument(message) if message.contains("0.6.4")),
            "{err:?}"
        );
    }

    #[test]
    fn write_options_default_to_multipart_and_chain() {
        assert_eq!(
            WriteOptions::default(),
            WriteOptions {
                user: None,
                request_timeout: RequestTimeout::default(),
                octet_stream: false,
                gzip: false,
                metadata: BTreeMap::new(),
                max_concurrency: DEFAULT_UPLOAD_CONCURRENCY,
            }
        );
        let options = WriteOptions::default()
            .user("root")
            .octet_stream(true)
            .gzip(true);
        assert_eq!(options.user.as_deref(), Some("root"));
        assert!(options.octet_stream && options.gzip);
    }

    #[test]
    fn write_options_default_to_eight_uploads_in_flight() {
        assert_eq!(WriteOptions::default().max_concurrency, 8);
        assert_eq!(
            WriteOptions::default().max_concurrency(3).max_concurrency,
            3
        );
    }

    #[test]
    fn metadata_headers_are_prefixed_sorted_and_replace_repeated_keys() {
        let options = WriteOptions::default()
            .metadata("team", "first")
            .metadata("Run", "1")
            .metadata("Team", "m2");
        let headers = options
            .metadata_headers(EnvdVersion::FILE_METADATA)
            .expect("valid metadata");
        let pairs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.to_str().expect("ascii value")))
            .collect();
        // Keys are lowercased, so `Team` replaced `team` (the last call wins)
        // and `run` sorts before `team`.
        assert_eq!(pairs, [("x-metadata-run", "1"), ("x-metadata-team", "m2")]);
    }

    #[test]
    fn metadata_headers_accept_every_token_character_and_an_empty_value() {
        let key = "Az09!#$%&'*+-.^_`|~";
        let options = WriteOptions::default().metadata(key, "");
        let headers = options
            .metadata_headers(EnvdVersion::FILE_METADATA)
            .expect("token key, empty value");
        let name = format!("{METADATA_HEADER_PREFIX}{}", key.to_ascii_lowercase());
        assert_eq!(
            headers.get(name.as_str()).map(HeaderValue::as_bytes),
            Some(&b""[..])
        );
    }

    #[test]
    fn metadata_headers_check_keys_before_the_version() {
        let old = EnvdVersion::new(0, 6, 1);
        assert!(
            WriteOptions::default()
                .metadata_headers(old)
                .expect("no metadata on old envd")
                .is_empty()
        );
        let err = WriteOptions::default()
            .metadata("a b", "x")
            .metadata_headers(old)
            .expect_err("invalid key on old envd");
        assert!(
            matches!(&err, Error::InvalidArgument(message) if message.contains("key")),
            "{err:?}"
        );
        let err = WriteOptions::default()
            .metadata("team", "m2")
            .metadata_headers(old)
            .expect_err("metadata on 0.6.1");
        assert!(
            matches!(&err, Error::InvalidArgument(message) if message.contains("0.6.2")),
            "{err:?}"
        );
    }

    #[test]
    fn uploaded_entry_converts_to_write_info() {
        let entry: UploadedEntry =
            serde_json::from_str(r#"{"name":"a","type":"dir","path":"/w/a"}"#).expect("json");
        let info = WriteInfo::from(entry);
        assert_eq!(info.name, "a");
        assert_eq!(info.path, "/w/a");
        assert_eq!(info.file_type, FileType::Directory);
        assert!(info.metadata.is_empty());

        let entry: UploadedEntry =
            serde_json::from_str(r#"{"name":"a","path":"/a","metadata":{"team":"m2"}}"#)
                .expect("json with metadata");
        let info = WriteInfo::from(entry);
        assert_eq!(info.metadata.get("team").map(String::as_str), Some("m2"));
    }

    #[test]
    fn entry_info_conversion_parses_time() {
        let wire = EntryInfoWire {
            name: "a".into(),
            modified_time: Some("2026-01-02T03:04:05.5+01:00".into()),
            ..EntryInfoWire::default()
        };
        let entry = EntryInfo::from(wire);
        let time = entry.modified_time.expect("time");
        assert_eq!(time.to_rfc3339(), "2026-01-02T02:04:05.500+00:00");
    }

    #[test]
    fn is_symlink_wins_over_the_reported_type() {
        let decode = |raw: &str| {
            EntryInfo::from(serde_json::from_str::<EntryInfoWire>(raw).expect("entry json"))
        };
        assert_eq!(
            decode(r#"{"type":"FILE_TYPE_DIRECTORY","isSymlink":true}"#).file_type,
            FileType::Symlink
        );
        // The proto field name is accepted too, as Connect's JSON codec allows.
        assert_eq!(
            decode(r#"{"type":"FILE_TYPE_FILE","is_symlink":true}"#).file_type,
            FileType::Symlink
        );
        assert_eq!(
            decode(r#"{"type":"FILE_TYPE_FILE"}"#).file_type,
            FileType::File
        );
        // An explicit null is proto3 JSON's default, not a decode error.
        assert_eq!(
            decode(r#"{"type":"FILE_TYPE_FILE","isSymlink":null}"#).file_type,
            FileType::File
        );
        assert_eq!(decode(r#"{"type":3}"#).file_type, FileType::Symlink);
    }
}
