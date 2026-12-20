//! Text clipboard access for normal logged-in sessions.
//!
//! Clipboard ownership is inherently session-scoped. This adapter is
//! deliberately separate from the privileged input injector: a system daemon
//! at a greeter may create `/dev/uinput`, but it must not pretend that it can
//! read or modify an arbitrary user's clipboard.

use crate::PlatformError;
use std::time::Duration;

/// Cross-platform text clipboard handle. The daemon's user-session agent
/// polls this handle and updates it when a negotiated peer sends new text.
pub struct SystemClipboard {
    clipboard: arboard::Clipboard,
    last_text: Option<String>,
    last_image_hash: Option<(usize, usize, u64)>,
    /// Owner-change events still owed to our own `set_text` /
    /// `set_image_data`. Those writes wake the OS watcher; absorbing
    /// them here is what stops a peer paste from being offered back.
    /// A later real copy, even of the same bytes, still emits.
    ignore_owner_events: u8,
    // Text/image live next to this handle; the file list (CB-04) is the
    // separate fingerprint below. The last observed file list (echo guard):
    // (basename, size, content hash) — content-based, NOT path-based, so a
    // paste applied by the daemon agent (clipboard-files/<rev>/…) and the
    // same paste re-applied by the UI relay (clipboard-relay/<batch>/…)
    // fingerprint identically and never echo back to the peer.
    last_files_fingerprint: Option<Vec<(String, u64, u64)>>,
    /// CB-01: false until the first successful observation of either
    /// flavor. The first sighting is a baseline only, never emitted.
    observed_any: bool,
}

impl SystemClipboard {
    pub fn create() -> Result<Self, PlatformError> {
        let clipboard = arboard::Clipboard::new()
            .map_err(|error| PlatformError::Clipboard(format!("open system clipboard: {error}")))?;
        Ok(Self {
            clipboard,
            last_text: None,
            last_image_hash: None,
            last_files_fingerprint: None,
            ignore_owner_events: 0,
            observed_any: false,
        })
    }

    /// True when this handle already remembers `text` (no OS read).
    pub fn same_text(&self, text: &str) -> bool {
        self.last_text.as_deref() == Some(text)
    }

    /// Treat the current clipboard as the baseline even when it is empty.
    /// Without this, a session that starts with an empty clipboard swallows
    /// the user's FIRST copy as "pre-existing" (CB-01) and nothing syncs
    /// until a second copy.
    pub fn mark_baseline(&mut self) {
        self.observed_any = true;
    }

    /// True when this handle already remembers these pixels (no OS read).
    pub fn same_image(&self, width: usize, height: usize, rgba: &[u8]) -> bool {
        self.last_image_hash == Some(Self::image_fingerprint(width, height, rgba))
    }

    /// Consume one owner-change that our own write is about to generate.
    fn absorb_own_owner_event(&mut self, ownership_changed: bool) -> bool {
        if ownership_changed && self.ignore_owner_events > 0 {
            self.ignore_owner_events -= 1;
            true
        } else {
            false
        }
    }

    /// Like [`poll_changed`], but a real ownership change emits the
    /// current text even when it equals the last paste. That is a user
    /// re-copy; equality suppression would swallow it. `ownership_changed`
    /// is the OS watcher's notice. Our own `set_text` arms a short ignore
    /// so the notice it generates is not offered back to the peer.
    /// CB-01 activation: the FIRST observation after the agent starts is a
    /// baseline only, never an emitted change. Whatever was on the
    /// clipboard before the link existed must not sync on connect —
    /// sync begins with the first user copy made after that.
    pub fn poll_user_text(
        &mut self,
        ownership_changed: bool,
    ) -> Result<Option<String>, PlatformError> {
        if self.absorb_own_owner_event(ownership_changed) {
            if let Ok(text) = self.clipboard.get_text() {
                self.last_text = Some(text);
                self.last_image_hash = None;
                self.observed_any = true;
            }
            return Ok(None);
        }
        // Baseline is consumed by the first POLL, not the first sighting:
        // prime polls run at spawn when the clipboard is often empty
        // (Linux get_text errors with no owner), and eating the first
        // real user copy as "baseline" dropped it forever (its content
        // then matched itself on every later poll). CB-01 intent kept:
        // whatever was there AT the prime poll never syncs.
        let first_poll = !self.observed_any;
        self.observed_any = true;
        let text = match self.clipboard.get_text() {
            Ok(text) => text,
            Err(_) => return Ok(None),
        };
        if first_poll {
            self.last_text = Some(text);
            self.last_image_hash = None;
            return Ok(None);
        }
        let same = self.last_text.as_deref() == Some(text.as_str());
        // A genuine OS ownership change used to re-emit identical bytes so
        // the same text could be re-copied. On Windows that signal is not
        // reliable (apps and clipboard managers re-stamp unchanged content),
        // and each re-offer overwrote newer remote content and flooded the
        // control pipe. Different content always goes through; identical
        // bytes never do.
        let _ = ownership_changed;
        if same {
            return Ok(None);
        }
        self.last_text = Some(text.clone());
        self.last_image_hash = None;
        Ok(Some(text))
    }

    /// Image half of [`poll_user_text`].
    /// CB-01 activation: like the text half, the first image sighting is a
    /// baseline only — a screenshot copied before the link existed must
    /// not sync on connect.
    pub fn poll_user_image(
        &mut self,
        ownership_changed: bool,
    ) -> Result<Option<(usize, usize, Vec<u8>)>, PlatformError> {
        if self.absorb_own_owner_event(ownership_changed) {
            if let Ok(image) = self.clipboard.get_image() {
                let rgba = image.bytes.to_vec();
                self.last_image_hash =
                    Some(Self::image_fingerprint(image.width, image.height, &rgba));
                self.last_text = None;
                self.observed_any = true;
            }
            return Ok(None);
        }
        let first_poll = !self.observed_any;
        self.observed_any = true;
        let image = match self.clipboard.get_image() {
            Ok(image) => image,
            Err(_) => return Ok(None),
        };
        let rgba = image.bytes.to_vec();
        let fingerprint = Self::image_fingerprint(image.width, image.height, &rgba);
        if first_poll {
            // First poll of any flavor: baseline only (CB-01).
            self.last_image_hash = Some(fingerprint);
            return Ok(None);
        }
        let same = self.last_image_hash == Some(fingerprint);
        if same {
            return Ok(None);
        }
        self.last_image_hash = Some(fingerprint);
        self.last_text = None;
        Ok(Some((image.width, image.height, rgba)))
    }

    /// Cheap fingerprint for image dedup: dimensions plus a hash of the
    /// raw pixels. Full multi-megabyte compares on every poll would
    /// stall the agent thread; a hash collision merely re-sends one
    /// paste, never corrupts one.
    fn image_fingerprint(width: usize, height: usize, rgba: &[u8]) -> (usize, usize, u64) {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        rgba.hash(&mut hasher);
        (width, height, hasher.finish())
    }

    /// Return the current text once when it differs from the last observed
    /// value. A clipboard containing only an image or another non-text format
    /// is ignored; it is not an error for synchronization purposes.
    pub fn poll_changed(&mut self) -> Result<Option<String>, PlatformError> {
        let text = match self.clipboard.get_text() {
            Ok(text) => text,
            Err(_) => return Ok(None),
        };
        if self.last_text.as_deref() == Some(text.as_str()) {
            return Ok(None);
        }
        self.last_text = Some(text.clone());
        // The clipboard now holds text: a re-copied older image must
        // fire again instead of matching a stale image fingerprint.
        self.last_image_hash = None;
        self.observed_any = true;
        Ok(Some(text))
    }

    /// Return the current image once when it differs from the last
    /// observed value: dimensions plus raw RGBA pixels. Text coexistence
    /// is OS-defined (most clipboards hold one flavor at a time); a
    /// text-only clipboard is ignored here, never an error.
    pub fn poll_changed_image(&mut self) -> Result<Option<(usize, usize, Vec<u8>)>, PlatformError> {
        let image = match self.clipboard.get_image() {
            Ok(image) => image,
            Err(_) => return Ok(None),
        };
        let rgba = image.bytes.to_vec();
        let fingerprint = Self::image_fingerprint(image.width, image.height, &rgba);
        if self.last_image_hash == Some(fingerprint) {
            return Ok(None);
        }
        self.last_image_hash = Some(fingerprint);
        // The clipboard now holds an image: a re-copied older text must
        // fire again instead of matching stale text.
        self.last_text = None;
        // This sighting counts as the baseline. Leaving it false here made
        // a UI relay seeded from an image-only (or empty) clipboard treat
        // the FIRST later text copy as its baseline and swallow it.
        self.observed_any = true;
        Ok(Some((image.width, image.height, rgba)))
    }

    /// Set text received from a peer and remember it as locally observed so
    /// the polling loop does not immediately echo it back.
    pub fn set_text(&mut self, text: String) -> Result<(), PlatformError> {
        self.last_text = Some(text.clone());
        self.last_image_hash = None;
        self.observed_any = true;
        // Start the identical-content cooldown: a stray owner notice right
        // after our own write must not re-offer the peer's own paste.
        self.ignore_owner_events = 1;
        let mut last_err = None;
        for attempt in 0..4 {
            match self.clipboard.set_text(text.clone()) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    last_err = Some(error);
                    if attempt < 3 {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
        Err(PlatformError::Clipboard(format!(
            "set system clipboard: {}",
            last_err.map(|e| e.to_string()).unwrap_or_default()
        )))
    }

    /// Set image pixels received from a peer (decoded RGBA) and remember
    /// them as locally observed so the polling loop does not immediately
    /// echo the paste back.
    pub fn set_image_data(
        &mut self,
        width: usize,
        height: usize,
        rgba: Vec<u8>,
    ) -> Result<(), PlatformError> {
        if rgba.len() != width.saturating_mul(height).saturating_mul(4) {
            return Err(PlatformError::Clipboard(
                "peer image pixels do not match their dimensions".into(),
            ));
        }
        self.last_image_hash = Some(Self::image_fingerprint(width, height, &rgba));
        self.last_text = None;
        self.observed_any = true;
        self.ignore_owner_events = 1;
        let mut last_err = None;
        for attempt in 0..4 {
            match self.clipboard.set_image(arboard::ImageData {
                width,
                height,
                bytes: std::borrow::Cow::Borrowed(&rgba),
            }) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    last_err = Some(error);
                    if attempt < 3 {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
        Err(PlatformError::Clipboard(format!(
            "set system clipboard image: {}",
            last_err.map(|e| e.to_string()).unwrap_or_default()
        )))
    }
}

/// A file-list clipboard paste (CB-04): one entry per file, basename plus
/// decoded bytes. The wire never carries a past the link cap; the agent
/// stats sizes first and refuses over-limit lists before ever loading
/// bytes (CB-08), so this struct is small by construction.
pub struct ClipboardFilesPaste {
    pub files: Vec<(String, Vec<u8>)>,
}

/// Maximum entries in one recursively copied folder/file tree. The wire
/// validator carries the same ceiling; old peers remain capped at their
/// legacy flat-file limit when this side downgrades for them.
pub const CLIPBOARD_TREE_MAX_ENTRIES: usize = 2048;

/// True for a directory marker in a clipboard file list. Directory entries
/// use a trailing `/` on their relative path; regular files never end in `/`.
pub fn clipboard_entry_is_dir(name: &str) -> bool {
    name.ends_with('/')
}

/// Basename of one clipboard entry (directory marker or relative file path).
pub fn clipboard_entry_basename(name: &str) -> &str {
    let trimmed = name.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

/// True when an entry carries a tree-format relative path (or is a folder).
pub fn clipboard_entry_is_tree(name: &str) -> bool {
    name.contains('/') || name.ends_with('/')
}

/// Sanitize one path component for use on every supported OS: no control
/// chars, no separators, Windows-reserved punctuation replaced, trailing
/// dots/spaces trimmed, reserved device names prefixed, length clamped while
/// preserving a short extension.
pub fn sanitize_entry_component(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('.').trim().to_owned();
    let cleaned = {
        let stem = cleaned
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end_matches(|c: char| c == '.' || c.is_whitespace());
        let upper = stem.to_ascii_uppercase();
        const RESERVED: [&str; 13] = [
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9",
        ];
        const RESERVED_LPT: [&str; 9] = [
            "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ];
        if RESERVED.contains(&upper.as_str()) || RESERVED_LPT.contains(&upper.as_str()) {
            format!("_{cleaned}")
        } else {
            cleaned
        }
    };
    let mut cleaned = if cleaned.is_empty() {
        "file".to_owned()
    } else {
        cleaned
    };
    const MAX_NAME_BYTES: usize = 200;
    if cleaned.len() > MAX_NAME_BYTES {
        let mut ext_start = cleaned.rfind('.').filter(|index| *index > 0);
        let mut ext = ext_start
            .map(|index| cleaned[index..].to_owned())
            .unwrap_or_default();
        if ext.len() > 32 {
            ext_start = None;
            ext = String::new();
        }
        let stem_len = ext_start.unwrap_or(cleaned.len());
        let mut budget = MAX_NAME_BYTES.saturating_sub(ext.len());
        while budget > 0 && !cleaned.is_char_boundary(budget) {
            budget -= 1;
        }
        budget = budget.min(stem_len);
        let stem = cleaned[..budget].to_owned();
        cleaned = format!("{stem}{ext}");
    }
    cleaned
}

/// Validate a wire relative path (no trailing slash, forward-slash separated)
/// before any filesystem use: relative only, no traversal, no backslash/NUL/
/// control, bounded length and component size. Pure for tests.
pub fn validate_clipboard_relative_path(path: &str) -> bool {
    if path.is_empty()
        || path.len() > 1024
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\\')
        || path.contains('\0')
        || path.chars().any(char::is_control)
    {
        return false;
    }
    path.split('/').all(|component| {
        !component.is_empty()
            && component != "."
            && component != ".."
            && component.len() <= 255
    })
}

/// Normalize an internal clipboard entry path (possibly a directory marker
/// ending in `/`) into a safe relative path with sanitized components.
/// Rejects traversal/empty paths; collisions are harmless (same target
/// directory).
pub fn sanitize_clipboard_entry_path(name: &str) -> Option<String> {
    let is_dir = clipboard_entry_is_dir(name);
    let trimmed = name.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.len() > 1024 {
        return None;
    }
    let mut parts = Vec::new();
    for component in trimmed.split('/') {
        if component.is_empty()
            || component == "."
            || component == ".."
            || component.len() > 255
            || component.contains('\\')
            || component.contains('\0')
            || component.chars().any(char::is_control)
        {
            return None;
        }
        parts.push(sanitize_entry_component(component));
    }
    let mut out = parts.join("/");
    if out.is_empty() {
        return None;
    }
    if is_dir {
        out.push('/');
    }
    Some(out)
}

/// Recursively visit a clipboard path, invoking `visit` with
/// `(relative_name, optional_bytes)`. Directories get a trailing `/` marker
/// and are visited before sorted children; symlinks are skipped (never
/// followed, so a hostile tree cannot escape or loop).
fn walk_clipboard_path(
    path: &std::path::Path,
    relative: &str,
    depth: usize,
    visit: &mut impl FnMut(String, &std::path::Path, Option<u64>),
) {
    if depth > 64 {
        return;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.is_dir() {
        visit(format!("{relative}/"), path, None);
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        let mut children: Vec<(String, std::path::PathBuf)> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.path(),
                )
            })
            .collect();
        children.sort_by(|left, right| left.0.cmp(&right.0));
        for (name, child) in children {
            walk_clipboard_path(&child, &format!("{relative}/{name}"), depth + 1, visit);
        }
    } else if meta.is_file() {
        visit(relative.to_owned(), path, Some(meta.len()));
    }
}

/// Sum of regular-file lengths recursively (directories and missing files
/// count 0; symlinks are skipped). Saturating: a hostile file list cannot
/// overflow the total.
pub fn file_list_total_bytes(paths: &[std::path::PathBuf]) -> u64 {
    let mut total = 0u64;
    for path in paths {
        let Some(name) = path.file_name() else {
            continue;
        };
        let relative = name.to_string_lossy().into_owned();
        walk_clipboard_path(path, &relative, 0, &mut |_name, _path, size| {
            if let Some(size) = size {
                total = total.saturating_add(size);
            }
        });
    }
    total
}

/// Load one file list's bytes recursively (caller caps the aggregate first,
/// and the wire validator re-caps it on the far side). Regular files carry
/// their bytes; directories (including empty ones) are emitted as markers
/// whose relative name ends in `/` with empty bytes. A list with no entries
/// is refused so an empty payload can never reach the wire (which rejects
/// `files: 0`).
pub fn load_file_list(
    paths: &[std::path::PathBuf],
) -> Result<Vec<(String, Vec<u8>)>, PlatformError> {
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for path in paths {
        let Some(name) = path.file_name() else {
            continue;
        };
        let relative = name.to_string_lossy().into_owned();
        walk_clipboard_path(path, &relative, 0, &mut |name, path, size| {
            if size.is_none() {
                files.push((name, Vec::new()));
            } else if let Ok(bytes) = std::fs::read(path) {
                files.push((name, bytes));
            }
        });
    }
    if files.is_empty() {
        return Err(PlatformError::Clipboard(
            "copied list contains no regular files or folders".into(),
        ));
    }
    Ok(files)
}

impl SystemClipboard {
    /// Read the OS file list when it changed since the last sighting. The
    /// first sighting after creation is a baseline only (CB-01): whatever
    /// was copied before the link existed never syncs on connect. Applying
    /// a peer list first (see [`SystemClipboard::set_files`]) arms the
    /// echo guard so the peer paste is never offered back (CB-06).
    pub fn poll_user_files(
        &mut self,
        ownership_changed: bool,
    ) -> Result<Option<Vec<std::path::PathBuf>>, PlatformError> {
        if self.absorb_own_owner_event(ownership_changed) {
            if let Some(paths) = read_file_list_os() {
                self.last_files_fingerprint = Some(files_fingerprint(&paths));
            }
            return Ok(None);
        }
        let first_poll = !self.observed_any;
        self.observed_any = true;
        let paths = match read_file_list_os() {
            Some(paths) if !paths.is_empty() => paths,
            _ => return Ok(None),
        };
        let fingerprint = files_fingerprint(&paths);
        if first_poll {
            self.last_files_fingerprint = Some(fingerprint);
            return Ok(None);
        }
        // Identical file lists are never re-offered (same owner-notice
        // unreliability as text). A changed list always goes through.
        let _ = ownership_changed;
        if self.last_files_fingerprint.as_ref() == Some(&fingerprint) {
            return Ok(None);
        }
        self.last_files_fingerprint = Some(fingerprint);
        Ok(Some(paths))
    }

    /// Offer a locally staged file list to the OS clipboard so the user
    /// can paste it into a file manager (CB-04). The caller materialized
    /// the bytes first; this only publishes the paths.
    pub fn set_files(&mut self, paths: &[std::path::PathBuf]) -> Result<(), PlatformError> {
        if paths.is_empty() {
            return Err(PlatformError::Clipboard("no files to offer".into()));
        }
        self.last_files_fingerprint = Some(files_fingerprint(paths));
        self.observed_any = true;
        self.ignore_owner_events = 1;
        set_file_list_os(paths)
    }

    /// True when this handle already remembers this exact file list (the
    /// paste it just applied, or the pre-link baseline). The UI's URI-text
    /// fallback uses this to avoid echoing a file list back to the peer.
    pub fn same_files(&self, paths: &[std::path::PathBuf]) -> bool {
        !paths.is_empty() && self.last_files_fingerprint.as_ref() == Some(&files_fingerprint(paths))
    }

    /// True when this handle already applied exactly these decoded
    /// files (the UI relay's equality check for peer Files pastes —
    /// without it the relay re-staged and re-offered every paste the
    /// daemon agent had already applied, ping-ponging file lists).
    pub fn same_files_content(&self, files: &[(String, Vec<u8>)]) -> bool {
        !files.is_empty()
            && self.last_files_fingerprint.as_ref() == Some(&content_fingerprint(files))
    }

    /// Mark decoded files as already applied (by another process) so
    /// later polls of the staged paths fingerprint-match and stay silent.
    pub fn note_files_seen_content(&mut self, files: &[(String, Vec<u8>)]) {
        if !files.is_empty() {
            self.last_files_fingerprint = Some(content_fingerprint(files));
            self.observed_any = true;
        }
    }

    /// Mark a file list as already acted on without publishing it. Called
    /// after the URI-text fallback offers a list, so the separate file poll
    /// does not offer the same copy a second time.
    pub fn note_files_seen(&mut self, paths: &[std::path::PathBuf]) {
        if !paths.is_empty() {
            self.last_files_fingerprint = Some(files_fingerprint(paths));
            self.observed_any = true;
        }
    }
}

/// Hash ceiling for content fingerprints: lists are cap-bounded at the
/// wire (16 MiB decoded), so hashing costs one bounded read per poll.
const FINGERPRINT_HASH_MAX_BYTES: u64 = 16 * 1024 * 1024;

fn content_hash(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Order-sensitive fingerprint of one sighting: (relative name, size,
/// content hash). Directory markers are mirrored from `load_file_list`
/// (trailing `/`, size 0, hash 0), so the same tree staged under different
/// roots dedupes and any changed file invalidates the fingerprint.
fn files_fingerprint(paths: &[std::path::PathBuf]) -> Vec<(String, u64, u64)> {
    let mut out = Vec::new();
    for path in paths {
        let Some(name) = path.file_name() else {
            continue;
        };
        let relative = name.to_string_lossy().into_owned();
        walk_clipboard_path(path, &relative, 0, &mut |name, path, size| {
            match size {
                None => out.push((name, 0, 0)),
                Some(size) => {
                    let hash = if size <= FINGERPRINT_HASH_MAX_BYTES {
                        std::fs::read(path).map(|bytes| content_hash(&bytes)).unwrap_or(0)
                    } else {
                        0
                    };
                    out.push((name, size, hash));
                }
            }
        });
    }
    out
}

/// The same fingerprint computed from decoded (name, bytes) entries — the
/// shape a relay paste arrives in before staging. Directory markers keep
/// their trailing `/`; nested file entries keep their full relative path.
pub fn content_fingerprint(files: &[(String, Vec<u8>)]) -> Vec<(String, u64, u64)> {
    files
        .iter()
        .map(|(name, bytes)| {
            if clipboard_entry_is_dir(name) {
                (name.clone(), 0, 0)
            } else {
                (name.clone(), bytes.len() as u64, content_hash(bytes))
            }
        })
        .collect()
}

/// Percent-encode one filesystem path into a file:// URI body (the part
/// after `file://`), per RFC 8089: unreserved bytes pass through. Only
/// the Linux X11 file-selection path uses this in production; the
/// round-trip test exercises it on every platform.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn file_uri_encode(path: &std::path::Path) -> String {
    let mut out = String::with_capacity(path.as_os_str().len() + 8);
    for &b in path.as_os_str().as_encoded_bytes() {
        match char::from(b) {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '.' | '_' | '~' | '/' | ':' => {
                out.push(char::from(b))
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Decode the part after `file://` back into a local path. Handles the
/// `localhost` host form (`file://localhost/home/…`, which naive prefix
/// stripping turned into a bogus relative path), refuses foreign hosts,
/// and preserves non-UTF-8 filenames on Unix by building the path from
/// raw bytes. Malformed escapes fail closed to None.
fn decode_file_uri_rest(rest: &str) -> Option<std::path::PathBuf> {
    let path_part: &str = if let Some(stripped) = rest.strip_prefix("localhost/") {
        // `file://localhost/home/x` — the leading slash belongs to the path.
        // Boxed to get a `&str` with the right lifetime via leak-free re-slice:
        // return through the percent-decode below using an owned prefix.
        let _ = stripped;
        return decode_percent_path(&format!("/{stripped}"));
    } else if rest.starts_with('/') {
        rest
    } else {
        // Foreign host (file://otherhost/share) — not a local file.
        return None;
    };
    decode_percent_path(path_part)
}

fn decode_percent_path(text: &str) -> Option<std::path::PathBuf> {
    let bytes = text.as_bytes();
    let mut raw = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            raw.push(byte);
            index += 3;
        } else {
            raw.push(bytes[index]);
            index += 1;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(std::path::PathBuf::from(std::ffi::OsString::from_vec(raw)))
    }
    #[cfg(not(unix))]
    {
        let text = String::from_utf8(raw).ok()?;
        Some(std::path::PathBuf::from(text))
    }
}

/// Decode one file:// URI back into a path (see `decode_file_uri_rest`).
#[cfg(any(target_os = "linux", test))]
#[allow(dead_code)]
fn file_uri_decode(uri: &str) -> Option<std::path::PathBuf> {
    decode_file_uri_rest(uri)
}

/// Parse clipboard text that is (only) a `text/uri-list` into paths.
/// Comment/blank lines are skipped; non-file lines end the parse for
/// that line. Headless owners that serve ONLY `text/uri-list` (no
/// UTF8_STRING) surface here even when plain-text reads fail.
pub fn uri_list_paths(text: &str) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("file://") {
            if let Some(path) = decode_file_uri_rest(rest) {
                paths.push(path);
            }
        }
    }
    paths
}

#[cfg(target_os = "windows")]
fn read_file_list_os() -> Option<Vec<std::path::PathBuf>> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    // CF_HDROP is clipboard format 15; the windows crate does not always
    // surface the named constant, so the numeric value is used.
    const CF_HDROP: u32 = 15;
    unsafe {
        // The clipboard is a globally serialised resource; another app
        // (or the shell) can hold it for a few milliseconds around a
        // copy. A single failed OpenClipboard silently lost the file
        // list, so retry briefly before giving up.
        let mut opened = false;
        for _ in 0..10 {
            if OpenClipboard(HWND(std::ptr::null_mut())).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        if !opened {
            return None;
        }
        let mut paths = Vec::new();
        if let Ok(handle) = GetClipboardData(CF_HDROP) {
            let hdrop = HDROP(handle.0);
            let count = DragQueryFileW(hdrop, u32::MAX, None);
            for index in 0..count {
                let len = DragQueryFileW(hdrop, index, None);
                if len == 0 {
                    continue;
                }
                let mut buffer = vec![0u16; (len + 1) as usize];
                let got = DragQueryFileW(hdrop, index, Some(&mut buffer[..]));
                if got == 0 {
                    continue;
                }
                let name = String::from_utf16_lossy(&buffer[..got as usize]);
                paths.push(std::path::PathBuf::from(name));
            }
        }
        let _ = CloseClipboard();
        if paths.is_empty() {
            None
        } else {
            Some(paths)
        }
    }
}

#[cfg(target_os = "windows")]
fn set_file_list_os(paths: &[std::path::PathBuf]) -> Result<(), PlatformError> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    // GlobalFree is not surfaced by this windows-crate version's
    // enabled features; declare the kernel32 entry directly.
    extern "system" {
        fn GlobalFree(hmem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    // CF_HDROP (see the reader above).
    const CF_HDROP: u32 = 15;

    #[repr(C)]
    struct DropFiles {
        p_files: u32,
        x: i32,
        y: i32,
        f_nc: u32,
        f_wide: u32,
    }
    let wide: Vec<u16> = paths
        .iter()
        .flat_map(|path| {
            path.to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        })
        .chain(std::iter::once(0))
        .collect();
    let header = std::mem::size_of::<DropFiles>();
    let total = header + wide.len() * std::mem::size_of::<u16>();
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, total).map_err(|error| {
            PlatformError::Clipboard(format!("allocate file clipboard: {error}"))
        })?;
        let ptr = GlobalLock(memory);
        if ptr.is_null() {
            let _ = GlobalFree(memory.0);
            return Err(PlatformError::Clipboard("lock file clipboard".into()));
        }
        let drop = DropFiles {
            p_files: header as u32,
            x: 0,
            y: 0,
            f_nc: 0,
            f_wide: 1,
        };
        std::ptr::copy_nonoverlapping(
            &drop as *const DropFiles as *const u8,
            ptr as *mut u8,
            header,
        );
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr.add(header) as *mut u16, wide.len());
        let _ = GlobalUnlock(memory);
        // The clipboard is globally serialised: a single failed open
        // used to lose the whole paste (and the UI take loop had
        // already advanced past this revision, so it never retried).
        // Mirror the read path's retry; free the block on any failure
        // (ownership only transfers on a successful SetClipboardData).
        let mut opened = false;
        for _ in 0..10 {
            if OpenClipboard(HWND(std::ptr::null_mut())).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        if !opened {
            let _ = GlobalFree(memory.0);
            return Err(PlatformError::Clipboard(
                "open clipboard for file paste".into(),
            ));
        }
        let _ = EmptyClipboard();
        let offered = SetClipboardData(CF_HDROP, windows::Win32::Foundation::HANDLE(memory.0));
        let _ = CloseClipboard();
        if offered.is_err() {
            let _ = GlobalFree(memory.0);
            return Err(PlatformError::Clipboard(
                "offer files to OS clipboard".into(),
            ));
        }
    }
    Ok(())
}

/// MIT-SCREEN-SAVER state query for the lock-screen detector: the
/// system service has no session D-Bus (light-locker queries fail as
/// the `thekvm` user and logind LockedHint is never set by
/// light-locker), but the X server itself reports saver state to any
/// client it accepts — the session UI grants the service user with
/// `xhost +SI:localuser:thekvm` at startup. `None` = no display /
/// extension / permission; `Some(true)` = saver ON (blanked/locked
/// console). Callers treat None as "unknown", never as locked.
#[cfg(target_os = "linux")]
pub fn x11_screensaver_active() -> Option<bool> {
    let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".to_owned());
    x11_screensaver_active_on(Some(&display))
}

/// MIT-SCREEN-SAVER state on an explicit display (session sidecar for a
/// headless service process). `None` = no display/extension/permission.
#[cfg(target_os = "linux")]
pub fn x11_screensaver_active_on(display: Option<&str>) -> Option<bool> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::screensaver::ConnectionExt as _;
    let (connection, screen) = x11rb::connect(display).ok()?;
    let root = connection.setup().roots.get(screen)?.root;
    let reply = connection.screensaver_query_info(root).ok()?.reply().ok()?;
    // MIT-SCREEN-SAVER state: 0 Off, 1 On, 2 Disabled.
    Some(reply.state == 1)
}

#[cfg(not(target_os = "linux"))]
pub fn x11_screensaver_active() -> Option<bool> {
    None
}

#[cfg(target_os = "linux")]
fn read_file_list_os() -> Option<Vec<std::path::PathBuf>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    if std::env::var_os("DISPLAY").is_none() {
        return None;
    }
    let (connection, screen) = x11rb::connect(None).ok()?;
    // Two-step request/reply (the repo's established pattern for this
    // x11rb Connection flavour): cookie first, then the reply.
    let intern = |name: &[u8]| -> Option<u32> {
        let cookie = connection.intern_atom(false, name).ok()?;
        let reply = cookie.reply().ok()?;
        Some(reply.atom)
    };
    let clipboard = intern(b"CLIPBOARD")?;
    let uri_list = intern(b"text/uri-list")?;
    // Thunar/Nautilus publish file copies under this GNOME target; try it
    // after text/uri-list so copies from those file managers are readable.
    let gnome_copied = intern(b"x-special/gnome-copied-files")?;
    let owner = connection
        .get_selection_owner(clipboard)
        .ok()?
        .reply()
        .ok()?
        .owner;
    if owner == 0 {
        return None;
    }
    let root = connection.setup().roots.get(screen)?.root;
    let window = connection.generate_id().ok()?;
    // The conversion property must be a real atom: a generate_id()
    // resource number used as an atom gets BadAtom from the server and
    // the conversion silently never happens (this broke the files poll
    // for every owner; only the text-decode fallback ever worked).
    let property = intern(b"THEKVM_CLIPBOARD_READER")?;
    connection
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            x11rb::protocol::xproto::WindowClass::INPUT_ONLY,
            x11rb::COPY_FROM_PARENT,
            &x11rb::protocol::xproto::CreateWindowAux::new(),
        )
        .ok()?
        .check()
        .ok()?;
    // Fail fast per target. This runs on the same thread that must offer
    // text; a 2 s stall whenever an owner does not answer a conversion made
    // every text copy behind it feel dead. A compliant owner replies
    // immediately; 400 ms is already generous. Try text/uri-list first,
    // then the GNOME target Thunar/Nautilus publish.
    let mut resolved: Option<Vec<std::path::PathBuf>> = None;
    for target in [uri_list, gnome_copied] {
        let Ok(cookie) =
            connection.convert_selection(window, clipboard, target, property, x11rb::CURRENT_TIME)
        else {
            continue;
        };
        if cookie.check().is_err() {
            continue;
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(400);
        let mut converted = false;
        while std::time::Instant::now() < deadline {
            match connection.poll_for_event() {
                // A refused conversion notifies with property == None(0)
                // (X11 spec): matching only property == our atom meant
                // gnome-only owners (Thunar) burned the full 400 ms
                // deadline before the GNOME target was even tried, and
                // the copy timed out in the agent loop. Any notify for
                // our window+selection settles this target now.
                Ok(Some(x11rb::protocol::Event::SelectionNotify(event)))
                    if event.requestor == window && event.selection == clipboard =>
                {
                    converted = event.property == property;
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
        if !converted {
            continue;
        }
        // `long_length` counts 32-bit units: 262144 => 1 MiB of URI text.
        let reply = connection
            .get_property(false, window, property, x11rb::NONE, 0, 262_144)
            .ok()?
            .reply()
            .ok()?;
        if reply.format != 8 {
            continue;
        }
        let text = String::from_utf8_lossy(&reply.value);
        let paths = uri_list_paths(&text);
        if !paths.is_empty() {
            resolved = Some(paths);
            break;
        }
    }
    let _ = connection.destroy_window(window);
    resolved
}

#[cfg(target_os = "linux")]
static FILES_OWNER_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Obsolete-client property rule (ICCCM): a SelectionRequest whose
/// `property` is None (0) asks the owner to write the selection into a
/// property named after the target on the requestor's window; the
/// accompanying SelectionNotify must carry that same property atom.
/// Pure for tests.
#[cfg(any(target_os = "linux", test))]
fn selection_request_property(requested: u32, target: u32) -> u32 {
    if requested == 0 {
        target
    } else {
        requested
    }
}

/// TARGETS advertised by the X11 file-selection owner. TIMESTAMP is only
/// advertised when a real X server acquisition timestamp was captured
/// (see `capture_owner_timestamp`), so a client never gets a bogus
/// timestamp reply. Pure for tests.
#[cfg(any(target_os = "linux", test))]
#[allow(clippy::too_many_arguments)]
fn file_selection_targets(
    targets: u32,
    uri_list: u32,
    gnome_copied: u32,
    utf8_string: u32,
    string_atom: u32,
    plain_atom: u32,
    timestamp_atom: u32,
    owner_timestamp: Option<u32>,
) -> Vec<u32> {
    let mut list = vec![
        targets,
        uri_list,
        gnome_copied,
        utf8_string,
        string_atom,
        plain_atom,
    ];
    if owner_timestamp.is_some() {
        list.push(timestamp_atom);
    }
    list
}

/// Publish `paths` as the X11 CLIPBOARD selection (`text/uri-list` plus the
/// GNOME `x-special/gnome-copied-files` target Thunar/Nautilus paste from).
/// The selection owner must keep serving pastes until another app takes
/// ownership, so this spawns a dedicated thread per apply; the previous
/// owner hears SelectionClear (or notices its generation changed within
/// 250 ms) and exits, and the generation counter makes superseded owners
/// exit too (CB-11 documented adaptation). Returns only after the owner
/// thread has actually acquired the X11 selection (set_selection_owner
/// handshake), so an immediate paste cannot race a dead or not-yet-live
/// owner.
#[cfg(target_os = "linux")]
fn set_file_list_os(paths: &[std::path::PathBuf]) -> Result<(), PlatformError> {
    if std::env::var_os("DISPLAY").is_none() {
        return Err(PlatformError::Clipboard(
            "no X display for file clipboard".into(),
        ));
    }
    let generation = FILES_OWNER_GENERATION
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        // Compare against the value AFTER this publish: the owner thread's
        // first loop check must pass, or it releases the selection the
        // instant it takes it (files then paste as "clipboard is empty").
        .wrapping_add(1);
    let paths = paths.to_vec();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    // Invalidate our generation only if a newer publisher has not already
    // superseded it: an obsolete caller timing out must never tear down the
    // live owner a later copy installed.
    let supersede_if_current = || {
        let _ = FILES_OWNER_GENERATION.fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |current| (current == generation).then(|| current.wrapping_add(1)),
        );
    };
    std::thread::Builder::new()
        .name("thekvm-clipboard-file-owner".into())
        .spawn(move || {
            if let Err(error) = serve_file_selection(paths, generation, ready_tx) {
                // A dead owner silently drops the selection ("clipboard
                // is empty" in the file manager) — say so in the log.
                tracing::warn!(%error, "clipboard file owner thread exited; file paste unavailable until next copy");
            }
        })
        .map_err(|error| {
            PlatformError::Clipboard(format!("spawn file clipboard owner: {error}"))
        })?;
    match ready_rx.recv_timeout(std::time::Duration::from_secs(2)) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => {
            supersede_if_current();
            Err(PlatformError::Clipboard(error))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            // Supersede any late owner from this generation so it exits
            // immediately instead of stealing a later selection.
            supersede_if_current();
            Err(PlatformError::Clipboard(
                "timed out waiting for the X11 file selection owner".into(),
            ))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            supersede_if_current();
            Err(PlatformError::Clipboard(
                "X11 file selection owner exited before taking ownership".into(),
            ))
        }
    }
}

/// Capture the current X server timestamp through a PropertyNotify round
/// trip (the same clock-echo trick xdnd uses). The timestamp is used both
/// to acquire the selection explicitly and to answer TIMESTAMP requests;
/// `None` when the probe could not complete (the owner then takes the
/// selection with CurrentTime and does not advertise TIMESTAMP).
#[cfg(target_os = "linux")]
fn capture_owner_timestamp(
    connection: &x11rb::rust_connection::RustConnection,
    window: u32,
    clock_atom: u32,
    type_atom: u32,
) -> Option<u32> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::PropMode;
    use x11rb::wrapper::ConnectionExt as _;
    let _ = connection.change_property8(PropMode::REPLACE, window, clock_atom, type_atom, &[0]);
    connection.flush().ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while std::time::Instant::now() < deadline {
        match connection.poll_for_event() {
            Ok(Some(x11rb::protocol::Event::PropertyNotify(event)))
                if event.window == window && event.atom == clock_atom =>
            {
                return Some(event.time);
            }
            Ok(Some(_)) => {}
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(2)),
            Err(_) => return None,
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn serve_file_selection(
    paths: Vec<std::path::PathBuf>,
    generation: u64,
    ready_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
) -> Result<(), PlatformError> {
    use std::os::fd::AsRawFd;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        ConnectionExt as _, EventMask, PropMode, SelectionNotifyEvent, SELECTION_NOTIFY_EVENT,
    };
    let (connection, screen) = x11rb::connect(None).map_err(|error| {
        PlatformError::Clipboard(format!("open X connection for file clipboard: {error}"))
    })?;
    let intern = |name: &[u8]| -> Result<u32, PlatformError> {
        let cookie = connection
            .intern_atom(false, name)
            .map_err(|error| PlatformError::Clipboard(format!("intern atom: {error}")))?;
        let reply = cookie
            .reply()
            .map_err(|error| PlatformError::Clipboard(format!("intern atom: {error}")))?;
        Ok(reply.atom)
    };
    let clipboard = intern(b"CLIPBOARD")?;
    let uri_list = intern(b"text/uri-list")?;
    let gnome_copied = intern(b"x-special/gnome-copied-files")?;
    let utf8_string = intern(b"UTF8_STRING")?;
    // STRING (latin-1) and text/plain: our payload is percent-encoded
    // ASCII, so it is valid in both; xclip defaults, Electron and some
    // JetBrains builds ask for these first and refused the paste when
    // only uri-list/UTF8_STRING were offered.
    let string_atom = intern(b"STRING")?;
    let plain_atom = intern(b"text/plain")?;
    let targets = intern(b"TARGETS")?;
    let timestamp_atom = intern(b"TIMESTAMP")?;
    let clock_atom = intern(b"THEKVM_CLIPBOARD_OWNER_CLOCK")?;
    let root = connection
        .setup()
        .roots
        .get(screen)
        .ok_or_else(|| PlatformError::Clipboard("no X screen for file clipboard".into()))?
        .root;
    let window = connection
        .generate_id()
        .map_err(|error| PlatformError::Clipboard(format!("allocate file window: {error}")))?;
    connection
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            x11rb::protocol::xproto::WindowClass::INPUT_ONLY,
            x11rb::COPY_FROM_PARENT,
            &x11rb::protocol::xproto::CreateWindowAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(|error| PlatformError::Clipboard(format!("create file window: {error}")))?
        .check()
        .map_err(|error| PlatformError::Clipboard(format!("create file window: {error}")))?;
    // Acquire with the server timestamp captured just now so TIMESTAMP
    // replies can name the true acquisition time (and clipboard managers
    // can order owners correctly). A failed probe falls back to
    // CurrentTime and stops advertising TIMESTAMP.
    let owner_timestamp = capture_owner_timestamp(&connection, window, clock_atom, string_atom);
    if generation != FILES_OWNER_GENERATION.load(std::sync::atomic::Ordering::Relaxed) {
        // Superseded or timed out during setup: never steal a newer
        // selection with a stale owner.
        return Err(PlatformError::Clipboard(
            "file clipboard owner superseded before taking ownership".into(),
        ));
    }
    connection
        .set_selection_owner(
            window,
            clipboard,
            owner_timestamp.unwrap_or(x11rb::CURRENT_TIME),
        )
        .map_err(|error| PlatformError::Clipboard(format!("own file clipboard: {error}")))?
        .check()
        .map_err(|error| PlatformError::Clipboard(format!("own file clipboard: {error}")))?;
    let owner = connection
        .get_selection_owner(clipboard)
        .map_err(|error| PlatformError::Clipboard(format!("verify file clipboard owner: {error}")))?
        .reply()
        .map_err(|error| PlatformError::Clipboard(format!("verify file clipboard owner: {error}")))?
        .owner;
    if owner != window {
        return Err(PlatformError::Clipboard(
            "file clipboard selection ownership was not acquired".into(),
        ));
    }
    connection
        .flush()
        .map_err(|error| PlatformError::Clipboard(format!("flush file clipboard owner: {error}")))?;
    // Ownership is live: release the publisher's handshake before entering
    // the serving loop.
    let _ = ready_tx.send(Ok(()));
    let uri_payload: Vec<u8> = paths
        .iter()
        .map(|path| format!("file://{}\r\n", file_uri_encode(path)))
        .collect::<String>()
        .into_bytes();
    // Thunar and Nautilus paste files from this GNOME-specific target (a
    // `copy`/`cut` verb, newline, then the same URI list). Advertising only
    // `text/uri-list` makes their Paste stay greyed or report "clipboard is
    // empty".
    let gnome_payload: Vec<u8> = {
        let mut payload = Vec::with_capacity(uri_payload.len() + 5);
        payload.extend_from_slice(b"copy\n");
        payload.extend_from_slice(&uri_payload);
        payload
    };
    fn send_selection_notify(
        connection: &x11rb::rust_connection::RustConnection,
        requestor: u32,
        event: &x11rb::protocol::xproto::SelectionRequestEvent,
        property: u32,
    ) {
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: event.time,
            requestor,
            selection: event.selection,
            target: event.target,
            property,
        };
        let raw: [u8; 32] = notify.into();
        let _ = connection.send_event(false, requestor, EventMask::NO_EVENT, raw);
    }
    loop {
        if generation != FILES_OWNER_GENERATION.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        while let Some(event) = connection
            .poll_for_event()
            .map_err(|error| PlatformError::Clipboard(format!("file clipboard events: {error}")))?
        {
            match event {
                x11rb::protocol::Event::SelectionRequest(event) => {
                    // Obsolete requestors pass property == None: the spec
                    // wants the data written to a property named after the
                    // target on the requestor's window.
                    let property = selection_request_property(event.property, event.target);
                    let ok = event.target == uri_list
                        || event.target == utf8_string
                        || event.target == gnome_copied
                        || event.target == string_atom
                        || event.target == plain_atom;
                    if event.target == targets {
                        let list = file_selection_targets(
                            targets,
                            uri_list,
                            gnome_copied,
                            utf8_string,
                            string_atom,
                            plain_atom,
                            timestamp_atom,
                            owner_timestamp,
                        );
                        let bytes: Vec<u8> =
                            list.iter().flat_map(|atom| atom.to_le_bytes()).collect();
                        let _ = connection.change_property(
                            PropMode::REPLACE,
                            event.requestor,
                            property,
                            4u32,
                            32,
                            list.len() as u32,
                            &bytes,
                        );
                        let _ = send_selection_notify(
                            &connection,
                            event.requestor,
                            &event,
                            property,
                        );
                    } else if event.target == timestamp_atom {
                        if let Some(timestamp) = owner_timestamp {
                            // ICCCM TIMESTAMP: type INTEGER, format 32,
                            // the server time at which ownership was taken.
                            let bytes = timestamp.to_le_bytes();
                            let integer_type =
                                u32::from(x11rb::protocol::xproto::AtomEnum::INTEGER);
                            let _ = connection.change_property(
                                PropMode::REPLACE,
                                event.requestor,
                                property,
                                integer_type,
                                32,
                                1,
                                &bytes,
                            );
                            let _ = send_selection_notify(
                                &connection,
                                event.requestor,
                                &event,
                                property,
                            );
                        } else {
                            let _ = send_selection_notify(
                                &connection,
                                event.requestor,
                                &event,
                                0,
                            );
                        }
                    } else if ok {
                        let payload = if event.target == gnome_copied {
                            &gnome_payload
                        } else {
                            &uri_payload
                        };
                        let _ = connection.change_property(
                            PropMode::REPLACE,
                            event.requestor,
                            property,
                            event.target,
                            8,
                            payload.len() as u32,
                            payload,
                        );
                        let _ = send_selection_notify(
                            &connection,
                            event.requestor,
                            &event,
                            property,
                        );
                    } else {
                        let _ = send_selection_notify(&connection, event.requestor, &event, 0);
                    }
                    let _ = connection.flush();
                }
                x11rb::protocol::Event::SelectionClear(event) => {
                    if event.selection == clipboard {
                        return Ok(());
                    }
                }
                _ => {}
            }
            if generation != FILES_OWNER_GENERATION.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
        }
        if generation != FILES_OWNER_GENERATION.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        // Sleep in poll() with a short timeout instead of an unbounded
        // event wait: SelectionClear wakes immediately on a new owner, and
        // a superseded generation exits within 250 ms even without one.
        let fd = connection.stream().as_raw_fd();
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 250) };
        if rc < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(PlatformError::Clipboard(format!(
                "poll file clipboard X connection: {error}"
            )));
        }
        if rc > 0
            && pfd.revents & libc::POLLIN == 0
            && pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
        {
            return Err(PlatformError::Clipboard(
                "file clipboard X connection closed".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn read_file_list_os() -> Option<Vec<std::path::PathBuf>> {
    None
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn set_file_list_os(_paths: &[std::path::PathBuf]) -> Result<(), PlatformError> {
    Err(PlatformError::Clipboard(
        "file clipboard unsupported on this OS".into(),
    ))
}

/// Largest image dimension the clipboard path accepts, in pixels per
/// side. Matches the wire validator so the OS touch never attempts a
/// paste the validator would have refused on the wire.
pub const MAX_CLIPBOARD_IMAGE_DIM: usize = 16384;

/// Encode raw RGBA pixels as a PNG (the clipboard wire format: JSON
/// carries only UTF-8, so these bytes travel base64). Always RGBA8 —
/// the decoder below accepts exactly what this produces.
pub fn encode_image_png(
    width: usize,
    height: usize,
    rgba: &[u8],
) -> Result<Vec<u8>, PlatformError> {
    if width == 0
        || height == 0
        || width > MAX_CLIPBOARD_IMAGE_DIM
        || height > MAX_CLIPBOARD_IMAGE_DIM
    {
        return Err(PlatformError::Clipboard(
            "clipboard image dimensions are empty or exceed maximum size".into(),
        ));
    }
    if rgba.len() != width.saturating_mul(height).saturating_mul(4) {
        return Err(PlatformError::Clipboard(
            "clipboard image pixels do not match their dimensions".into(),
        ));
    }
    let mut encoded = Vec::new();
    let mut encoder = png::Encoder::new(&mut encoded, width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|error| PlatformError::Clipboard(format!("encode clipboard PNG: {error}")))?;
    writer
        .write_image_data(rgba)
        .map_err(|error| PlatformError::Clipboard(format!("encode clipboard PNG: {error}")))?;
    drop(writer);
    Ok(encoded)
}

/// PNG bytes, base64-encoded, ready for a clipboard offer or wire frame.
pub fn encode_image_png_base64(
    width: usize,
    height: usize,
    rgba: &[u8],
) -> Result<String, PlatformError> {
    let png = encode_image_png(width, height, rgba)?;
    use base64::Engine as _;
    Ok(base64::engine::general_purpose::STANDARD.encode(png))
}

/// Decode a wire image paste (base64 PNG, exactly what the agent's
/// encode path produces) back to dimensions plus raw RGBA pixels for
/// [`SystemClipboard::set_image_data`]. The UI relay's single decode
/// step: base64 and PNG failures both surface as clipboard errors.
pub fn decode_base64_png(encoded: &str) -> Result<(usize, usize, Vec<u8>), PlatformError> {
    use base64::Engine as _;
    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.as_bytes())
        .map_err(|error| {
            PlatformError::Clipboard(format!("decode clipboard image text: {error}"))
        })?;
    decode_image_png(&png_bytes)
}

/// Decode a clipboard PNG (exactly what [`encode_image_png`] produces)
/// back to dimensions plus raw RGBA pixels. Foreign PNG flavors never
/// reach here — the OS hands us RGBA via arboard, and only our own
/// encoder output travels the wire — so non-RGBA8 input is refused
/// instead of expensively converted.
pub fn decode_image_png(png_bytes: &[u8]) -> Result<(usize, usize, Vec<u8>), PlatformError> {
    let decoder = png::Decoder::new(png_bytes);
    let mut reader = decoder
        .read_info()
        .map_err(|error| PlatformError::Clipboard(format!("decode clipboard PNG: {error}")))?;
    // Copy the header out before the frame read: the reader borrows the
    // info, so the dims check must not hold it across next_frame.
    let (width, height, color_type, bit_depth) = {
        let info = reader.info();
        (info.width, info.height, info.color_type, info.bit_depth)
    };
    if color_type != png::ColorType::Rgba || bit_depth != png::BitDepth::Eight {
        return Err(PlatformError::Clipboard(
            "clipboard PNG is not 8-bit RGBA".into(),
        ));
    }
    if width == 0
        || height == 0
        || width > MAX_CLIPBOARD_IMAGE_DIM as u32
        || height > MAX_CLIPBOARD_IMAGE_DIM as u32
    {
        return Err(PlatformError::Clipboard(
            "clipboard image dimensions are empty or exceed maximum size".into(),
        ));
    }
    let mut pixels = vec![0u8; reader.output_buffer_size()];
    let frame = reader
        .next_frame(&mut pixels)
        .map_err(|error| PlatformError::Clipboard(format!("decode clipboard PNG: {error}")))?;
    pixels.truncate(frame.buffer_size());
    Ok((width as usize, height as usize, pixels))
}

/// Deep-OS clipboard change notifier: the OS wakes the agent the moment
/// the user copies, instead of the agent discovering it on the next timed
/// poll. Linux watches XFixes selection-owner events; Windows listens for
/// `WM_CLIPBOARDUPDATE`. Where the OS cannot deliver events here (headless
/// service, unsupported compositor), `create` fails and the caller keeps
/// the timed poll — events are a latency fast path, never a dependency.
#[cfg(target_os = "linux")]
pub struct ClipboardWatcher {
    connection: x11rb::rust_connection::RustConnection,
    clipboard: u32,
}

#[cfg(target_os = "linux")]
impl ClipboardWatcher {
    pub fn create() -> Result<Self, PlatformError> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xfixes::ConnectionExt as _;
        use x11rb::protocol::xproto::ConnectionExt as _;
        if std::env::var_os("DISPLAY").is_none() {
            return Err(PlatformError::Clipboard(
                "no X display for clipboard change events".into(),
            ));
        }
        let (connection, screen) = x11rb::connect(None).map_err(|error| {
            PlatformError::Clipboard(format!("open X connection for clipboard events: {error}"))
        })?;
        connection
            .xfixes_query_version(5, 0)
            .map_err(|error| PlatformError::Clipboard(format!("XFixes unavailable: {error}")))?
            .reply()
            .map_err(|error| PlatformError::Clipboard(format!("XFixes unavailable: {error}")))?;
        let clipboard = connection
            .intern_atom(false, b"CLIPBOARD")
            .map_err(|error| PlatformError::Clipboard(format!("intern CLIPBOARD atom: {error}")))?
            .reply()
            .map_err(|error| PlatformError::Clipboard(format!("intern CLIPBOARD atom: {error}")))?
            .atom;
        let root = connection
            .setup()
            .roots
            .get(screen)
            .ok_or_else(|| PlatformError::Clipboard("no X screen for clipboard events".into()))?
            .root;
        // Unmapped 1x1 input-only window: exists only to receive the
        // XFixes events, never visible, never focusable.
        let window = connection.generate_id().map_err(|error| {
            PlatformError::Clipboard(format!("allocate clipboard event window: {error}"))
        })?;
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root,
                0,
                0,
                1,
                1,
                0,
                x11rb::protocol::xproto::WindowClass::INPUT_ONLY,
                x11rb::COPY_FROM_PARENT,
                &x11rb::protocol::xproto::CreateWindowAux::new(),
            )
            .map_err(|error| {
                PlatformError::Clipboard(format!("create clipboard event window: {error}"))
            })?
            .check()
            .map_err(|error| {
                PlatformError::Clipboard(format!("create clipboard event window: {error}"))
            })?;
        connection
            .xfixes_select_selection_input(
                window,
                clipboard,
                x11rb::protocol::xfixes::SelectionEventMask::SET_SELECTION_OWNER,
            )
            .map_err(|error| {
                PlatformError::Clipboard(format!("subscribe to clipboard ownership: {error}"))
            })?
            .check()
            .map_err(|error| {
                PlatformError::Clipboard(format!("subscribe to clipboard ownership: {error}"))
            })?;
        Ok(Self {
            connection,
            clipboard,
        })
    }

    /// Block up to `timeout` for an ownership change of the CLIPBOARD
    /// selection. True means "re-read now"; false is just the timeout —
    /// the caller still does its safety re-read.
    pub fn wait_notice(&self, timeout: Duration) -> bool {
        use std::os::fd::AsRawFd;
        use x11rb::connection::Connection;
        use x11rb::protocol::Event;
        let deadline = std::time::Instant::now() + timeout;
        let mut notified = false;
        loop {
            loop {
                match self.connection.poll_for_event() {
                    Ok(Some(Event::XfixesSelectionNotify(event)))
                        if event.selection == self.clipboard =>
                    {
                        notified = true;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => return notified,
                }
            }
            if notified {
                return true;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let mut pfd = libc::pollfd {
                fd: self.connection.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let wait_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
            let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
            if rc <= 0 {
                return false;
            }
        }
    }
}

/// Deep-OS clipboard change notifier (Windows): a message-only window
/// with `AddClipboardFormatListener` turns every user copy into a
/// `WM_CLIPBOARDUPDATE` within milliseconds.
#[cfg(target_os = "windows")]
pub struct ClipboardWatcher {
    hwnd: windows::Win32::Foundation::HWND,
}

#[cfg(target_os = "windows")]
static CLIPBOARD_NOTIFIED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "windows")]
unsafe extern "system" fn clipboard_watcher_proc(
    hwnd: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_CLIPBOARDUPDATE};
    if message == WM_CLIPBOARDUPDATE {
        CLIPBOARD_NOTIFIED.store(true, std::sync::atomic::Ordering::Release);
        return windows::Win32::Foundation::LRESULT(0);
    }
    DefWindowProcW(hwnd, message, wparam, lparam)
}

#[cfg(target_os = "windows")]
impl ClipboardWatcher {
    pub fn create() -> Result<Self, PlatformError> {
        use windows::core::PCWSTR;
        use windows::Win32::System::DataExchange::AddClipboardFormatListener;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, RegisterClassW, HMENU, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
            WNDCLASSW,
        };

        unsafe {
            let instance = GetModuleHandleW(None).map_err(|error| {
                PlatformError::Clipboard(format!("clipboard listener module: {error}"))
            })?;
            let class_name: Vec<u16> = "TheKVMClipboardWatch\0".encode_utf16().collect();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(clipboard_watcher_proc),
                hInstance: instance.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            // A repeat agent in this process finds the class already
            // registered: that is fine, creation below still works.
            let _ = RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                HMENU::default(),
                instance,
                None,
            )
            .map_err(|error| {
                PlatformError::Clipboard(format!("create clipboard listener window: {error}"))
            })?;
            AddClipboardFormatListener(hwnd).map_err(|error| {
                PlatformError::Clipboard(format!("listen for clipboard updates: {error}"))
            })?;
            CLIPBOARD_NOTIFIED.store(false, std::sync::atomic::Ordering::Release);
            Ok(Self { hwnd })
        }
    }

    /// Pump the listener's messages up to `timeout`. True means the OS
    /// reported a copy: re-read now. False is just the timeout.
    pub fn wait_notice(&self, timeout: Duration) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW, TranslateMessage, MSG,
            MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
        };
        let deadline = std::time::Instant::now() + timeout;
        loop {
            unsafe {
                let mut message = MSG::default();
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            if CLIPBOARD_NOTIFIED.swap(false, std::sync::atomic::Ordering::AcqRel) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let wait_ms = remaining.as_millis().min(u32::MAX as u128) as u32;
            unsafe {
                let _ =
                    MsgWaitForMultipleObjectsEx(None, wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for ClipboardWatcher {
    fn drop(&mut self) {
        use windows::Win32::System::DataExchange::RemoveClipboardFormatListener;
        use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;
        unsafe {
            let _ = RemoveClipboardFormatListener(self.hwnd);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Stub for platforms without an OS change feed: creation always fails
/// so the caller keeps the timed poll.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub struct ClipboardWatcher {
    _private: (),
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
impl ClipboardWatcher {
    pub fn create() -> Result<Self, PlatformError> {
        Err(PlatformError::Clipboard(
            "clipboard change events unsupported on this OS".into(),
        ))
    }

    pub fn wait_notice(&self, _timeout: Duration) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn file_uri_roundtrip_with_special_bytes() {
        let path = std::path::PathBuf::from("/tmp/some file #1 (copy).pdf");
        let encoded = super::file_uri_encode(&path);
        assert!(encoded.contains("%20"));
        assert!(encoded.contains("%23"));
        let decoded = super::file_uri_decode(&encoded).expect("decode");
        assert_eq!(decoded, path);
        // Malformed escapes fail closed.
        assert!(super::file_uri_decode("%zz").is_none());
        assert!(super::file_uri_decode("%1").is_none());
    }

    #[test]
    fn file_clipboard_total_bytes_saturates() {
        let paths = vec![std::path::PathBuf::from("/definitely/missing")];
        assert_eq!(super::file_list_total_bytes(&paths), 0);
    }

    #[test]
    fn recursive_folder_file_list_round_trips_markers_and_content() {
        let root = std::env::temp_dir().join(format!(
            "thekvm-folder-clip-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let folder = root.join("folder");
        std::fs::create_dir_all(folder.join("sub/empty")).unwrap();
        std::fs::write(folder.join("a.txt"), b"alpha").unwrap();
        std::fs::write(folder.join("sub/b.bin"), b"beta").unwrap();
        let paths = vec![folder.clone()];
        assert_eq!(super::file_list_total_bytes(&paths), 9);
        let files = super::load_file_list(&paths).unwrap();
        let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "folder/",
                "folder/a.txt",
                "folder/sub/",
                "folder/sub/b.bin",
                "folder/sub/empty/",
            ]
        );
        assert_eq!(files[1].1, b"alpha");
        assert_eq!(files[3].1, b"beta");
        assert!(files[0].1.is_empty() && files[4].1.is_empty());
        // Directory markers and nested names fingerprint identically whether
        // computed from disk or from decoded relay entries, so echo dedup
        // works for folders as well as flat files.
        assert_eq!(
            super::content_fingerprint(&files),
            super::files_fingerprint(&paths)
        );
        std::fs::write(folder.join("a.txt"), b"changed").unwrap();
        assert_ne!(
            super::content_fingerprint(&files),
            super::files_fingerprint(&paths),
            "changed file content must invalidate the tree fingerprint"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn clipboard_tree_paths_are_validated_and_sanitized() {
        assert!(super::validate_clipboard_relative_path("folder/sub/note.txt"));
        for bad in [
            "",
            "/abs",
            "../evil",
            "a/../b",
            "a//b",
            "a/",
            "a\\b",
            "a\0b",
        ] {
            assert!(
                !super::validate_clipboard_relative_path(bad),
                "path {bad:?} must be rejected"
            );
        }
        assert_eq!(
            super::sanitize_clipboard_entry_path("folder/sub/note.txt").as_deref(),
            Some("folder/sub/note.txt")
        );
        assert_eq!(
            super::sanitize_clipboard_entry_path("folder/empty/").as_deref(),
            Some("folder/empty/")
        );
        assert!(super::sanitize_clipboard_entry_path("../evil").is_none());
        assert!(super::sanitize_clipboard_entry_path("a/../../b").is_none());
        assert!(super::sanitize_clipboard_entry_path("/abs").is_none());
        // Windows-hostile punctuation/reserved names are rewritten per
        // component while keeping the folder structure intact.
        assert_eq!(
            super::sanitize_clipboard_entry_path("dir/a:b?.txt").as_deref(),
            Some("dir/a_b_.txt")
        );
        assert_eq!(
            super::sanitize_clipboard_entry_path("dir/CON.txt").as_deref(),
            Some("dir/_CON.txt")
        );
    }

    #[test]
    fn clipboard_module_compiles_for_supported_platforms() {
        // The actual desktop clipboard requires a live user session and is
        // therefore covered by manual/platform acceptance tests.
        let _type_name = std::any::type_name::<super::SystemClipboard>();
    }

    #[test]
    fn png_helpers_roundtrip_rgba_exactly() {
        let (width, height) = (7, 5);
        let mut rgba = vec![0u8; width * height * 4];
        for (index, byte) in rgba.iter_mut().enumerate() {
            *byte = (index * 37) as u8;
        }
        let encoded = super::encode_image_png(width, height, &rgba).unwrap();
        // A real PNG, not a container rename: magic header first.
        assert!(encoded.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]));
        let (decoded_w, decoded_h, decoded) = super::decode_image_png(&encoded).unwrap();
        assert_eq!((decoded_w, decoded_h), (width, height));
        assert_eq!(decoded, rgba);
    }

    #[test]
    fn png_helpers_refuse_nonsense() {
        // Dimension/pixel mismatch.
        assert!(super::encode_image_png(2, 2, &[0u8; 15]).is_err());
        assert!(super::encode_image_png(0, 2, &[]).is_err());
        // Not a PNG at all.
        assert!(super::decode_image_png(b"definitely not a png").is_err());
        // Truncated PNG.
        let encoded = super::encode_image_png(3, 3, &[9u8; 3 * 3 * 4]).unwrap();
        assert!(super::decode_image_png(&encoded[..20]).is_err());
    }

    #[test]
    fn x11_selection_request_property_falls_back_to_target_on_none() {
        // Obsolete clients pass property == None(0): the owner must write
        // to a property named after the target and echo that atom back in
        // SelectionNotify.
        assert_eq!(super::selection_request_property(0, 0x1234), 0x1234);
        // Normal clients keep their requested property atom untouched.
        assert_eq!(super::selection_request_property(0x5678, 0x1234), 0x5678);
        assert_ne!(super::selection_request_property(0, 0x1234), 0);
    }

    #[test]
    fn x11_file_selection_targets_advertise_timestamp_only_when_captured() {
        let with_timestamp =
            super::file_selection_targets(1, 2, 3, 4, 5, 6, 7, Some(987_654));
        assert_eq!(with_timestamp, vec![1, 2, 3, 4, 5, 6, 7]);
        let without_timestamp = super::file_selection_targets(1, 2, 3, 4, 5, 6, 7, None);
        assert_eq!(without_timestamp, vec![1, 2, 3, 4, 5, 6]);
        assert!(!without_timestamp.contains(&7));
        assert!(with_timestamp.contains(&7));
    }
}
