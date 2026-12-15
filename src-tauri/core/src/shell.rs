//! Windows shell integration: the context menu, drag-out, and reveal.
//!
//! OWNER: worker W4. `reveal` uses `SHOpenFolderAndSelectItems` rather than
//! `explorer /select` so it reuses an existing Explorer window; `open_with`
//! uses `SHOpenWithDialog`. `begin_drag` runs an OLE drag carrying `CF_HDROP`,
//! materializing captured blobs to temp files with sensible names first.

use std::cell::Cell;
use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use windows::core::{implement, BOOL, HRESULT, PCWSTR};
// In windows 0.61 the E_* HRESULT constants live under Win32::Foundation, not
// windows::core.
use windows::Win32::Foundation::{
    GlobalFree, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC,
    OLE_E_ADVISENOTSUPPORTED, S_FALSE,
};
use windows::Win32::Foundation::{E_NOTIMPL, E_OUTOFMEMORY, E_POINTER};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, IAdviseSink, IDataObject, IDataObject_Impl,
    IEnumFORMATETC, IEnumFORMATETC_Impl, IEnumSTATDATA, COINIT_APARTMENTTHREADED, DATADIR_GET,
    DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{
    DoDragDrop, IDropSource, IDropSource_Impl, OleInitialize, OleUninitialize, CF_HDROP,
    CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    SHOpenFolderAndSelectItems, SHOpenWithDialog, SHParseDisplayName, ShellExecuteW, DROPFILES,
    OAIF_EXEC, OPENASINFO,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::error::{AppError, AppResult};
use crate::model::{ItemDto, Kind};
use crate::store::Store;

/// NUL-terminated UTF-16, for `PCWSTR` parameters.
fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// `SHOpenWithDialog` and `SHOpenFolderAndSelectItems` need COM initialized on
/// the calling thread, or they fail intermittently and only on some machines.
/// Initialize STA per call, uninitialize on the way out.
struct ComScope;

impl ComScope {
    fn init() -> AppResult<Self> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            if hr.is_err() {
                return Err(AppError::Win(format!("CoInitializeEx failed: {hr}")));
            }
        }
        Ok(ComScope)
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

/// OLE, not just COM. `DoDragDrop` needs the OLE subsystem — drag-and-drop and
/// the OLE clipboard live there — and `CoInitializeEx` alone does not start it:
/// the drag runs, every drop comes back `DROPEFFECT_NONE`, and the calls fail
/// intermittently with `CO_E_NOTINITIALIZED`. `OleInitialize` initializes COM
/// as a single-threaded apartment as well, so it replaces `ComScope` here
/// rather than sitting alongside it.
struct OleScope;

impl OleScope {
    fn init() -> AppResult<Self> {
        // FFI: OleInitialize takes a reserved null pointer and is safe to call
        // once per thread; the matching OleUninitialize runs in Drop.
        unsafe {
            OleInitialize(None).map_err(|e| AppError::Win(format!("OleInitialize failed: {e}")))?;
        }
        Ok(OleScope)
    }
}

impl Drop for OleScope {
    fn drop(&mut self) {
        // FFI: balances the OleInitialize above on this same thread.
        unsafe { OleUninitialize() }
    }
}

/// Opens a file or directory with its default handler. Works on stored blob
/// files and on reference paths alike.
pub fn open(path: &Path) -> AppResult<()> {
    let p = wide(path.as_os_str());
    unsafe {
        let result = ShellExecuteW(
            None,
            PCWSTR::null(),
            PCWSTR(p.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        let code = result.0 as isize;
        if code <= 32 {
            return Err(AppError::Win(format!("ShellExecuteW failed: {code}")));
        }
    }
    Ok(())
}

/// Opens one stored item with its default handler.
///
/// It must go through `resolve_paths`, not the raw blob: a captured blob is
/// content-addressed, so its file name is a hash with no extension, and
/// ShellExecute on an extensionless file has nothing to dispatch on — Windows
/// answers with the "how do you want to open this?" picker every time. The
/// resolver materializes a temp copy named from the item's title and
/// extension, and hands references their original path untouched.
pub fn open_item(store: &Store, id: i64) -> AppResult<()> {
    let paths = resolve_paths(store, &[id])?;
    let path = paths
        .first()
        .ok_or_else(|| AppError::Other(format!("item {id} resolved to no file")))?;
    open(path)
}

/// Same resolution, then the shell's "Open with…" picker — which is where that
/// picker belongs, rather than appearing for an ordinary open.
pub fn open_item_with(store: &Store, id: i64) -> AppResult<()> {
    let paths = resolve_paths(store, &[id])?;
    let path = paths
        .first()
        .ok_or_else(|| AppError::Other(format!("item {id} resolved to no file")))?;
    open_with(path)
}

/// Reveals one stored item in Explorer, with the file selected.
///
/// Through `resolve_paths` for the same reason `open_item` is. Revealing the
/// raw blob drops the user into the store's `blobs/ab/cd/` tree, in front of a
/// file called `216049aabd1791c4c6bd85326a34df2750c…` with no extension — the
/// store's internal bookkeeping, which says nothing about what they clicked and
/// cannot even be opened by double-clicking it. The resolver hands a reference
/// its own path, so an added file is shown where it actually lives, and gives a
/// captured item the materialized copy: named from its title, with the real
/// extension, so what Explorer selects is a `.png` or a `.txt`.
pub fn show_item_in_folder(store: &Store, id: i64) -> AppResult<()> {
    let paths = resolve_paths(store, &[id])?;
    let path = paths
        .first()
        .ok_or_else(|| AppError::Other(format!("item {id} resolved to no file")))?;
    reveal(path)
}

/// Opens the shell's "Open with…" dialog for a file — the same picker Explorer
/// shows, listing the apps that can handle this extension.
///
/// Returns as soon as the dialog is on its way, because the dialog is modal for
/// as long as the user is reading it and the caller is a Tauri command. What the
/// user picks is between them and the shell; failures are logged.
pub fn open_with(path: &Path) -> AppResult<()> {
    let owned = path.to_path_buf();
    std::thread::Builder::new()
        .name("open-with-dialog".into())
        .spawn(move || {
            if let Err(e) = open_with_blocking(&owned) {
                tracing::warn!("open with: {e}");
            }
        })
        .map_err(|e| AppError::Other(format!("could not start the open-with thread: {e}")))?;
    Ok(())
}

/// The dialog itself. Runs on a thread of its own — see `open_with`.
///
/// Two things about this call are not optional.
///
/// `OAIF_EXEC`: without it Windows 10 and 11 do not show the picker at all. They
/// show a message box telling the user to go to Settings > Apps > Default apps,
/// because the dialog is then read as an attempt to change the default handler,
/// which the modern shell no longer lets an app do. With the flag it is read as
/// "open this one file", which is what we mean, and the real picker appears —
/// hosted by OpenWith.exe, out of our process. The registration flags are
/// pointless alongside it: Windows 10 ignores OAIF_ALLOW_REGISTRATION,
/// OAIF_FORCE_REGISTRATION and OAIF_HIDE_REGISTRATION.
///
/// A thread of its own: because the picker is an out-of-process COM server, the
/// call only survives on a thread that owns its apartment and does nothing else
/// while the dialog is up. Called from the Tauri command's thread it raced the
/// apartment it was sharing and came back "the remote procedure call failed"
/// (0x800706BE) — the picker appeared, the app showed an error over it, and
/// OpenWith.exe was left running with nothing on screen.
fn open_with_blocking(path: &Path) -> AppResult<()> {
    let _com = ComScope::init()?;
    let p = wide(path.as_os_str());
    let info = OPENASINFO {
        pcszFile: PCWSTR(p.as_ptr()),
        pcszClass: PCWSTR::null(),
        oaifInFlags: OAIF_EXEC,
    };
    unsafe {
        SHOpenWithDialog(None, &info)
            .map_err(|e| AppError::Win(format!("SHOpenWithDialog failed: {e}")))
    }
}

/// Reveals a file in Explorer, selecting it, or opens the folder itself when
/// given a directory. Uses `SHOpenFolderAndSelectItems` (not
/// `explorer /select`) so an existing Explorer window is reused.
pub fn reveal(path: &Path) -> AppResult<()> {
    let _com = ComScope::init()?;
    unsafe {
        let item_wide = wide(path.as_os_str());
        let mut item_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        SHParseDisplayName(PCWSTR(item_wide.as_ptr()), None, &mut item_pidl, 0, None)
            .map_err(|e| AppError::Win(format!("SHParseDisplayName failed: {e}")))?;
        if item_pidl.is_null() {
            return Err(AppError::Win("SHParseDisplayName returned no pidl".into()));
        }

        let result = if path.is_dir() {
            SHOpenFolderAndSelectItems(item_pidl, None, 0)
        } else {
            let parent = path.parent().unwrap_or(path);
            let parent_wide = wide(parent.as_os_str());
            let mut parent_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
            SHParseDisplayName(
                PCWSTR(parent_wide.as_ptr()),
                None,
                &mut parent_pidl,
                0,
                None,
            )
            .map_err(|e| AppError::Win(format!("SHParseDisplayName failed: {e}")))?;
            let result = SHOpenFolderAndSelectItems(parent_pidl, Some(&[item_pidl]), 0);
            if !parent_pidl.is_null() {
                CoTaskMemFree(Some(parent_pidl as *const std::ffi::c_void));
            }
            result
        };

        if !item_pidl.is_null() {
            CoTaskMemFree(Some(item_pidl as *const std::ffi::c_void));
        }
        result.map_err(|e| AppError::Win(format!("SHOpenFolderAndSelectItems failed: {e}")))
    }
}

// ---------------------------------------------------------------------------
// Drag out (phase 5)
// ---------------------------------------------------------------------------

/// The per-process drag scratch folder. Materialized blobs live here for the
/// whole session and are never deleted while the app runs: Explorer copies the
/// files asynchronously after the drop, so deleting them when the drag ends
/// would corrupt the copy. The whole folder is wiped on first use instead —
/// the same "clean leftovers from a previous, possibly crashed run" idea as
/// the store's startup integrity sweep.
static SESSION_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Resolves the session scratch directory, cleaning stale materialized files
/// from a previous run the first time it is used this session.
fn session_dir() -> AppResult<PathBuf> {
    let dir = {
        let mut guard = SESSION_DIR.lock();
        match guard.as_ref() {
            Some(dir) => dir.clone(),
            None => {
                let dir = std::env::temp_dir().join("rebuffer-drag");
                std::fs::create_dir_all(&dir)?;
                *guard = Some(dir.clone());
                dir
            }
        }
    };
    sweep_expired(&dir);
    Ok(dir)
}

/// How long an extracted file is kept, in days. Mirrors
/// `settings.storage.tempFilesDays`; pushed here by the settings path because
/// this module has no store and no `AppHandle` to read one from.
static TEMP_FILES_DAYS: AtomicU32 = AtomicU32::new(7);

/// When the folder was last swept, as unix milliseconds, so a process that
/// stays up for weeks still expires files without stat-ing the whole folder on
/// every single drag.
static LAST_SWEEP_MS: AtomicU64 = AtomicU64::new(0);

const SWEEP_EVERY: Duration = Duration::from_secs(60 * 60);

pub fn set_temp_files_days(days: u32) {
    // A floor and nothing else: settings validation stopped capping this, and
    // a second, lower ceiling here would silently ignore what the user set.
    TEMP_FILES_DAYS.store(days.max(1), Ordering::SeqCst);
}

/// Deletes extracted files older than the configured age.
///
/// This replaced wiping the folder on first use. That was correct while the
/// files only had to outlive a drag, but the same folder is what "Show in
/// folder" and "Open" hand the user for an item that has no file of its own —
/// a screenshot, most of the time — and wiping it on the next launch took that
/// file out from under them. Age is read from the file's own mtime rather than
/// a manifest: the folder holds nothing else, and a file that a later drag
/// reused is worth keeping for another week anyway.
///
/// Nothing here is allowed to fail loudly. A file another process still has
/// open simply survives to the next sweep.
fn sweep_expired(dir: &Path) {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_SWEEP_MS.load(Ordering::SeqCst);
    if last != 0 && now_ms.saturating_sub(last) < SWEEP_EVERY.as_millis() as u64 {
        return;
    }
    LAST_SWEEP_MS.store(now_ms, Ordering::SeqCst);

    let max_age = Duration::from_secs(u64::from(TEMP_FILES_DAYS.load(Ordering::SeqCst)) * 86_400);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let expired = meta
            .modified()
            .ok()
            .and_then(|m| SystemTime::now().duration_since(m).ok())
            .is_some_and(|age| age > max_age);
        if expired && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        tracing::info!(
            "extracted files: removed {removed} older than {} days",
            TEMP_FILES_DAYS.load(Ordering::SeqCst)
        );
    }
}

/// Resolves every id to a real file on disk: a reference resolves to its own
/// original file, a captured item to a materialized copy of its blob under a
/// sensible name. Used by opening, revealing in Explorer and dragging alike.
/// Missing blobs and gone reference files are errors the frontend can show,
/// never panics.
fn resolve_paths(store: &Store, ids: &[i64]) -> AppResult<Vec<PathBuf>> {
    if ids.is_empty() {
        return Err(AppError::Other("no item to resolve".into()));
    }
    let mut paths = Vec::with_capacity(ids.len());
    for &id in ids {
        let item = store.get(id)?;

        // A file copied in Explorer is already a real file with a real name
        // where the user put it. Opening or revealing the original is what they
        // mean; materializing a copy of it under the scratch folder would show
        // them a stranger in a temp directory instead of the file they copied.
        // Every path is taken, not just the first, so a multi-file copy drags
        // and pastes as the whole set it was.
        let captured = store.file_paths(id)?;
        if !captured.is_empty() {
            for p in captured {
                let pb = PathBuf::from(&p);
                if !pb.exists() {
                    return Err(AppError::Other(format!("file is gone: {}", pb.display())));
                }
                paths.push(pb);
            }
            continue;
        }

        let path = if item.is_reference {
            let p = item.ref_path.ok_or_else(|| {
                AppError::Other(format!("item {id} is a reference but has no path"))
            })?;
            let pb = PathBuf::from(&p);
            if !pb.exists() {
                return Err(AppError::Other(format!(
                    "referenced file is gone: {}",
                    pb.display()
                )));
            }
            pb
        } else {
            // A captured item's blob is content-addressed (`blobs/ab/cd/<hash>`)
            // with a meaningless name, so it must be materialized under a
            // sensible name before it can be handed to a drop target, opened,
            // or shown to the user in Explorer.
            let blob = match store.blob_path(id) {
                Ok(p) => p,
                Err(AppError::NotFound(_)) => {
                    return Err(AppError::Other(format!("item {id} has no stored file")));
                }
                Err(e) => return Err(e),
            };
            if !blob.exists() {
                return Err(AppError::Other(format!(
                    "stored file is missing for item {id}"
                )));
            }
            materialize_blob(store, &blob, &item)?
        };
        paths.push(path);
    }
    Ok(paths)
}

/// Materializes a blob into the scratch folder under the item's own permanent
/// name, writing the file only if it is not already there.
fn materialize_blob(store: &Store, blob: &Path, item: &ItemDto) -> AppResult<PathBuf> {
    let dir = session_dir()?;
    let name = extracted_name(store, &dir, blob, item)?;
    materialize_into(&dir, &name, blob)
}

/// The name this item's extracted file has, assigning one the first time.
///
/// Assigned once and then kept for good, in the database. Deriving it afresh
/// each time is what produced `screenshot.png`, `screenshot-1.png` and
/// `screenshot-2.png` for one and the same picture: every run found the name it
/// had used last time still on disk, failed to recognise it as its own, and
/// stepped around it. The record also works in the other direction, which is
/// the half a filesystem check can never cover — once a name belongs to an
/// item it is never given to another one, even after the file has been deleted
/// or has aged out of the folder.
fn extracted_name(store: &Store, dir: &Path, blob: &Path, item: &ItemDto) -> AppResult<String> {
    if let Some(name) = store.extracted_name(item.id)? {
        return Ok(name);
    }
    let base = temp_file_name(item);
    for n in 0..MAX_NAME_ATTEMPTS {
        let candidate = if n == 0 {
            base.clone()
        } else {
            suffixed(&base, n)
        };
        // A file already sitting under this name and holding something else is
        // almost certainly an extraction from before names were recorded.
        // Claiming the name would mean overwriting a picture the user may still
        // have open, so those are stepped around exactly as a taken name is.
        let on_disk = dir.join(&candidate);
        if on_disk.exists() && !same_contents(&on_disk, blob) {
            continue;
        }
        if store.try_claim_extracted_name(item.id, &candidate)? {
            return Ok(candidate);
        }
    }
    Err(AppError::Other(format!(
        "could not find a free name for item {}",
        item.id
    )))
}

/// How many suffixed variants to try before giving up. Far beyond anything a
/// real folder reaches; it exists so a bug cannot spin forever.
const MAX_NAME_ATTEMPTS: u32 = 10_000;

/// The pure core of `materialize_blob`, factored out so it can be unit-tested
/// with a scratch dir instead of the real session folder.
///
/// The name is decided by the caller and is stable for the life of the item, so
/// this only has to put the bytes there — and only when they are not there
/// already. A file whose content matches is left exactly as it is, timestamp
/// included, because rewriting it would restart its retention clock and, worse,
/// swap the file out from under anything the user has open on it.
fn materialize_into(dir: &Path, name: &str, blob: &Path) -> AppResult<PathBuf> {
    let target = dir.join(name);
    if target.exists() && same_contents(&target, blob) {
        return Ok(target);
    }
    std::fs::copy(blob, &target)?;
    Ok(target)
}

/// Whether two files hold exactly the same bytes.
///
/// Size first, because it settles almost every case without opening anything,
/// and then a streamed comparison rather than reading both files whole: the
/// item size cap allows a quarter of a gigabyte, and this runs while the user
/// waits for a window to open. Any I/O error answers "not the same", which
/// costs a redundant copy at worst and never hands back the wrong picture.
fn same_contents(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    if ma.len() != mb.len() {
        return false;
    }
    let (Ok(fa), Ok(fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    let mut ra = std::io::BufReader::new(fa);
    let mut rb = std::io::BufReader::new(fb);
    let mut buf_a = [0u8; 16 * 1024];
    let mut buf_b = [0u8; 16 * 1024];
    loop {
        let read_a = match std::io::Read::read(&mut ra, &mut buf_a) {
            Ok(n) => n,
            Err(_) => return false,
        };
        if read_a == 0 {
            return true;
        }
        // `read` is free to return less than the buffer, and the two files can
        // split their reads differently, so the second side is filled exactly
        // to the length the first produced instead of being compared blindly.
        if std::io::Read::read_exact(&mut rb, &mut buf_b[..read_a]).is_err() {
            return false;
        }
        if buf_a[..read_a] != buf_b[..read_a] {
            return false;
        }
    }
}

/// A sensible filename for a materialized blob: the sanitized `title` when
/// there is one, else a derived name (first line of the preview, or a
/// date-stamped fallback), plus the item's extension lowercased.
fn temp_file_name(item: &ItemDto) -> String {
    temp_file_name_on(item, &today())
}

/// `temp_file_name` with the date injected, so the fallback is testable.
fn temp_file_name_on(item: &ItemDto, date: &str) -> String {
    let base = item
        .title
        .as_deref()
        .map(sanitize_stem)
        .filter(|s| !s.is_empty())
        .or_else(|| derive_base(item, date))
        .unwrap_or_else(|| format!("rebuffer-{date}"));
    match item.ext.as_deref().map(|e| e.to_ascii_lowercase()) {
        Some(ext) if !ext.is_empty() => format!("{base}.{ext}"),
        _ => base,
    }
}

fn derive_base(item: &ItemDto, date: &str) -> Option<String> {
    if let Some(text) = item.preview_text.as_deref() {
        let first_line = text.lines().next().unwrap_or("").trim();
        if !first_line.is_empty() {
            let s = sanitize_stem(first_line);
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    if item.kind == Kind::Image {
        return Some(format!("screenshot-{date}"));
    }
    None
}

/// Replaces characters Windows forbids in a filename with `_`, trims trailing
/// dots and spaces, neutralizes reserved device names (`CON`, `NUL`, …), and
/// caps the length.
fn sanitize_stem(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .take(80)
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut out = cleaned.trim_end_matches([' ', '.']).to_string();
    if is_reserved_name(out.split('.').next().unwrap_or("")) {
        out.insert(0, '_');
    }
    out
}

fn is_reserved_name(stem: &str) -> bool {
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// `foo.png`, 1 → `foo-1.png`; `foo`, 1 → `foo-1`. Used when two different
/// items would materialize to the same name.
fn suffixed(name: &str, n: u32) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) => format!("{stem}-{n}.{ext}"),
        None => format!("{name}-{n}"),
    }
}

/// Today as `YYYY-MM-DD`, used in derived temp names.
fn today() -> String {
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_secs() / 86_400) as i64)
        .unwrap_or(0);
    format_date(days)
}

/// Howard Hinnant's civil-from-days: pure arithmetic, no date crate needed.
fn format_date(days_since_epoch: i64) -> String {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

/// Builds the `CF_HDROP` payload: a `DROPFILES` header followed by the
/// double-null-terminated UTF-16 path list, as one contiguous byte buffer.
/// One buffer for all paths, whatever the number of ids in the drag.
fn build_cf_hdrop(paths: &[PathBuf]) -> AppResult<Vec<u8>> {
    let header_size = size_of::<DROPFILES>();
    let mut wide_units: Vec<u16> = Vec::new();
    for path in paths {
        wide_units.extend(path.as_os_str().encode_wide());
        wide_units.push(0); // per-path null terminator
    }
    wide_units.push(0); // final null closes the double-null-terminated list

    let mut buf = Vec::with_capacity(header_size + wide_units.len() * 2);
    // DROPFILES, written field by field so no unsafe is needed:
    buf.extend_from_slice(&(header_size as u32).to_le_bytes()); // pFiles: offset of the path list
    buf.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    buf.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    buf.extend_from_slice(&0u32.to_le_bytes()); // fNC: false
    buf.extend_from_slice(&1u32.to_le_bytes()); // fWide: true, paths are UTF-16
    for unit in wide_units {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(buf)
}

/// Builds the `CF_UNICODETEXT` payload: UTF-16 with a terminating null.
fn build_cf_unicodetext(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// The `IDataObject` handed to `DoDragDrop`. Serves each of its formats
/// (`CF_HDROP`, `CF_UNICODETEXT`) from a prebuilt buffer; every `GetData`
/// returns a fresh `HGLOBAL` that the drop target releases with
/// `ReleaseStgMedium`.
#[implement(IDataObject)]
struct DragDataObject {
    formats: Vec<(FORMATETC, Vec<u8>)>,
    /// Formats a drop target asked for, logged once each per drag: the record
    /// of what a target that refuses the drop was looking for.
    asked: std::cell::RefCell<Vec<u16>>,
}

impl DragDataObject {
    fn new(formats: Vec<(FORMATETC, Vec<u8>)>) -> Self {
        DragDataObject {
            formats,
            asked: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn buffer_for(&self, fmt: &FORMATETC) -> Option<&[u8]> {
        let found = (fmt.tymed & TYMED_HGLOBAL.0 as u32 != 0)
            .then(|| {
                self.formats
                    .iter()
                    .find(|(f, _)| f.cfFormat == fmt.cfFormat)
                    .map(|(_, b)| b.as_slice())
            })
            .flatten();
        if !self.asked.borrow().contains(&fmt.cfFormat) {
            self.asked.borrow_mut().push(fmt.cfFormat);
            tracing::info!(
                "drag: target asked for {} (tymed {}, aspect {}, lindex {}): {}",
                format_name(fmt.cfFormat),
                fmt.tymed,
                fmt.dwAspect,
                fmt.lindex,
                if found.is_some() {
                    "served"
                } else {
                    "not offered"
                }
            );
        }
        found
    }
}

/// A clipboard format's name for the log: registered formats by name, the
/// predefined ones by number.
fn format_name(cf: u16) -> String {
    use windows::Win32::System::DataExchange::GetClipboardFormatNameW;
    let mut buf = [0u16; 128];
    // FFI: a valid, writable buffer; predefined formats just return 0.
    let len = unsafe { GetClipboardFormatNameW(u32::from(cf), &mut buf) };
    if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        format!("CF {cf}")
    }
}

impl IDataObject_Impl for DragDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        // Sound: pformatetcin points to a FORMATETC owned by the drop target and valid for the duration of the call.
        let fmt = unsafe { *pformatetcin };
        let Some(buffer) = self.buffer_for(&fmt) else {
            return Err(DV_E_FORMATETC.into());
        };
        let size = buffer.len();
        // A fresh global block per call: the caller frees it, so sharing one
        // block across calls would hand out freed memory.
        // Sound: GMEM_MOVEABLE with a non-zero size; the handle is freed by the
        // caller, and on every error path below before returning.
        let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, size)? };
        unsafe {
            // Sound: GlobalLock returns a pointer valid for exactly `size` bytes (the allocation above) until GlobalUnlock.
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                // Sound: GlobalFree returns the allocation we own and must not leak on the error path.
                let _ = GlobalFree(Some(hglobal));
                return Err(E_OUTOFMEMORY.into());
            }
            std::ptr::copy_nonoverlapping(buffer.as_ptr(), ptr as *mut u8, size);
            // Sound: GlobalUnlock releases the lock on the block we locked, so ReleaseStgMedium can free it.
            let _ = GlobalUnlock(hglobal);
        }
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: hglobal },
            pUnkForRelease: core::mem::ManuallyDrop::new(None),
        })
    }

    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        // Sound: pformatetc is a caller-owned FORMATETC valid for the call.
        let fmt = unsafe { *pformatetc };
        if self.buffer_for(&fmt).is_some() {
            HRESULT(0) // S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        _pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        // E_NOTIMPL is the documented "use the original FORMATETC" answer.
        E_NOTIMPL
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        Ok(IEnumFORMATETC::from(FormatEnum {
            items: self.formats.iter().map(|(f, _)| *f).collect(),
            pos: Cell::new(0),
        }))
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: windows::core::Ref<'_, IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _dwconnection: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// The single-format enumerator behind `EnumFormatEtc`. `pos` needs interior
/// mutability because the interface's methods only get `&self`.
#[implement(IEnumFORMATETC)]
struct FormatEnum {
    items: Vec<FORMATETC>,
    pos: Cell<usize>,
}

impl IEnumFORMATETC_Impl for FormatEnum_Impl {
    fn Next(&self, celt: u32, rgelt: *mut FORMATETC, pceltfetched: *mut u32) -> HRESULT {
        if rgelt.is_null() {
            return E_POINTER;
        }
        let remaining = self.items.len().saturating_sub(self.pos.get());
        let count = (celt as usize).min(remaining);
        if count > 0 {
            unsafe {
                // Sound: the caller's contract guarantees rgelt has room for celt FORMATETC elements, and we write at most celt of them.
                std::ptr::copy_nonoverlapping(
                    self.items.as_ptr().add(self.pos.get()),
                    rgelt,
                    count,
                );
            }
        }
        self.pos.set(self.pos.get() + count);
        unsafe {
            // Sound: pceltfetched may be null only when celt == 1; otherwise the COM contract requires it to be writable.
            if !pceltfetched.is_null() {
                *pceltfetched = count as u32;
            }
        }
        if count < celt as usize {
            S_FALSE
        } else {
            HRESULT(0) // S_OK
        }
    }

    fn Skip(&self, celt: u32) -> windows::core::Result<()> {
        let remaining = self.items.len().saturating_sub(self.pos.get());
        let skipped = (celt as usize).min(remaining);
        self.pos.set(self.pos.get() + skipped);
        if skipped < celt as usize {
            Err(S_FALSE.into())
        } else {
            Ok(())
        }
    }

    fn Reset(&self) -> windows::core::Result<()> {
        self.pos.set(0);
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IEnumFORMATETC> {
        Ok(IEnumFORMATETC::from(FormatEnum {
            items: self.items.clone(),
            pos: Cell::new(self.pos.get()),
        }))
    }
}

/// The `IDropSource` behind the drag: escape cancels, releasing the left
/// button drops, anything else keeps dragging.
#[implement(IDropSource)]
struct DragDropSource;

impl IDropSource_Impl for DragDropSource_Impl {
    fn QueryContinueDrag(&self, fescapepressed: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {
        if fescapepressed.as_bool() {
            DRAGDROP_S_CANCEL
        } else if !grfkeystate.contains(MK_LBUTTON) {
            DRAGDROP_S_DROP
        } else {
            HRESULT(0) // S_OK, keep dragging
        }
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// What a drag carries. Files, pictures and videos go as files
/// (`CF_HDROP`), so Explorer, chats and upload boxes take them as attachments;
/// text, links, code and colors go as `CF_UNICODETEXT`, so a text field drops
/// the text itself. A mixed selection offers both and the target takes the
/// one it understands.
#[derive(Debug, Default, PartialEq)]
struct DragPayload {
    files: Vec<PathBuf>,
    text: Vec<String>,
}

fn drag_payload(store: &Store, ids: &[i64]) -> AppResult<DragPayload> {
    if ids.is_empty() {
        return Err(AppError::Other("no item to drag".into()));
    }
    let mut payload = DragPayload::default();
    for &id in ids {
        let item = store.get(id)?;
        match item_text(store, &item) {
            Some(text) => payload.text.push(text),
            None => payload.files.extend(resolve_paths(store, &[id])?),
        }
    }
    Ok(payload)
}

/// The text an item drags as, or `None` when it drags as a file. Text items
/// carry their whole body in `preview_text`; an `Other` item counts as text
/// only when it has no file behind it.
fn item_text(store: &Store, item: &ItemDto) -> Option<String> {
    match item.kind {
        Kind::Text => Some(item.preview_text.clone().unwrap_or_else(|| {
            store
                .blob_path(item.id)
                .ok()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .unwrap_or_default()
        })),
        Kind::Other if store.blob_path(item.id).is_err() && item.ref_path.is_none() => {
            item.preview_text.clone()
        }
        _ => None,
    }
}

/// The formats a payload is offered in, as (clipboard format, bytes) pairs.
fn drag_formats(payload: &DragPayload) -> AppResult<Vec<(u16, Vec<u8>)>> {
    let mut formats = Vec::new();
    if !payload.files.is_empty() {
        formats.push((CF_HDROP.0, build_cf_hdrop(&payload.files)?));
    }
    if !payload.text.is_empty() {
        formats.push((
            CF_UNICODETEXT.0,
            build_cf_unicodetext(&payload.text.join("\r\n")),
        ));
    }
    if formats.is_empty() {
        return Err(AppError::Other("nothing to drag".into()));
    }
    Ok(formats)
}

/// One drag out, resolved to plain bytes per clipboard format.
pub struct DragData(Vec<(u16, Vec<u8>)>);

impl DragData {
    /// Text only, no files: a drag that can fall back to a paste.
    pub fn is_text_only(&self) -> bool {
        self.0.iter().all(|(cf, _)| *cf == CF_UNICODETEXT.0)
    }
}

/// How a drag out ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragEnd {
    /// A target took the data.
    Dropped,
    /// Released over a window that refused it (or over no target at all).
    Refused,
    /// Escape, or the drag otherwise called off.
    Cancelled,
}

/// Resolves the ids to files and text for a drag out.
pub fn prepare_drag(store: &Store, ids: &[i64]) -> AppResult<DragData> {
    Ok(DragData(drag_formats(&drag_payload(store, ids)?)?))
}

fn formatetc(cf: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: cf,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

/// Runs the OLE drag and returns how it ended.
///
/// Must run on the thread whose window got the mouse press: the UI thread.
/// OLE follows the mouse through that thread's capture and input queue, and
/// on any other thread the drag never sees the cursor move or the button come
/// up, so it hangs until the process exits (it did, from a worker thread).
/// Blocks until the drop or the cancel; OLE pumps messages meanwhile.
pub fn run_drag(data: DragData) -> DragEnd {
    let formats = data.0;
    let _ole = match OleScope::init() {
        Ok(ole) => ole,
        Err(e) => {
            tracing::error!("drag: {e}");
            return DragEnd::Cancelled;
        }
    };

    // FORMATETC carries a raw pointer and is not Send, so it is built here.
    let formats = formats
        .into_iter()
        .map(|(cf, bytes)| (formatetc(cf), bytes))
        .collect();
    let data_object: IDataObject = DragDataObject::new(formats).into();
    let drop_source: IDropSource = DragDropSource.into();
    let mut effect = DROPEFFECT_NONE;
    let end;
    unsafe {
        // Sound: DoDragDrop blocks and pumps messages until the drag ends; both COM objects are owned by this thread and stay alive for the whole call, and pdweffect points at a writable DROPEFFECT. Only COPY is offered so a target can never move (delete) a blob or a referenced original.
        let hr = DoDragDrop(&data_object, &drop_source, DROPEFFECT_COPY, &mut effect);
        if hr.is_err() {
            tracing::warn!("drag ended with an error: {hr}");
        }
        end = if hr != DRAGDROP_S_DROP {
            DragEnd::Cancelled
        } else if effect == DROPEFFECT_NONE {
            DragEnd::Refused
        } else {
            DragEnd::Dropped
        };
    }
    tracing::info!("drag finished, effect: {}", effect.0);
    // Release the COM objects while COM is still initialized on this thread.
    drop(data_object);
    drop(drop_source);
    end
}

#[cfg(test)]
mod tests {
    /// The data object as a drop target in another process sees it: through
    /// the COM interface, asking for text the way edit controls and Chromium do.
    #[test]
    fn a_drop_target_can_read_the_text_through_com() {
        use windows::Win32::System::Com::{
            IDataObject, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL,
        };
        use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
        use windows::Win32::System::Ole::{ReleaseStgMedium, CF_HDROP, CF_UNICODETEXT};

        let _ole = super::OleScope::init().unwrap();
        let formats = super::drag_formats(&super::DragPayload {
            files: vec![],
            text: vec!["drop me".into()],
        })
        .unwrap();
        let formats = formats
            .into_iter()
            .map(|(cf, b)| (super::formatetc(cf), b))
            .collect();
        let obj: IDataObject = super::DragDataObject::new(formats).into();
        let ask = |cf: u16| FORMATETC {
            cfFormat: cf,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        unsafe {
            assert!(obj.QueryGetData(&ask(CF_UNICODETEXT.0)).is_ok());
            assert!(obj.QueryGetData(&ask(CF_HDROP.0)).is_err());
            let mut medium = obj.GetData(&ask(CF_UNICODETEXT.0)).unwrap();
            let h = medium.u.hGlobal;
            let len = GlobalSize(h) / 2;
            let ptr = GlobalLock(h) as *const u16;
            let units = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16(&units[..units.len() - 1]).unwrap();
            let _ = GlobalUnlock(h);
            ReleaseStgMedium(&mut medium);
            assert_eq!(text, "drop me");
            let e = obj.EnumFormatEtc(1).unwrap(); // DATADIR_GET
            let mut got = [FORMATETC::default()];
            let mut n = 0;
            let _ = e.Next(&mut got, Some(&mut n));
            assert_eq!((n, got[0].cfFormat), (1, CF_UNICODETEXT.0));
        }
    }

    #[test]
    fn text_drags_as_unicode_text_and_files_as_hdrop() {
        let payload = super::DragPayload {
            files: vec![std::path::PathBuf::from(r"C:\a.png")],
            text: vec!["héllo".into(), "two".into()],
        };
        let formats = super::drag_formats(&payload).unwrap();
        assert_eq!(formats.len(), 2);
        assert_eq!(formats[0].0, windows::Win32::System::Ole::CF_HDROP.0);
        let (cf, bytes) = &formats[1];
        assert_eq!(*cf, windows::Win32::System::Ole::CF_UNICODETEXT.0);
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(units.last(), Some(&0), "null-terminated");
        assert_eq!(
            String::from_utf16(&units[..units.len() - 1]).unwrap(),
            "héllo\r\ntwo"
        );
        assert!(super::drag_formats(&super::DragPayload::default()).is_err());
    }

    /// The folder used to be wiped whole on first use, which took a screenshot
    /// the user had opened from history out from under them on the next launch.
    /// It now expires by age instead, so both halves are worth pinning: a fresh
    /// file survives a sweep, and a stale one does not.
    #[test]
    fn sweep_keeps_fresh_files_and_removes_stale_ones() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("screenshot.png");
        std::fs::write(&file, b"x").unwrap();

        // A week's worth of retention leaves a file written a moment ago alone.
        TEMP_FILES_DAYS.store(90, Ordering::SeqCst);
        LAST_SWEEP_MS.store(0, Ordering::SeqCst);
        sweep_expired(dir.path());
        assert!(
            file.exists(),
            "a file just written must survive the sweep; wiping the folder is what this replaced"
        );

        // Zero days makes everything already older than the limit. Stored
        // straight into the atomic because `set_temp_files_days` clamps to at
        // least one day, which is the right floor for a real setting and the
        // wrong one for showing that expiry happens at all.
        TEMP_FILES_DAYS.store(0, Ordering::SeqCst);
        LAST_SWEEP_MS.store(0, Ordering::SeqCst);
        sweep_expired(dir.path());
        assert!(!file.exists(), "a file past its age must be removed");

        TEMP_FILES_DAYS.store(7, Ordering::SeqCst);
        LAST_SWEEP_MS.store(0, Ordering::SeqCst);
    }

    /// The throttle exists so a long-running process still expires files
    /// without stat-ing the folder on every drag; it must not skip the first
    /// sweep of a session.
    #[test]
    fn sweep_is_throttled_after_the_first_run() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("stale.png");
        std::fs::write(&file, b"x").unwrap();

        TEMP_FILES_DAYS.store(0, Ordering::SeqCst);
        LAST_SWEEP_MS.store(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
            Ordering::SeqCst,
        );
        sweep_expired(dir.path());
        assert!(file.exists(), "a sweep that just ran must not run again");

        TEMP_FILES_DAYS.store(7, Ordering::SeqCst);
        LAST_SWEEP_MS.store(0, Ordering::SeqCst);
    }

    use super::*;
    use tempfile::tempdir;
    // Only the header-layout test needs POINT, so it lives here rather than in
    // the main imports (which would warn unused in non-test builds).
    use windows::Win32::Foundation::POINT;

    fn item(id: i64, title: Option<&str>, ext: Option<&str>, preview: Option<&str>) -> ItemDto {
        ItemDto {
            id,
            kind: Kind::Other,
            sub_kind: None,
            title: title.map(String::from),
            preview_text: preview.map(String::from),
            thumb_url: None,
            animated_url: None,
            ext: ext.map(String::from),
            byte_size: 0,
            width: None,
            height: None,
            duration_ms: None,
            created_at: 0,
            pinned: false,
            is_reference: false,
            ref_path: None,
            source_app: None,
            copy_count: 1,
            missing: false,
            file_names: Vec::new(),
        }
    }

    #[test]
    fn test_cf_hdrop_single_path() {
        let path = PathBuf::from(r"C:\Users\me\Pictures\shot.png");
        let buf = build_cf_hdrop(std::slice::from_ref(&path)).unwrap();

        // Header: pFiles == 20, fNC == 0, fWide == 1.
        assert_eq!(u32::from_le_bytes(buf[0..4].try_into().unwrap()), 20);
        assert_eq!(i32::from_le_bytes(buf[4..8].try_into().unwrap()), 0);
        assert_eq!(i32::from_le_bytes(buf[8..12].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(buf[12..16].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(buf[16..20].try_into().unwrap()), 1);

        // Wide section: the path, one null, then one extra null (double null
        // termination of the list).
        let expected_units: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .chain(std::iter::once(0))
            .collect();
        assert_eq!(buf.len(), 20 + expected_units.len() * 2);
        for (i, unit) in expected_units.iter().enumerate() {
            let off = 20 + i * 2;
            assert_eq!(
                u16::from_le_bytes(buf[off..off + 2].try_into().unwrap()),
                *unit
            );
        }
        // The last two u16s are both zero.
        let tail = &buf[buf.len() - 4..];
        assert_eq!(tail, &[0u8, 0, 0, 0]);
    }

    #[test]
    fn test_cf_hdrop_three_paths() {
        let paths = [
            PathBuf::from(r"C:\a.txt"),
            PathBuf::from(r"D:\b\b.txt"),
            PathBuf::from(r"E:\c.png"),
        ];
        let buf = build_cf_hdrop(&paths).unwrap();

        // The whole wide section: each path null-terminated, plus a final null.
        let mut expected: Vec<u16> = Vec::new();
        for p in &paths {
            expected.extend(p.as_os_str().encode_wide());
            expected.push(0);
        }
        expected.push(0);
        assert_eq!(buf.len(), 20 + expected.len() * 2);
        for (i, unit) in expected.iter().enumerate() {
            let off = 20 + i * 2;
            assert_eq!(
                u16::from_le_bytes(buf[off..off + 2].try_into().unwrap()),
                *unit
            );
        }
        // Path boundaries are where we pushed nulls: every path round-trips.
        let mut off = 20;
        for p in &paths {
            let units = p.as_os_str().encode_wide().count();
            let path_bytes = &buf[off..off + units * 2];
            let decoded: Vec<u16> = path_bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            assert_eq!(String::from_utf16_lossy(&decoded), p.to_string_lossy());
            off += units * 2 + 2; // + the per-path null
        }
    }

    #[test]
    fn test_cf_hdrop_unicode_path() {
        let path = PathBuf::from(r"C:\tmp\фото.png");
        let buf = build_cf_hdrop(std::slice::from_ref(&path)).unwrap();
        let units: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .chain(std::iter::once(0))
            .collect();
        assert_eq!(buf.len(), 20 + units.len() * 2);
        for (i, unit) in units.iter().enumerate() {
            let off = 20 + i * 2;
            assert_eq!(
                u16::from_le_bytes(buf[off..off + 2].try_into().unwrap()),
                *unit
            );
        }
    }

    #[test]
    fn test_cf_hdrop_header_matches_dropfiles_layout() {
        assert_eq!(size_of::<DROPFILES>(), 20);
        let buf = build_cf_hdrop(&[PathBuf::from(r"C:\x.txt")]).unwrap();
        let header = DROPFILES {
            pFiles: 20,
            pt: POINT { x: 0, y: 0 },
            fNC: BOOL(0),
            fWide: BOOL(1),
        };
        let mut expected = [0u8; 20];
        unsafe {
            // Sound: DROPFILES is repr(C, packed(1)) with no padding, so copying its 20 bytes reproduces the exact header layout.
            std::ptr::copy_nonoverlapping(
                &header as *const DROPFILES as *const u8,
                expected.as_mut_ptr(),
                20,
            );
        }
        assert_eq!(&buf[..20], &expected);
    }

    #[test]
    fn test_temp_name_prefers_title() {
        let it = item(1, Some("Quarterly Report"), Some("PDF"), None);
        assert_eq!(temp_file_name_on(&it, "2026-08-30"), "Quarterly Report.pdf");
    }

    #[test]
    fn test_temp_name_sanitizes_illegal_title_chars() {
        let it = item(1, Some("Q3: report* (final)?"), Some("TXT"), None);
        assert_eq!(
            temp_file_name_on(&it, "2026-08-30"),
            "Q3_ report_ (final)_.txt"
        );
    }

    #[test]
    fn test_temp_name_derived_from_preview() {
        let it = item(1, None, Some("TXT"), Some("hello world\nsecond line"));
        assert_eq!(temp_file_name_on(&it, "2026-08-30"), "hello world.txt");
    }

    #[test]
    fn test_temp_name_no_title_no_ext() {
        let it = item(1, None, None, None);
        assert_eq!(temp_file_name_on(&it, "2026-08-30"), "rebuffer-2026-08-30");
    }

    #[test]
    fn test_temp_name_image_fallback() {
        let mut it = item(1, None, Some("PNG"), None);
        it.kind = Kind::Image;
        assert_eq!(
            temp_file_name_on(&it, "2026-08-30"),
            "screenshot-2026-08-30.png"
        );
    }

    #[test]
    fn test_sanitize_reserved_names_and_trailing_dots() {
        assert_eq!(sanitize_stem("CON"), "_CON");
        assert_eq!(sanitize_stem("nul"), "_nul");
        assert_eq!(sanitize_stem("notes."), "notes");
        assert_eq!(sanitize_stem("notes...   "), "notes");
        assert_eq!(
            sanitize_stem("a<b>c:d\"e/f\\g|h?i*j"),
            "a_b_c_d_e_f_g_h_i_j"
        );
        assert_eq!(sanitize_stem(""), "");
        assert_eq!(sanitize_stem("..."), "");
    }

    #[test]
    fn test_suffixed_keeps_extension() {
        assert_eq!(suffixed("foo.png", 1), "foo-1.png");
        assert_eq!(suffixed("foo", 1), "foo-1");
        assert_eq!(suffixed("no.ext", 7), "no-7.ext");
    }

    #[test]
    fn test_format_date() {
        assert_eq!(format_date(0), "1970-01-01");
        assert_eq!(format_date(20_695), "2026-08-30");
        assert_eq!(format_date(365), "1971-01-01");
        // 1970-01-01 + 19448 days is 2023-04-01; the previous expectation
        // here was simply miscounted.
        assert_eq!(format_date(19_448), "2023-04-01");
    }

    #[test]
    fn test_materialize_writes_once_and_reuses_the_file() {
        let dir = tempdir().unwrap();
        let blob = dir.path().join("blob-src");
        std::fs::write(&blob, b"payload").unwrap();

        let first = materialize_into(dir.path(), "shot.png", &blob).unwrap();
        assert_eq!(std::fs::read(&first).unwrap(), b"payload");
        let written_at = std::fs::metadata(&first).unwrap().modified().unwrap();

        // Same name, same bytes: the file must be left exactly as it is, so its
        // retention clock is not restarted and nothing is swapped out from
        // under a program that has it open.
        let second = materialize_into(dir.path(), "shot.png", &blob).unwrap();
        assert_eq!(second, first);
        assert_eq!(
            std::fs::metadata(&second).unwrap().modified().unwrap(),
            written_at
        );
    }

    #[test]
    fn test_materialize_replaces_a_file_whose_content_no_longer_matches() {
        let dir = tempdir().unwrap();
        let blob = dir.path().join("blob-src");
        std::fs::write(&blob, b"new").unwrap();
        std::fs::write(dir.path().join("shot.png"), b"stale").unwrap();

        let out = materialize_into(dir.path(), "shot.png", &blob).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"new");
    }

    /// A name belongs to one item for good. The second item wanting the same
    /// base name is given a suffixed one, and — the half a filesystem check
    /// cannot cover — the first item keeps its name even after its file is
    /// deleted, so the name can never be handed over.
    #[test]
    fn test_extracted_name_is_assigned_once_and_never_reused() {
        let store_dir = tempdir().unwrap();
        let store = crate::store::Store::open(store_dir.path()).unwrap();
        let out = tempdir().unwrap();

        let a = store
            .insert_capture(crate::capture::Capture::text("first"))
            .unwrap();
        let b = store
            .insert_capture(crate::capture::Capture::text("second"))
            .unwrap();
        let blob_a = out.path().join("a-src");
        let blob_b = out.path().join("b-src");
        std::fs::write(&blob_a, b"aaa").unwrap();
        std::fs::write(&blob_b, b"bbb").unwrap();

        let name_a = extracted_name(&store, out.path(), &blob_a, &a).unwrap();
        let name_b = extracted_name(&store, out.path(), &blob_b, &b).unwrap();
        assert_ne!(name_a, name_b, "two items must never share one name");

        // Asked again, each item gets the very same name back.
        assert_eq!(
            extracted_name(&store, out.path(), &blob_a, &a).unwrap(),
            name_a
        );
        assert_eq!(
            extracted_name(&store, out.path(), &blob_b, &b).unwrap(),
            name_b
        );

        // And after the file is gone, the name is still that item's alone: a
        // third item asking for the same base name cannot be given it.
        let path_a = materialize_into(out.path(), &name_a, &blob_a).unwrap();
        std::fs::remove_file(&path_a).unwrap();
        let c = store
            .insert_capture(crate::capture::Capture::text("third"))
            .unwrap();
        let blob_c = out.path().join("c-src");
        std::fs::write(&blob_c, b"ccc").unwrap();
        let name_c = extracted_name(&store, out.path(), &blob_c, &c).unwrap();
        assert_ne!(name_c, name_a, "a deleted file must not free its name");
        assert_eq!(
            extracted_name(&store, out.path(), &blob_a, &a).unwrap(),
            name_a,
            "and the original item still answers with it"
        );
    }

    /// A file left in the folder by a version that did not record names must
    /// not be overwritten by whichever item happens to ask first.
    #[test]
    fn test_extracted_name_steps_around_an_unrecorded_file() {
        let store_dir = tempdir().unwrap();
        let store = crate::store::Store::open(store_dir.path()).unwrap();
        let out = tempdir().unwrap();
        let item = store
            .insert_capture(crate::capture::Capture::text("hello"))
            .unwrap();

        let blob = out.path().join("src");
        std::fs::write(&blob, b"mine").unwrap();
        let base = temp_file_name(&item);
        std::fs::write(out.path().join(&base), b"someone else's").unwrap();

        let name = extracted_name(&store, out.path(), &blob, &item).unwrap();
        assert_ne!(name, base, "an unrecognised file must not be taken over");
        assert_eq!(
            std::fs::read(out.path().join(&base)).unwrap(),
            b"someone else's"
        );
    }
}
