//! C99 / C++17 ABI for `gc-iso`: Dolphin SDK `DVD*` async/sync API and
//! `gc_dvd_*` host lifecycle, overlay, and thread-safe synchronous file access.
//!
//! Functions in this module are plain `extern "C"` Rust symbols (not
//! `#[no_mangle]`), so normal Rust consumers can enable `--all-features`
//! without colliding with global linker symbols. Invoke [`crate::export_c_api!`]
//! once from a `staticlib`/`cdylib` crate (such as `bindings/c` or a
//! single-staticlib host) to export all `#[unsafe(no_mangle)]` C ABI symbols.

use std::cell::UnsafeCell;
use std::collections::{HashSet, VecDeque};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::mem::{align_of, offset_of, size_of};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use crate::dvd::{DiskId, DvdDisc, DvdFileHandle, OverlaySpec};

/// Full C99 / C++17 header matching this FFI module (`include/gc_iso.h`).
pub const C_HEADER: &str = include_str!("../include/gc_iso.h");

unsafe extern "C" {
    fn malloc(size: usize) -> *mut c_void;
    fn free(ptr: *mut c_void);
}

// ---------------------------------------------------------------------------
// Dolphin SDK constants & C ABI structures (matching <dolphin/dvd.h>)
// ---------------------------------------------------------------------------

/// Dolphin DVD result: operation succeeded.
pub const DVD_RESULT_GOOD: i32 = 0;
/// Dolphin DVD result: fatal error.
pub const DVD_RESULT_FATAL_ERROR: i32 = -1;
/// Dolphin DVD result: command ignored.
pub const DVD_RESULT_IGNORED: i32 = -2;
/// Dolphin DVD result: command canceled.
pub const DVD_RESULT_CANCELED: i32 = -6;

/// Dolphin DVD state: fatal error.
pub const DVD_STATE_FATAL_ERROR: i32 = -1;
/// Dolphin DVD state: idle / completed.
pub const DVD_STATE_END: i32 = 0;
/// Dolphin DVD state: actively transferring.
pub const DVD_STATE_BUSY: i32 = 1;
/// Dolphin DVD state: queued, waiting for worker.
pub const DVD_STATE_WAITING: i32 = 2;
/// Dolphin DVD state: no disc open.
pub const DVD_STATE_NO_DISK: i32 = 4;
/// Dolphin DVD state: command ignored.
pub const DVD_STATE_IGNORED: i32 = 9;
/// Dolphin DVD state: command canceled.
pub const DVD_STATE_CANCELED: i32 = 10;

const DVD_COMMAND_READ: u32 = 1;
const DVD_COMMAND_SEEK: u32 = 2;
const DVD_COMMAND_BSREAD: u32 = 4;
const DVD_COMMAND_INITSTREAM: u32 = 6;
const DVD_COMMAND_REQUEST_AUDIO_ERROR: u32 = 9;
const DVD_COMMAND_REQUEST_PLAY_ADDR: u32 = 10;
const DVD_COMMAND_REQUEST_START_ADDR: u32 = 11;
const DVD_COMMAND_REQUEST_LENGTH: u32 = 12;
const DVD_COMMAND_BS_CHANGE_DISK: u32 = 15;

const TRUE: c_int = 1;
const FALSE: c_int = 0;

/// Dolphin `DVDCBCallback` function pointer type.
pub type DVDCBCallback = unsafe extern "C" fn(result: i32, block: *mut DVDCommandBlock);
/// Dolphin `DVDCallback` function pointer type.
pub type DVDCallback = unsafe extern "C" fn(result: i32, file_info: *mut DVDFileInfo);

/// Dolphin `DVDDiskID` (32 bytes, matching `<dolphin/dvd.h>`).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct DVDDiskID {
    /// Four-byte game code.
    pub game_name: [u8; 4],
    /// Two-byte publisher code.
    pub company: [u8; 2],
    /// Multi-disc index.
    pub disk_number: u8,
    /// Disc revision.
    pub game_version: u8,
    /// Audio streaming enabled flag.
    pub streaming: u8,
    /// Audio streaming buffer size.
    pub streaming_buf_size: u8,
    /// Reserved trailing bytes.
    pub padding: [u8; 22],
}

impl From<DiskId> for DVDDiskID {
    fn from(id: DiskId) -> Self {
        Self {
            game_name: id.game_name,
            company: id.company,
            disk_number: id.disk_number,
            game_version: id.game_version,
            streaming: id.streaming,
            streaming_buf_size: id.streaming_buf_size,
            padding: id.padding,
        }
    }
}

/// Dolphin `DVDCommandBlock` (matching `<dolphin/dvd.h>`).
#[repr(C)]
pub struct DVDCommandBlock {
    /// Intrusive queue next pointer.
    pub next: *mut DVDCommandBlock,
    /// Intrusive queue previous pointer.
    pub prev: *mut DVDCommandBlock,
    /// Active `DVD_COMMAND_*` opcode.
    pub command: u32,
    /// Current `DVD_STATE_*` status (atomic for cross-thread polling).
    pub state: AtomicI32,
    /// Byte offset within file or disc.
    pub offset: u32,
    /// Requested transfer length in bytes.
    pub length: u32,
    /// Caller destination buffer pointer.
    pub addr: *mut c_void,
    /// Current transfer chunk size in bytes.
    pub curr_transfer_size: u32,
    /// Bytes transferred so far (atomic for cross-thread polling).
    pub transferred_size: AtomicU32,
    /// Optional expected disk ID pointer.
    pub id: *mut DVDDiskID,
    /// Completion callback.
    pub callback: Option<DVDCBCallback>,
    /// Caller-owned opaque user data.
    pub user_data: *mut c_void,
}

/// Dolphin `DVDFileInfo` (matching `<dolphin/dvd.h>` with `TARGET_PC` host handle).
#[repr(C)]
pub struct DVDFileInfo {
    /// Embedded command block (always at offset 0).
    pub cb: DVDCommandBlock,
    /// Starting address (unused on host; always 0).
    pub start_addr: u32,
    /// File length in bytes.
    pub length: u32,
    /// High-level file completion callback.
    pub callback: Option<DVDCallback>,
    /// Opaque host file handle (`auroraHandle` in `<dolphin/dvd.h>`).
    pub handle: *mut c_void,
}

/// Dolphin `DVDDir` directory iterator state (matching `<dolphin/dvd.h>`).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct DVDDir {
    /// `EntryNum` of the opened directory.
    pub entry_num: u32,
    /// Current flat FST index cursor.
    pub location: u32,
    /// Exclusive end flat FST index of the directory subtree.
    pub next: u32,
}

/// Dolphin `DVDDirEntry` returned by `DVDReadDir` (matching `<dolphin/dvd.h>`).
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct DVDDirEntry {
    /// Public `EntryNum` of this entry.
    pub entry_num: u32,
    /// Non-zero if this entry is a directory.
    pub is_dir: c_int,
    /// NUL-terminated entry name (arena-backed; remains valid across overlay rebuilds).
    pub name: *mut c_char,
}

/// Dolphin `DVDDriveInfo` (32 bytes, matching `<dolphin/dvd.h>`).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct DVDDriveInfo {
    /// Drive revision level.
    pub revision_level: u16,
    /// Drive device code.
    pub device_code: u16,
    /// Drive release date (BCD).
    pub release_date: u32,
    /// Reserved padding.
    pub padding: [u8; 24],
}

/// Host overlay file descriptor passed to [`gc_dvd_overlay_files`].
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct GcOverlayFile {
    /// Disc path (e.g. `"/PlFxNr.dat"`), matched case-insensitively.
    pub disc_path: *const c_char,
    /// Host filesystem path.
    pub host_path: *const c_char,
    /// File size in bytes exposed through the FST.
    pub size: usize,
}

/// Host file listing entry returned by [`gc_dvd_list_files`].
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct GcDvdFile {
    /// `malloc`-allocated canonical path (`"/dir/name"`).
    pub path: *mut c_char,
}

/// Write-tracking hook invoked before DMA-style reads write to caller memory.
pub type GcDvdTouchFn = unsafe extern "C" fn(addr: *mut c_void, len: usize);
/// Notification hook invoked whenever an async completion is queued for delivery.
pub type GcDvdAsyncPostFn = unsafe extern "C" fn();

// Compile-time ABI layout assertions matching <dolphin/dvd.h> (both 32-bit and 64-bit).
const _: () = {
    const P: usize = size_of::<*mut c_void>();

    // DVDDiskID
    assert!(size_of::<DVDDiskID>() == 32);
    assert!(align_of::<DVDDiskID>() == 1);
    assert!(offset_of!(DVDDiskID, game_name) == 0);
    assert!(offset_of!(DVDDiskID, company) == 4);
    assert!(offset_of!(DVDDiskID, disk_number) == 6);
    assert!(offset_of!(DVDDiskID, game_version) == 7);
    assert!(offset_of!(DVDDiskID, streaming) == 8);
    assert!(offset_of!(DVDDiskID, streaming_buf_size) == 9);
    assert!(offset_of!(DVDDiskID, padding) == 10);

    // DVDCommandBlock
    assert!(offset_of!(DVDCommandBlock, next) == 0);
    assert!(offset_of!(DVDCommandBlock, prev) == P);
    assert!(offset_of!(DVDCommandBlock, command) == 2 * P);
    assert!(offset_of!(DVDCommandBlock, state) == 2 * P + 4);
    assert!(offset_of!(DVDCommandBlock, offset) == 2 * P + 8);
    assert!(offset_of!(DVDCommandBlock, length) == 2 * P + 12);
    assert!(offset_of!(DVDCommandBlock, addr) == 2 * P + 16);
    assert!(offset_of!(DVDCommandBlock, curr_transfer_size) == 3 * P + 16);
    assert!(offset_of!(DVDCommandBlock, transferred_size) == 3 * P + 20);
    assert!(offset_of!(DVDCommandBlock, id) == 3 * P + 24);
    assert!(offset_of!(DVDCommandBlock, callback) == 4 * P + 24);
    assert!(offset_of!(DVDCommandBlock, user_data) == 5 * P + 24);
    assert!(size_of::<DVDCommandBlock>() == 6 * P + 24);

    // DVDFileInfo
    assert!(offset_of!(DVDFileInfo, cb) == 0);
    assert!(offset_of!(DVDFileInfo, start_addr) == 6 * P + 24);
    assert!(offset_of!(DVDFileInfo, length) == 6 * P + 28);
    assert!(offset_of!(DVDFileInfo, callback) == 6 * P + 32);
    assert!(offset_of!(DVDFileInfo, handle) == 7 * P + 32);
    assert!(size_of::<DVDFileInfo>() == 8 * P + 32);

    // DVDDir
    assert!(size_of::<DVDDir>() == 12);
    assert!(offset_of!(DVDDir, entry_num) == 0);
    assert!(offset_of!(DVDDir, location) == 4);
    assert!(offset_of!(DVDDir, next) == 8);

    // DVDDirEntry
    assert!(offset_of!(DVDDirEntry, entry_num) == 0);
    assert!(offset_of!(DVDDirEntry, is_dir) == 4);
    assert!(offset_of!(DVDDirEntry, name) == 8);
    assert!(size_of::<DVDDirEntry>() == 8 + P);

    // DVDDriveInfo
    assert!(size_of::<DVDDriveInfo>() == 32);
    assert!(offset_of!(DVDDriveInfo, revision_level) == 0);
    assert!(offset_of!(DVDDriveInfo, device_code) == 2);
    assert!(offset_of!(DVDDriveInfo, release_date) == 4);
    assert!(offset_of!(DVDDriveInfo, padding) == 8);
};

// ---------------------------------------------------------------------------
// Global DVD subsystem & async worker
// ---------------------------------------------------------------------------

struct OpenHandle {
    source: Mutex<DvdFileHandle>,
}

struct Hooks {
    touch: Option<GcDvdTouchFn>,
    async_post: Option<GcDvdAsyncPostFn>,
}

struct DiscState {
    disc: Arc<DvdDisc>,
    auto_invalidation: c_int,
    auto_fatal: c_int,
}

struct WorkItem {
    block_ptr: usize,
    handle: Option<Arc<OpenHandle>>,
}

struct CompletedItem {
    callback: DVDCBCallback,
    result: i32,
    block_ptr: usize,
}

struct WorkerState {
    queue: VecDeque<WorkItem>,
    in_flight: Option<usize>,
    active_count: usize,
    canceled: HashSet<usize>,
    stop: bool,
}

struct DvdSubsystem {
    hooks: Mutex<Hooks>,
    disc: Mutex<Option<DiscState>>,
    // Synchronized storage whose stable address DVDGetCurrentDiskID() returns.
    disk_id_lock: Mutex<()>,
    disk_id: UnsafeCell<DVDDiskID>,
    worker_lock: Mutex<WorkerState>,
    worker_cv: Condvar,
    worker_thread: Mutex<Option<JoinHandle<()>>>,
    completed: Mutex<VecDeque<CompletedItem>>,
}

// Safety: raw pointers in WorkItem/CompletedItem follow the Dolphin DVD command
// block ownership protocol (caller owns block until state reaches
// END/FATAL/CANCELED or DVDClose drains it). `disk_id` writes are serialized
// by `disk_id_lock`.
unsafe impl Send for DvdSubsystem {}
unsafe impl Sync for DvdSubsystem {}

static SUBSYSTEM: LazyLock<DvdSubsystem> = LazyLock::new(|| DvdSubsystem {
    hooks: Mutex::new(Hooks {
        touch: None,
        async_post: None,
    }),
    disc: Mutex::new(None),
    disk_id_lock: Mutex::new(()),
    disk_id: UnsafeCell::new(DVDDiskID::default()),
    worker_lock: Mutex::new(WorkerState {
        queue: VecDeque::new(),
        in_flight: None,
        active_count: 0,
        canceled: HashSet::new(),
        stop: false,
    }),
    worker_cv: Condvar::new(),
    worker_thread: Mutex::new(None),
    completed: Mutex::new(VecDeque::new()),
});

fn dvd() -> &'static DvdSubsystem {
    &SUBSYSTEM
}

fn lock_unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn wait_unpoisoned<'a, T>(cv: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    cv.wait(guard).unwrap_or_else(|e| e.into_inner())
}

fn call_touch(addr: *mut c_void, len: usize) {
    if len == 0 || addr.is_null() {
        return;
    }
    if let Some(f) = lock_unpoisoned(&dvd().hooks).touch {
        unsafe { f(addr, len) };
    }
}

fn call_async_post() {
    if let Some(f) = lock_unpoisoned(&dvd().hooks).async_post {
        unsafe { f() };
    }
}

fn enqueue_completed(callback: Option<DVDCBCallback>, result: i32, block: *mut DVDCommandBlock) {
    if let Some(cb) = callback {
        let sub = dvd();
        lock_unpoisoned(&sub.completed).push_back(CompletedItem {
            callback: cb,
            result,
            block_ptr: block as usize,
        });
        call_async_post();
    }
}

fn cstr_to_pathbuf(ptr: *const c_char) -> Option<PathBuf> {
    if ptr.is_null() {
        return None;
    }
    let cstr = unsafe { CStr::from_ptr(ptr) };
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(OsStr::from_bytes(cstr.to_bytes())))
    }
    #[cfg(not(unix))]
    {
        cstr.to_str().ok().map(PathBuf::from)
    }
}

fn start_worker() -> bool {
    let sub = dvd();
    let mut handle_slot = lock_unpoisoned(&sub.worker_thread);
    if handle_slot.is_some() {
        return true;
    }
    {
        let mut ws = lock_unpoisoned(&sub.worker_lock);
        ws.stop = false;
    }
    match thread::Builder::new().name("gc-iso-dvd".into()).spawn(worker_loop) {
        Ok(join) => {
            *handle_slot = Some(join);
            true
        }
        Err(_) => false,
    }
}

fn stop_worker() {
    let sub = dvd();
    let join = lock_unpoisoned(&sub.worker_thread).take();
    {
        let mut ws = lock_unpoisoned(&sub.worker_lock);
        ws.stop = true;
        ws.queue.clear();
        ws.canceled.clear();
        ws.active_count = 0;
        sub.worker_cv.notify_all();
    }
    if let Some(j) = join {
        let _ = j.join();
    }
    lock_unpoisoned(&sub.completed).clear();
}

fn worker_loop() {
    let sub = dvd();
    loop {
        let item = {
            let mut ws = lock_unpoisoned(&sub.worker_lock);
            loop {
                if ws.stop {
                    return;
                }
                if let Some(next) = ws.queue.pop_front() {
                    if ws.canceled.remove(&next.block_ptr) {
                        ws.active_count = ws.active_count.saturating_sub(1);
                        sub.worker_cv.notify_all();
                        continue;
                    }
                    ws.in_flight = Some(next.block_ptr);
                    break next;
                }
                ws = wait_unpoisoned(&sub.worker_cv, ws);
            }
        };

        let block = item.block_ptr as *mut DVDCommandBlock;
        let (cmd, addr, length, offset, cb) = unsafe {
            let b = &*block;
            b.state.store(DVD_STATE_BUSY, Ordering::Release);
            (b.command, b.addr, b.length, b.offset, b.callback)
        };

        let (result, transferred) = match cmd {
            DVD_COMMAND_READ | DVD_COMMAND_BSREAD => {
                if length == 0 {
                    (0, 0u32)
                } else if addr.is_null() {
                    (DVD_RESULT_FATAL_ERROR, 0u32)
                } else if let Some(handle) = &item.handle {
                    let dst = unsafe { std::slice::from_raw_parts_mut(addr as *mut u8, length as usize) };
                    let mut src = lock_unpoisoned(&handle.source);
                    match src.read_at(u64::from(offset), dst) {
                        Ok(n) => (n as i32, n as u32),
                        Err(_) => (DVD_RESULT_FATAL_ERROR, 0),
                    }
                } else {
                    (DVD_RESULT_FATAL_ERROR, 0)
                }
            }
            DVD_COMMAND_SEEK => {
                if let Some(handle) = &item.handle {
                    let mut src = lock_unpoisoned(&handle.source);
                    match src.seek_to(u64::from(offset)) {
                        Ok(()) => (DVD_RESULT_GOOD, 0),
                        Err(_) => (DVD_RESULT_FATAL_ERROR, 0),
                    }
                } else {
                    (DVD_RESULT_FATAL_ERROR, 0)
                }
            }
            _ => (DVD_RESULT_IGNORED, 0),
        };

        // Publish final block state and enqueue any completion callback BEFORE
        // clearing in_flight / active_count and waking waiters.
        {
            let mut ws = lock_unpoisoned(&sub.worker_lock);
            let was_canceled = ws.canceled.remove(&item.block_ptr);
            if !was_canceled {
                let final_state = if result == DVD_RESULT_CANCELED {
                    DVD_STATE_CANCELED
                } else if result == DVD_RESULT_IGNORED {
                    DVD_STATE_IGNORED
                } else if result >= 0 {
                    DVD_STATE_END
                } else {
                    DVD_STATE_FATAL_ERROR
                };
                unsafe {
                    (*block).transferred_size.store(transferred, Ordering::Relaxed);
                    (*block).state.store(final_state, Ordering::Release);
                }
                if let Some(callback) = cb {
                    lock_unpoisoned(&sub.completed).push_back(CompletedItem {
                        callback,
                        result,
                        block_ptr: item.block_ptr,
                    });
                    call_async_post();
                }
            }
            ws.in_flight = None;
            ws.active_count = ws.active_count.saturating_sub(1);
            sub.worker_cv.notify_all();
        }
    }
}

fn enqueue_command(
    block: *mut DVDCommandBlock,
    command: u32,
    addr: *mut c_void,
    length: u32,
    offset: u32,
    callback: Option<DVDCBCallback>,
    handle: Option<Arc<OpenHandle>>,
) -> bool {
    if !start_worker() {
        return false;
    }
    unsafe {
        let b = &mut *block;
        b.command = command;
        b.addr = addr;
        b.length = length;
        b.offset = offset;
        b.curr_transfer_size = length;
        b.transferred_size.store(0, Ordering::Relaxed);
        b.callback = callback;
        b.state.store(DVD_STATE_WAITING, Ordering::Release);
    }

    let sub = dvd();
    let mut ws = lock_unpoisoned(&sub.worker_lock);
    ws.canceled.remove(&(block as usize));
    ws.active_count += 1;
    ws.queue.push_back(WorkItem {
        block_ptr: block as usize,
        handle,
    });
    sub.worker_cv.notify_one();
    true
}

fn wait_for_block(block: *const DVDCommandBlock) {
    let key = block as usize;
    let sub = dvd();
    let mut ws = lock_unpoisoned(&sub.worker_lock);
    while ws.in_flight == Some(key) || ws.queue.iter().any(|w| w.block_ptr == key) {
        ws = wait_unpoisoned(&sub.worker_cv, ws);
    }
}

fn retire_block(block: *mut DVDCommandBlock, mark_canceled: bool) {
    if block.is_null() {
        return;
    }
    let key = block as usize;
    let sub = dvd();
    {
        let mut ws = lock_unpoisoned(&sub.worker_lock);
        let before = ws.queue.len();
        ws.queue.retain(|w| w.block_ptr != key);
        let removed = before - ws.queue.len();
        ws.active_count = ws.active_count.saturating_sub(removed);
        if ws.in_flight == Some(key) {
            ws.canceled.insert(key);
            while ws.in_flight == Some(key) {
                ws = wait_unpoisoned(&sub.worker_cv, ws);
            }
        }
        ws.canceled.remove(&key);
        sub.worker_cv.notify_all();
    }
    lock_unpoisoned(&sub.completed).retain(|c| c.block_ptr != key);
    if mark_canceled {
        unsafe {
            (*block).state.store(DVD_STATE_CANCELED, Ordering::Release);
        }
    }
}

fn clone_file_handle(file_info: *const DVDFileInfo) -> Option<Arc<OpenHandle>> {
    let raw = unsafe { (*file_info).handle } as *const OpenHandle;
    if raw.is_null() {
        return None;
    }
    // Safety: `file_info.handle` holds an `Arc::into_raw` reference until `DVDClose`.
    unsafe {
        Arc::increment_strong_count(raw);
        Some(Arc::from_raw(raw))
    }
}

unsafe extern "C" fn cb_for_read_async(result: i32, block: *mut DVDCommandBlock) {
    let file_info = block as *mut DVDFileInfo; // cb is at offset 0 of DVDFileInfo
    if let Some(cb) = unsafe { (*file_info).callback } {
        unsafe { cb(result, file_info) };
    }
}

unsafe extern "C" fn cb_for_seek_async(result: i32, block: *mut DVDCommandBlock) {
    let file_info = block as *mut DVDFileInfo;
    if let Some(cb) = unsafe { (*file_info).callback } {
        unsafe { cb(result, file_info) };
    }
}

unsafe fn write_c_file_list(paths: &[CString], out_files: *mut *mut GcDvdFile, out_count: *mut usize) -> c_int {
    if paths.is_empty() {
        unsafe {
            *out_files = std::ptr::null_mut();
            *out_count = 0;
        }
        return TRUE;
    }
    let Some(array_bytes) = paths.len().checked_mul(size_of::<GcDvdFile>()) else {
        return FALSE;
    };
    let arr = unsafe { malloc(array_bytes) as *mut GcDvdFile };
    if arr.is_null() {
        return FALSE;
    }
    for (i, cpath) in paths.iter().enumerate() {
        let bytes = cpath.as_bytes_with_nul();
        let buf = unsafe { malloc(bytes.len()) as *mut c_char };
        if buf.is_null() {
            for j in 0..i {
                unsafe { free((*arr.add(j)).path as *mut c_void) };
            }
            unsafe { free(arr as *mut c_void) };
            return FALSE;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf as *mut u8, bytes.len());
            (*arr.add(i)).path = buf;
        }
    }
    unsafe {
        *out_files = arr;
        *out_count = paths.len();
    }
    TRUE
}

unsafe fn read_handle_to_malloc(handle: &mut DvdFileHandle, length: usize) -> *mut u8 {
    let alloc_len = length.max(1);
    let data = unsafe { malloc(alloc_len) as *mut u8 };
    if data.is_null() {
        return std::ptr::null_mut();
    }
    if length > 0 {
        let dst = unsafe { std::slice::from_raw_parts_mut(data, length) };
        match handle.read_at(0, dst) {
            Ok(got) if got >= length => {}
            _ => {
                unsafe { free(data as *mut c_void) };
                return std::ptr::null_mut();
            }
        }
    }
    data
}

// ---------------------------------------------------------------------------
// Host lifecycle API (gc_dvd_*)
// ---------------------------------------------------------------------------

/// Register optional write-tracking and async-completion notification hooks.
///
/// # Safety
/// Non-null function pointers must remain valid while the DVD subsystem is active.
pub unsafe extern "C" fn gc_dvd_set_hooks(touch: Option<GcDvdTouchFn>, async_post: Option<GcDvdAsyncPostFn>) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let mut h = lock_unpoisoned(&dvd().hooks);
        h.touch = touch;
        h.async_post = async_post;
    }));
}

/// Open a GameCube/Wii disc image. Returns `1` on success, `0` on failure.
///
/// # Safety
/// `disc_path` must be NULL or a valid NUL-terminated path string.
pub unsafe extern "C" fn gc_dvd_open(disc_path: *const c_char) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(path) = cstr_to_pathbuf(disc_path) else {
            return FALSE;
        };

        stop_worker();
        *lock_unpoisoned(&dvd().disc) = None;

        let Ok(disc) = DvdDisc::open(&path) else {
            return FALSE;
        };

        let disk_id = DVDDiskID::from(disc.disk_id());
        {
            let _guard = lock_unpoisoned(&dvd().disk_id_lock);
            unsafe { *dvd().disk_id.get() = disk_id };
        }

        *lock_unpoisoned(&dvd().disc) = Some(DiscState {
            disc: Arc::new(disc),
            auto_invalidation: FALSE,
            auto_fatal: FALSE,
        });
        if !start_worker() {
            *lock_unpoisoned(&dvd().disc) = None;
            return FALSE;
        }
        TRUE
    }))
    .unwrap_or(FALSE)
}

/// Stop the async DVD worker and close the active disc image.
///
/// # Safety
/// Must not race with live caller-owned pointers returned by `DVDGetDOLLocation`
/// or `DVDReadDir`.
pub unsafe extern "C" fn gc_dvd_close() {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        stop_worker();
        *lock_unpoisoned(&dvd().disc) = None;
        let _guard = lock_unpoisoned(&dvd().disk_id_lock);
        unsafe { *dvd().disk_id.get() = DVDDiskID::default() };
    }));
}

/// Replace the active overlay file table and rebuild the merged FST.
///
/// # Safety
/// If `count > 0`, `files` must point to `count` valid [`GcOverlayFile`] entries.
pub unsafe extern "C" fn gc_dvd_overlay_files(files: *const GcOverlayFile, count: usize) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let mut specs = Vec::with_capacity(count);
        if !files.is_null() && count > 0 {
            let slice = unsafe { std::slice::from_raw_parts(files, count) };
            for f in slice {
                if f.disc_path.is_null() || f.host_path.is_null() || f.size > u32::MAX as usize {
                    continue;
                }
                let Ok(disc_path) = unsafe { CStr::from_ptr(f.disc_path) }.to_str() else {
                    continue;
                };
                let Some(host_path) = cstr_to_pathbuf(f.host_path) else {
                    continue;
                };
                specs.push(OverlaySpec {
                    disc_path: disc_path.to_string(),
                    host_path,
                    size: f.size as u32,
                });
            }
        }
        let disc = lock_unpoisoned(&dvd().disc).as_ref().map(|s| Arc::clone(&s.disc));
        if let Some(disc) = disc {
            disc.apply_overlays(&specs);
        }
    }));
}

/// List every file in the active merged FST. Returns `1` on success, `0` on failure.
///
/// # Safety
/// `files` and `count` must be valid writable pointers.
pub unsafe extern "C" fn gc_dvd_list_files(files: *mut *mut GcDvdFile, count: *mut usize) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if files.is_null() || count.is_null() {
            return FALSE;
        }
        let disc = lock_unpoisoned(&dvd().disc).as_ref().map(|s| Arc::clone(&s.disc));
        let Some(disc) = disc else {
            return FALSE;
        };
        let cpaths: Vec<CString> = disc
            .list_files()
            .into_iter()
            .filter_map(|p| CString::new(p).ok())
            .collect();
        unsafe { write_c_file_list(&cpaths, files, count) }
    }))
    .unwrap_or(FALSE)
}

/// Read a disc or overlay file synchronously into a `malloc`-allocated buffer
/// (thread-safe). Writes byte size to `*size`. Returns NULL on error.
///
/// # Safety
/// `path` must be a valid NUL-terminated string and `size` must be writable.
pub unsafe extern "C" fn gc_dvd_read_file(path: *const c_char, size: *mut usize) -> *mut u8 {
    catch_unwind(AssertUnwindSafe(|| {
        if path.is_null() || size.is_null() {
            return std::ptr::null_mut();
        }
        let Ok(path_str) = unsafe { CStr::from_ptr(path) }.to_str() else {
            return std::ptr::null_mut();
        };
        let disc = lock_unpoisoned(&dvd().disc).as_ref().map(|s| Arc::clone(&s.disc));
        let Some(disc) = disc else {
            return std::ptr::null_mut();
        };
        let Ok((mut handle, length)) = disc.open_file(path_str) else {
            return std::ptr::null_mut();
        };
        let data = unsafe { read_handle_to_malloc(&mut handle, length as usize) };
        if !data.is_null() {
            unsafe { *size = length as usize };
        }
        data
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// Free a buffer returned by [`gc_dvd_read_file`]. Safe to call with NULL.
///
/// # Safety
/// `ptr` must be NULL or a pointer previously returned by [`gc_dvd_read_file`].
pub unsafe extern "C" fn gc_dvd_free(ptr: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !ptr.is_null() {
            unsafe { free(ptr) };
        }
    }));
}

/// Free a file list returned by [`gc_dvd_list_files`]. Safe to call with NULL.
///
/// # Safety
/// `files` and `count` must match a previous successful [`gc_dvd_list_files`] call.
pub unsafe extern "C" fn gc_dvd_free_file_list(files: *mut GcDvdFile, count: usize) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !files.is_null() {
            for i in 0..count {
                let p = unsafe { (*files.add(i)).path };
                if !p.is_null() {
                    unsafe { free(p as *mut c_void) };
                }
            }
            unsafe { free(files as *mut c_void) };
        }
    }));
}

/// Block until the DVD worker thread has finished all queued commands.
///
/// # Safety
/// Always safe to call from any thread other than the DVD worker thread.
pub unsafe extern "C" fn gc_dvd_wait_idle() {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let sub = dvd();
        let mut ws = lock_unpoisoned(&sub.worker_lock);
        while ws.active_count > 0 {
            ws = wait_unpoisoned(&sub.worker_cv, ws);
        }
    }));
}

/// Deliver completed async DVD callbacks on the caller's thread. Returns count.
///
/// # Safety
/// Caller-registered callbacks must be safe to invoke on the calling thread.
pub unsafe extern "C" fn gc_dvd_deliver() -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let sub = dvd();
        let mut delivered = 0;
        loop {
            let next = lock_unpoisoned(&sub.completed).pop_front();
            match next {
                Some(done) => {
                    delivered += 1;
                    unsafe { (done.callback)(done.result, done.block_ptr as *mut DVDCommandBlock) };
                }
                None => return delivered,
            }
        }
    }))
    .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Dolphin SDK DVD* API
// ---------------------------------------------------------------------------

/// Dolphin `DVDInit` (no-op on host).
///
/// # Safety
/// Always safe to call from C/C++ or Rust.
pub unsafe extern "C" fn dvd_init() {}

/// Dolphin `DVDReset` (no-op on host).
///
/// # Safety
/// Always safe to call from C/C++ or Rust.
pub unsafe extern "C" fn dvd_reset() {}

/// Dolphin `DVDResetRequired` (always returns `0`).
///
/// # Safety
/// Always safe to call from C/C++ or Rust.
pub unsafe extern "C" fn dvd_reset_required() -> c_int {
    FALSE
}

/// Dolphin `DVDPause` (no-op on host).
///
/// # Safety
/// Always safe to call from C/C++ or Rust.
pub unsafe extern "C" fn dvd_pause() {}

/// Dolphin `DVDResume` (no-op on host).
///
/// # Safety
/// Always safe to call from C/C++ or Rust.
pub unsafe extern "C" fn dvd_resume() {}

/// Dolphin `DVDGetDriveStatus`.
///
/// # Safety
/// Always safe to call from C/C++ or Rust.
pub unsafe extern "C" fn dvd_get_drive_status() -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if lock_unpoisoned(&dvd().disc).is_some() {
            DVD_STATE_END
        } else {
            DVD_STATE_NO_DISK
        }
    }))
    .unwrap_or(DVD_STATE_FATAL_ERROR)
}

/// Dolphin `DVDCheckDisk`.
///
/// # Safety
/// Always safe to call from C/C++ or Rust.
pub unsafe extern "C" fn dvd_check_disk() -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if lock_unpoisoned(&dvd().disc).is_some() {
            TRUE
        } else {
            FALSE
        }
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDGetCurrentDiskID`.
///
/// # Safety
/// Always safe to call; callers must not concurrently mutate the returned
/// [`DVDDiskID`] while [`gc_dvd_open`] or [`gc_dvd_close`] runs.
pub unsafe extern "C" fn dvd_get_current_disk_id() -> *mut DVDDiskID {
    catch_unwind(AssertUnwindSafe(|| {
        let _guard = lock_unpoisoned(&dvd().disk_id_lock);
        dvd().disk_id.get()
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// Dolphin `DVDGetDOLLocation`.
///
/// # Safety
/// `out_size` must be NULL or writable. The returned pointer stays valid until
/// [`gc_dvd_close`] or a subsequent [`gc_dvd_open`].
pub unsafe extern "C" fn dvd_get_dol_location(out_size: *mut i32) -> *const u8 {
    catch_unwind(AssertUnwindSafe(|| {
        let guard = lock_unpoisoned(&dvd().disc);
        let Some(state) = &*guard else {
            if !out_size.is_null() {
                unsafe { *out_size = 0 };
            }
            return std::ptr::null();
        };
        let dol = state.disc.dol_bytes();
        if !out_size.is_null() {
            unsafe { *out_size = dol.len() as i32 };
        }
        if dol.is_empty() { std::ptr::null() } else { dol.as_ptr() }
    }))
    .unwrap_or(std::ptr::null())
}

/// Dolphin `DVDGetCommandBlockStatus`.
///
/// # Safety
/// `block` must be NULL or point to a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_get_command_block_status(block: *const DVDCommandBlock) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if block.is_null() {
            return DVD_STATE_END;
        }
        unsafe { (*block).state.load(Ordering::Acquire) }
    }))
    .unwrap_or(DVD_STATE_FATAL_ERROR)
}

/// Dolphin `DVDGetFileInfoStatus`.
///
/// # Safety
/// `file_info` must be NULL or point to a valid [`DVDFileInfo`].
pub unsafe extern "C" fn dvd_get_file_info_status(file_info: *const DVDFileInfo) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if file_info.is_null() {
            return DVD_STATE_END;
        }
        unsafe { (*file_info).cb.state.load(Ordering::Acquire) }
    }))
    .unwrap_or(DVD_STATE_FATAL_ERROR)
}

/// Dolphin `DVDGetTransferredSize`.
///
/// # Safety
/// `file_info` must be NULL or point to a valid [`DVDFileInfo`].
pub unsafe extern "C" fn dvd_get_transferred_size(file_info: *mut DVDFileInfo) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if file_info.is_null() {
            return 0;
        }
        unsafe { (*file_info).cb.transferred_size.load(Ordering::Relaxed) as i32 }
    }))
    .unwrap_or(0)
}

/// Dolphin `DVDSetAutoInvalidation`.
///
/// # Safety
/// Always safe to call from C/C++ or Rust.
pub unsafe extern "C" fn dvd_set_auto_invalidation(auto_inval: c_int) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let mut guard = lock_unpoisoned(&dvd().disc);
        if let Some(state) = &mut *guard {
            let prev = state.auto_invalidation;
            state.auto_invalidation = auto_inval;
            prev
        } else {
            FALSE
        }
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDSetAutoFatalMessaging`.
///
/// # Safety
/// Always safe to call from C/C++ or Rust.
pub unsafe extern "C" fn dvd_set_auto_fatal_messaging(enable: c_int) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let mut guard = lock_unpoisoned(&dvd().disc);
        if let Some(state) = &mut *guard {
            let prev = state.auto_fatal;
            state.auto_fatal = enable;
            prev
        } else {
            FALSE
        }
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDConvertPathToEntrynum`.
///
/// # Safety
/// `path_ptr` must be NULL or a valid NUL-terminated string.
pub unsafe extern "C" fn dvd_convert_path_to_entrynum(path_ptr: *const c_char) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if path_ptr.is_null() {
            return -1;
        }
        let Ok(path) = unsafe { CStr::from_ptr(path_ptr) }.to_str() else {
            return -1;
        };
        let disc = lock_unpoisoned(&dvd().disc).as_ref().map(|s| Arc::clone(&s.disc));
        let Some(disc) = disc else {
            return -1;
        };
        disc.path_to_entrynum(path).unwrap_or(-1)
    }))
    .unwrap_or(-1)
}

/// Dolphin `DVDConvertEntrynumToPath`.
///
/// # Safety
/// `path` must be writable for `maxlen` bytes if non-null.
pub unsafe extern "C" fn dvd_convert_entrynum_to_path(entrynum: i32, path: *mut c_char, maxlen: u32) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if path.is_null() || maxlen == 0 {
            return FALSE;
        }
        unsafe { *path = 0 };
        let disc = lock_unpoisoned(&dvd().disc).as_ref().map(|s| Arc::clone(&s.disc));
        let Some(disc) = disc else {
            return FALSE;
        };
        let fst = disc.fst_lock();
        let Some((idx, _)) = fst.entry_by_num(entrynum) else {
            return FALSE;
        };
        let full = fst.build_path(idx);
        let bytes = full.as_bytes();
        let copy_len = bytes.len().min((maxlen - 1) as usize);
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), path as *mut u8, copy_len);
            *path.add(copy_len) = 0;
        }
        if bytes.len() < maxlen as usize { TRUE } else { FALSE }
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDFastOpen`.
///
/// # Safety
/// `file_info` must be NULL or a valid writable [`DVDFileInfo`].
pub unsafe extern "C" fn dvd_fast_open(entrynum: i32, file_info: *mut DVDFileInfo) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if file_info.is_null() {
            return FALSE;
        }
        let disc = lock_unpoisoned(&dvd().disc).as_ref().map(|s| Arc::clone(&s.disc));
        let Some(disc) = disc else {
            return FALSE;
        };
        let Ok((handle, length)) = disc.open_entry(entrynum) else {
            return FALSE;
        };
        let arc = Arc::new(OpenHandle {
            source: Mutex::new(handle),
        });
        unsafe {
            let fi = &mut *file_info;
            fi.start_addr = 0;
            fi.length = length;
            fi.callback = None;
            fi.cb.transferred_size.store(0, Ordering::Relaxed);
            fi.cb.state.store(DVD_STATE_END, Ordering::Release);
            fi.handle = Arc::into_raw(arc) as *mut c_void;
        }
        TRUE
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDOpen`.
///
/// # Safety
/// `file_name` must be a valid NUL-terminated string and `file_info` writable.
pub unsafe extern "C" fn dvd_open(file_name: *const c_char, file_info: *mut DVDFileInfo) -> c_int {
    let entrynum = unsafe { dvd_convert_path_to_entrynum(file_name) };
    if entrynum < 0 {
        return FALSE;
    }
    unsafe { dvd_fast_open(entrynum, file_info) }
}

/// Dolphin `DVDClose`.
///
/// # Safety
/// `file_info` must be NULL or previously opened with [`dvd_open`] / [`dvd_fast_open`].
pub unsafe extern "C" fn dvd_close(file_info: *mut DVDFileInfo) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if file_info.is_null() {
            return FALSE;
        }
        unsafe {
            retire_block(&mut (*file_info).cb, false);
            let raw = (*file_info).handle as *const OpenHandle;
            (*file_info).handle = std::ptr::null_mut();
            if !raw.is_null() {
                drop(Arc::from_raw(raw));
            }
            (*file_info).cb.state.store(DVD_STATE_END, Ordering::Release);
        }
        TRUE
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDReadAsyncPrio`.
///
/// # Safety
/// `file_info` and `addr` (for `length` bytes) must remain valid until the read
/// completes or is canceled via [`dvd_cancel`] / [`dvd_close`].
pub unsafe extern "C" fn dvd_read_async_prio(
    file_info: *mut DVDFileInfo,
    addr: *mut c_void,
    length: i32,
    offset: i32,
    callback: Option<DVDCallback>,
    _prio: i32,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if file_info.is_null() || addr.is_null() || length < 0 || offset < 0 {
            return FALSE;
        }
        call_touch(addr, length as usize);
        let handle = clone_file_handle(file_info);
        unsafe {
            (*file_info).callback = callback;
            let cb: Option<DVDCBCallback> = if callback.is_some() {
                Some(cb_for_read_async)
            } else {
                None
            };
            if enqueue_command(
                &mut (*file_info).cb,
                DVD_COMMAND_READ,
                addr,
                length as u32,
                offset as u32,
                cb,
                handle,
            ) {
                TRUE
            } else {
                FALSE
            }
        }
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDReadPrio`.
///
/// # Safety
/// `file_info` must be valid and `addr` writable for `length` bytes.
pub unsafe extern "C" fn dvd_read_prio(
    file_info: *mut DVDFileInfo,
    addr: *mut c_void,
    length: i32,
    offset: i32,
    prio: i32,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if unsafe { dvd_read_async_prio(file_info, addr, length, offset, None, prio) } == FALSE {
            return DVD_RESULT_FATAL_ERROR;
        }
        unsafe {
            wait_for_block(&(*file_info).cb);
            let state = (*file_info).cb.state.load(Ordering::Acquire);
            if state == DVD_STATE_END {
                (*file_info).cb.transferred_size.load(Ordering::Relaxed) as i32
            } else if state == DVD_STATE_CANCELED {
                DVD_RESULT_CANCELED
            } else {
                DVD_RESULT_FATAL_ERROR
            }
        }
    }))
    .unwrap_or(DVD_RESULT_FATAL_ERROR)
}

/// Dolphin `DVDSeekAsyncPrio`.
///
/// # Safety
/// `file_info` must remain valid until the seek completes or is canceled.
pub unsafe extern "C" fn dvd_seek_async_prio(
    file_info: *mut DVDFileInfo,
    offset: i32,
    callback: Option<DVDCallback>,
    _prio: i32,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if file_info.is_null() || offset < 0 {
            return FALSE;
        }
        let handle = clone_file_handle(file_info);
        unsafe {
            (*file_info).callback = callback;
            let cb: Option<DVDCBCallback> = if callback.is_some() {
                Some(cb_for_seek_async)
            } else {
                None
            };
            if enqueue_command(
                &mut (*file_info).cb,
                DVD_COMMAND_SEEK,
                std::ptr::null_mut(),
                0,
                offset as u32,
                cb,
                handle,
            ) {
                TRUE
            } else {
                FALSE
            }
        }
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDSeekPrio`.
///
/// # Safety
/// `file_info` must be valid.
pub unsafe extern "C" fn dvd_seek_prio(file_info: *mut DVDFileInfo, offset: i32, prio: i32) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if unsafe { dvd_seek_async_prio(file_info, offset, None, prio) } == FALSE {
            return DVD_RESULT_FATAL_ERROR;
        }
        unsafe {
            wait_for_block(&(*file_info).cb);
            let state = (*file_info).cb.state.load(Ordering::Acquire);
            if state == DVD_STATE_END {
                DVD_RESULT_GOOD
            } else if state == DVD_STATE_CANCELED {
                DVD_RESULT_CANCELED
            } else {
                DVD_RESULT_FATAL_ERROR
            }
        }
    }))
    .unwrap_or(DVD_RESULT_FATAL_ERROR)
}

/// Dolphin `DVDGetCurrentDir`.
///
/// # Safety
/// `path` must be writable for `maxlen` bytes if non-null.
pub unsafe extern "C" fn dvd_get_current_dir(path: *mut c_char, maxlen: u32) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if path.is_null() || maxlen == 0 {
            return FALSE;
        }
        let disc = lock_unpoisoned(&dvd().disc).as_ref().map(|s| Arc::clone(&s.disc));
        let cur = disc
            .as_ref()
            .map(|d| d.fst_lock().current_path().to_owned())
            .unwrap_or_else(|| "/".to_owned());
        let bytes = cur.as_bytes();
        let copy_len = bytes.len().min((maxlen - 1) as usize);
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), path as *mut u8, copy_len);
            *path.add(copy_len) = 0;
        }
        TRUE
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDChangeDir`.
///
/// # Safety
/// `dir_name` must be NULL or a valid NUL-terminated string.
pub unsafe extern "C" fn dvd_change_dir(dir_name: *const c_char) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if dir_name.is_null() {
            return FALSE;
        }
        let Ok(name) = unsafe { CStr::from_ptr(dir_name) }.to_str() else {
            return FALSE;
        };
        let disc = lock_unpoisoned(&dvd().disc).as_ref().map(|s| Arc::clone(&s.disc));
        let Some(disc) = disc else {
            return FALSE;
        };
        let mut fst = disc.fst_lock();
        if fst.change_dir(name) { TRUE } else { FALSE }
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDFastOpenDir`.
///
/// # Safety
/// `dir` must be NULL or writable.
pub unsafe extern "C" fn dvd_fast_open_dir(entrynum: i32, dir: *mut DVDDir) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if dir.is_null() {
            return FALSE;
        }
        let disc = lock_unpoisoned(&dvd().disc).as_ref().map(|s| Arc::clone(&s.disc));
        let Some(disc) = disc else {
            return FALSE;
        };
        let fst = disc.fst_lock();
        let Some((idx, entry)) = fst.entry_by_num(entrynum) else {
            return FALSE;
        };
        if !entry.is_dir() {
            return FALSE;
        }
        unsafe {
            (*dir).entry_num = entrynum as u32;
            (*dir).location = (idx as u32) + 1;
            (*dir).next = entry.next_or_length();
        }
        TRUE
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDOpenDir`.
///
/// # Safety
/// `dir_name` must be a valid NUL-terminated string and `dir` writable.
pub unsafe extern "C" fn dvd_open_dir(dir_name: *const c_char, dir: *mut DVDDir) -> c_int {
    let entrynum = unsafe { dvd_convert_path_to_entrynum(dir_name) };
    if entrynum < 0 {
        return FALSE;
    }
    unsafe { dvd_fast_open_dir(entrynum, dir) }
}

/// Dolphin `DVDReadDir`.
///
/// Entry name pointers come from an append-only C-string arena on the open disc
/// and remain valid across subsequent [`gc_dvd_overlay_files`] rebuilds.
///
/// # Safety
/// `dir` and `dirent` must be valid writable pointers.
pub unsafe extern "C" fn dvd_read_dir(dir: *mut DVDDir, dirent: *mut DVDDirEntry) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if dir.is_null() || dirent.is_null() {
            return FALSE;
        }
        let disc = lock_unpoisoned(&dvd().disc).as_ref().map(|s| Arc::clone(&s.disc));
        let Some(disc) = disc else {
            return FALSE;
        };
        let fst = disc.fst_lock();
        let loc = unsafe { (*dir).location } as usize;
        let next = unsafe { (*dir).next } as usize;
        let entries = fst.entries();
        if loc >= next || loc >= entries.len() {
            return FALSE;
        }
        let entry = &entries[loc];
        unsafe {
            (*dirent).entry_num = entry.entry_num() as u32;
            (*dirent).is_dir = if entry.is_dir() { TRUE } else { FALSE };
            (*dirent).name = entry.name_ptr() as *mut c_char;
            (*dir).location = if entry.is_dir() {
                let n = entry.next_or_length() as usize;
                if n > loc { n as u32 } else { (loc + 1) as u32 }
            } else {
                (loc + 1) as u32
            };
        }
        TRUE
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDCloseDir`.
///
/// # Safety
/// Always safe to call (`_dir` is not dereferenced).
pub unsafe extern "C" fn dvd_close_dir(_dir: *mut DVDDir) -> c_int {
    TRUE
}

/// Dolphin `DVDRewindDir`.
///
/// # Safety
/// `dir` must be NULL or point to a valid [`DVDDir`].
pub unsafe extern "C" fn dvd_rewind_dir(dir: *mut DVDDir) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if dir.is_null() {
            return;
        }
        let disc = lock_unpoisoned(&dvd().disc).as_ref().map(|s| Arc::clone(&s.disc));
        let Some(disc) = disc else {
            return;
        };
        let fst = disc.fst_lock();
        let entry_num = unsafe { (*dir).entry_num } as i32;
        if let Some((idx, entry)) = fst.entry_by_num(entry_num)
            && entry.is_dir()
        {
            unsafe {
                (*dir).location = (idx as u32) + 1;
                (*dir).next = entry.next_or_length();
            }
        }
    }));
}

/// Dolphin `DVDCancelAsync`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `block` must be NULL or valid until the deferred callback executes.
pub unsafe extern "C" fn dvd_cancel_async(block: *mut DVDCommandBlock, callback: Option<DVDCBCallback>) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        retire_block(block, true);
        enqueue_completed(callback, DVD_RESULT_GOOD, block);
        TRUE
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDCancel`.
///
/// # Safety
/// `block` must be NULL or a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_cancel(block: *mut DVDCommandBlock) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        retire_block(block, true);
        DVD_RESULT_GOOD
    }))
    .unwrap_or(DVD_RESULT_FATAL_ERROR)
}

/// Dolphin `DVDCancelAllAsync`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `callback` must be safe to invoke during [`gc_dvd_deliver`].
pub unsafe extern "C" fn dvd_cancel_all_async(callback: Option<DVDCBCallback>) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let sub = dvd();
        {
            let mut ws = lock_unpoisoned(&sub.worker_lock);
            while let Some(w) = ws.queue.pop_front() {
                unsafe {
                    (*(w.block_ptr as *mut DVDCommandBlock))
                        .state
                        .store(DVD_STATE_CANCELED, Ordering::Release);
                }
                ws.active_count = ws.active_count.saturating_sub(1);
            }
            if let Some(cur) = ws.in_flight {
                ws.canceled.insert(cur);
                while ws.in_flight == Some(cur) {
                    ws = wait_unpoisoned(&sub.worker_cv, ws);
                }
                unsafe {
                    (*(cur as *mut DVDCommandBlock))
                        .state
                        .store(DVD_STATE_CANCELED, Ordering::Release);
                }
            }
            sub.worker_cv.notify_all();
        }
        lock_unpoisoned(&sub.completed).clear();
        enqueue_completed(callback, DVD_RESULT_CANCELED, std::ptr::null_mut());
        TRUE
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDCancelAll`.
///
/// # Safety
/// Always safe to call from any thread other than the DVD worker thread.
pub unsafe extern "C" fn dvd_cancel_all() -> i32 {
    unsafe { dvd_cancel_all_async(None) };
    DVD_RESULT_GOOD
}

/// Dolphin `DVDReadDiskID`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `block` and `disk_id` must be NULL or valid writable pointers.
pub unsafe extern "C" fn dvd_read_disk_id(
    block: *mut DVDCommandBlock,
    disk_id: *mut DVDDiskID,
    callback: Option<DVDCBCallback>,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let id = {
            let _guard = lock_unpoisoned(&dvd().disk_id_lock);
            unsafe { *dvd().disk_id.get() }
        };
        if !disk_id.is_null() {
            unsafe { *disk_id = id };
        }
        if !block.is_null() {
            unsafe {
                (*block).transferred_size.store(0, Ordering::Relaxed);
                (*block).state.store(DVD_STATE_END, Ordering::Release);
            }
        }
        enqueue_completed(callback, DVD_RESULT_GOOD, block);
        TRUE
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDInquiryAsync`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `block` and `info` must be NULL or valid writable pointers.
pub unsafe extern "C" fn dvd_inquiry_async(
    block: *mut DVDCommandBlock,
    info: *mut DVDDriveInfo,
    callback: Option<DVDCBCallback>,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if !info.is_null() {
            unsafe { std::ptr::write_bytes(info, 0, 1) };
        }
        if !block.is_null() {
            unsafe {
                (*block).transferred_size.store(0, Ordering::Relaxed);
                (*block).state.store(DVD_STATE_END, Ordering::Release);
            }
        }
        enqueue_completed(callback, DVD_RESULT_GOOD, block);
        TRUE
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDInquiry`.
///
/// # Safety
/// `block` and `info` must be NULL or valid writable pointers.
pub unsafe extern "C" fn dvd_inquiry(block: *mut DVDCommandBlock, info: *mut DVDDriveInfo) -> i32 {
    unsafe { dvd_inquiry_async(block, info, None) };
    DVD_RESULT_GOOD
}

/// Dolphin `DVDCompareDiskID`.
///
/// # Safety
/// `id1` and `id2` must be NULL or point to valid [`DVDDiskID`] structs.
pub unsafe extern "C" fn dvd_compare_disk_id(id1: *const DVDDiskID, id2: *const DVDDiskID) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if id1.is_null() || id2.is_null() {
            return FALSE;
        }
        let a = unsafe { &*id1 };
        let b = unsafe { &*id2 };
        let eq = a.game_name == b.game_name
            && a.company == b.company
            && a.disk_number == b.disk_number
            && a.game_version == b.game_version;
        if eq { TRUE } else { FALSE }
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDGenerateDiskID`.
///
/// # Safety
/// `id` must be NULL or writable; `game` and `company` must be NULL or NUL-terminated.
pub unsafe extern "C" fn dvd_generate_disk_id(
    id: *mut DVDDiskID,
    game: *const c_char,
    company: *const c_char,
    disk_num: u8,
    version: u8,
) -> *mut DVDDiskID {
    catch_unwind(AssertUnwindSafe(|| {
        if id.is_null() {
            return std::ptr::null_mut();
        }
        let mut out = DVDDiskID {
            disk_number: disk_num,
            game_version: version,
            ..Default::default()
        };
        if !game.is_null() {
            let bytes = unsafe { CStr::from_ptr(game) }.to_bytes();
            let n = bytes.len().min(4);
            out.game_name[..n].copy_from_slice(&bytes[..n]);
        }
        if !company.is_null() {
            let bytes = unsafe { CStr::from_ptr(company) }.to_bytes();
            let n = bytes.len().min(2);
            out.company[..n].copy_from_slice(&bytes[..n]);
        }
        unsafe { *id = out };
        id
    }))
    .unwrap_or(std::ptr::null_mut())
}

fn complete_ignored(block: *mut DVDCommandBlock, cmd: u32, callback: Option<DVDCBCallback>) -> c_int {
    if block.is_null() {
        return FALSE;
    }
    unsafe {
        (*block).command = cmd;
        (*block).transferred_size.store(0, Ordering::Relaxed);
        (*block).state.store(DVD_STATE_IGNORED, Ordering::Release);
    }
    enqueue_completed(callback, DVD_RESULT_IGNORED, block);
    TRUE
}

/// Dolphin `DVDPrepareStreamAbsAsync`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `block` must be NULL or a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_prepare_stream_abs_async(
    block: *mut DVDCommandBlock,
    _length: u32,
    _offset: u32,
    callback: Option<DVDCBCallback>,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        complete_ignored(block, DVD_COMMAND_INITSTREAM, callback)
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDPrepareStreamAsync`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `file_info` must be NULL or a valid [`DVDFileInfo`].
pub unsafe extern "C" fn dvd_prepare_stream_async(
    file_info: *mut DVDFileInfo,
    length: u32,
    offset: u32,
    callback: Option<DVDCallback>,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if file_info.is_null() {
            return FALSE;
        }
        unsafe {
            (*file_info).callback = callback;
            let cb = callback.map(|_| cb_for_read_async as DVDCBCallback);
            dvd_prepare_stream_abs_async(&mut (*file_info).cb, length, offset, cb)
        }
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDPrepareStream`.
///
/// # Safety
/// Always safe to call (stub returning `DVD_RESULT_IGNORED`).
pub unsafe extern "C" fn dvd_prepare_stream(_file_info: *mut DVDFileInfo, _length: u32, _offset: u32) -> i32 {
    DVD_RESULT_IGNORED
}

/// Dolphin `DVDCancelStreamAsync`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `block` must be NULL or a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_cancel_stream_async(
    block: *mut DVDCommandBlock,
    callback: Option<DVDCBCallback>,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if !block.is_null() {
            unsafe { (*block).state.store(DVD_STATE_CANCELED, Ordering::Release) };
        }
        enqueue_completed(callback, DVD_RESULT_CANCELED, block);
        TRUE
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDCancelStream`.
///
/// # Safety
/// `block` must be NULL or a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_cancel_stream(block: *mut DVDCommandBlock) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if !block.is_null() {
            unsafe { (*block).state.store(DVD_STATE_CANCELED, Ordering::Release) };
        }
        DVD_RESULT_GOOD
    }))
    .unwrap_or(DVD_RESULT_FATAL_ERROR)
}

/// Dolphin `DVDStopStreamAtEndAsync`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `block` must be NULL or a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_stop_stream_at_end_async(
    block: *mut DVDCommandBlock,
    callback: Option<DVDCBCallback>,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if !block.is_null() {
            unsafe { (*block).state.store(DVD_STATE_END, Ordering::Release) };
        }
        enqueue_completed(callback, DVD_RESULT_GOOD, block);
        TRUE
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDStopStreamAtEnd`.
///
/// # Safety
/// `block` must be NULL or a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_stop_stream_at_end(block: *mut DVDCommandBlock) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if !block.is_null() {
            unsafe { (*block).state.store(DVD_STATE_END, Ordering::Release) };
        }
        DVD_RESULT_GOOD
    }))
    .unwrap_or(DVD_RESULT_FATAL_ERROR)
}

/// Dolphin `DVDGetStreamErrorStatusAsync`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `block` must be NULL or a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_get_stream_error_status_async(
    block: *mut DVDCommandBlock,
    callback: Option<DVDCBCallback>,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        complete_ignored(block, DVD_COMMAND_REQUEST_AUDIO_ERROR, callback)
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDGetStreamErrorStatus`.
///
/// # Safety
/// Always safe to call (stub returning `DVD_RESULT_IGNORED`).
pub unsafe extern "C" fn dvd_get_stream_error_status(_block: *mut DVDCommandBlock) -> i32 {
    DVD_RESULT_IGNORED
}

/// Dolphin `DVDGetStreamPlayAddrAsync`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `block` must be NULL or a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_get_stream_play_addr_async(
    block: *mut DVDCommandBlock,
    callback: Option<DVDCBCallback>,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        complete_ignored(block, DVD_COMMAND_REQUEST_PLAY_ADDR, callback)
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDGetStreamPlayAddr`.
///
/// # Safety
/// Always safe to call (stub returning `0`).
pub unsafe extern "C" fn dvd_get_stream_play_addr(_block: *mut DVDCommandBlock) -> i32 {
    0
}

/// Dolphin `DVDGetStreamStartAddrAsync`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `block` must be NULL or a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_get_stream_start_addr_async(
    block: *mut DVDCommandBlock,
    callback: Option<DVDCBCallback>,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        complete_ignored(block, DVD_COMMAND_REQUEST_START_ADDR, callback)
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDGetStreamStartAddr`.
///
/// # Safety
/// Always safe to call (stub returning `0`).
pub unsafe extern "C" fn dvd_get_stream_start_addr(_block: *mut DVDCommandBlock) -> i32 {
    0
}

/// Dolphin `DVDGetStreamLengthAsync`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `block` must be NULL or a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_get_stream_length_async(
    block: *mut DVDCommandBlock,
    callback: Option<DVDCBCallback>,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        complete_ignored(block, DVD_COMMAND_REQUEST_LENGTH, callback)
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDGetStreamLength`.
///
/// # Safety
/// Always safe to call (stub returning `0`).
pub unsafe extern "C" fn dvd_get_stream_length(_block: *mut DVDCommandBlock) -> i32 {
    0
}

/// Dolphin `DVDChangeDiskAsyncForBS`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `block` must be NULL or a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_change_disk_async_for_bs(
    block: *mut DVDCommandBlock,
    callback: Option<DVDCBCallback>,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        complete_ignored(block, DVD_COMMAND_BS_CHANGE_DISK, callback)
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDChangeDiskAsync`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `block` must be NULL or a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_change_disk_async(
    block: *mut DVDCommandBlock,
    _id: *mut DVDDiskID,
    callback: Option<DVDCBCallback>,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        complete_ignored(block, DVD_COMMAND_BS_CHANGE_DISK, callback)
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDChangeDisk`.
///
/// # Safety
/// Always safe to call (stub returning `DVD_RESULT_IGNORED`).
pub unsafe extern "C" fn dvd_change_disk(_block: *mut DVDCommandBlock, _id: *mut DVDDiskID) -> i32 {
    DVD_RESULT_IGNORED
}

/// Dolphin `DVDStopMotorAsync`. Defers `callback` to [`gc_dvd_deliver`].
///
/// # Safety
/// `block` must be NULL or a valid [`DVDCommandBlock`].
pub unsafe extern "C" fn dvd_stop_motor_async(block: *mut DVDCommandBlock, callback: Option<DVDCBCallback>) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if !block.is_null() {
            unsafe { (*block).state.store(DVD_STATE_END, Ordering::Release) };
        }
        enqueue_completed(callback, DVD_RESULT_GOOD, block);
        TRUE
    }))
    .unwrap_or(FALSE)
}

/// Dolphin `DVDStopMotor`.
///
/// # Safety
/// Always safe to call (stub returning `DVD_RESULT_GOOD`).
pub unsafe extern "C" fn dvd_stop_motor(_block: *mut DVDCommandBlock) -> i32 {
    DVD_RESULT_GOOD
}

/// Define and export all `#[unsafe(no_mangle)]` `gc_dvd_*` and Dolphin `DVD*`
/// C99 ABI symbols in the invoking crate.
///
/// Invoke this once in a `staticlib`/`cdylib` crate (such as `gc-iso-c` or a
/// single-staticlib C/Rust game host) so every symbol is exported cleanly on
/// Linux, macOS, and Windows DLL/LIB targets without duplicating FFI code.
#[macro_export]
macro_rules! export_c_api {
    () => {
        /// Register host write-tracking and async-completion hooks.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::gc_dvd_set_hooks`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn gc_dvd_set_hooks(
            touch: ::std::option::Option<$crate::ffi::GcDvdTouchFn>,
            async_post: ::std::option::Option<$crate::ffi::GcDvdAsyncPostFn>,
        ) {
            unsafe { $crate::ffi::gc_dvd_set_hooks(touch, async_post) }
        }

        /// Open a GameCube/Wii disc image.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::gc_dvd_open`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn gc_dvd_open(disc_path: *const ::std::ffi::c_char) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::gc_dvd_open(disc_path) }
        }

        /// Close the active disc image and stop the DVD worker thread.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::gc_dvd_close`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn gc_dvd_close() {
            unsafe { $crate::ffi::gc_dvd_close() }
        }

        /// Replace the active overlay file table and rebuild the merged FST.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::gc_dvd_overlay_files`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn gc_dvd_overlay_files(files: *const $crate::ffi::GcOverlayFile, count: usize) {
            unsafe { $crate::ffi::gc_dvd_overlay_files(files, count) }
        }

        /// List every file in the active merged FST.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::gc_dvd_list_files`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn gc_dvd_list_files(
            files: *mut *mut $crate::ffi::GcDvdFile,
            count: *mut usize,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::gc_dvd_list_files(files, count) }
        }

        /// Read a disc or overlay file synchronously into a newly allocated buffer.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::gc_dvd_read_file`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn gc_dvd_read_file(path: *const ::std::ffi::c_char, size: *mut usize) -> *mut u8 {
            unsafe { $crate::ffi::gc_dvd_read_file(path, size) }
        }

        /// Free a buffer returned by `gc_dvd_read_file`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::gc_dvd_free`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn gc_dvd_free(ptr: *mut ::std::ffi::c_void) {
            unsafe { $crate::ffi::gc_dvd_free(ptr) }
        }

        /// Free a file list returned by `gc_dvd_list_files`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::gc_dvd_free_file_list`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn gc_dvd_free_file_list(files: *mut $crate::ffi::GcDvdFile, count: usize) {
            unsafe { $crate::ffi::gc_dvd_free_file_list(files, count) }
        }

        /// Block until all queued DVD commands finish.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::gc_dvd_wait_idle`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn gc_dvd_wait_idle() {
            unsafe { $crate::ffi::gc_dvd_wait_idle() }
        }

        /// Deliver completed async DVD callbacks on the caller's thread.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::gc_dvd_deliver`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn gc_dvd_deliver() -> ::std::ffi::c_int {
            unsafe { $crate::ffi::gc_dvd_deliver() }
        }

        /// Dolphin `DVDInit`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_init`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDInit() {
            unsafe { $crate::ffi::dvd_init() }
        }

        /// Dolphin `DVDReset`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_reset`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDReset() {
            unsafe { $crate::ffi::dvd_reset() }
        }

        /// Dolphin `DVDResetRequired`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_reset_required`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDResetRequired() -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_reset_required() }
        }

        /// Dolphin `DVDPause`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_pause`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDPause() {
            unsafe { $crate::ffi::dvd_pause() }
        }

        /// Dolphin `DVDResume`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_resume`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDResume() {
            unsafe { $crate::ffi::dvd_resume() }
        }

        /// Dolphin `DVDGetDriveStatus`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_drive_status`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetDriveStatus() -> i32 {
            unsafe { $crate::ffi::dvd_get_drive_status() }
        }

        /// Dolphin `DVDCheckDisk`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_check_disk`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDCheckDisk() -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_check_disk() }
        }

        /// Dolphin `DVDGetCurrentDiskID`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_current_disk_id`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetCurrentDiskID() -> *mut $crate::ffi::DVDDiskID {
            unsafe { $crate::ffi::dvd_get_current_disk_id() }
        }

        /// Dolphin `DVDGetDOLLocation`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_dol_location`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetDOLLocation(out_size: *mut i32) -> *const u8 {
            unsafe { $crate::ffi::dvd_get_dol_location(out_size) }
        }

        /// Dolphin `DVDGetCommandBlockStatus`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_command_block_status`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetCommandBlockStatus(block: *const $crate::ffi::DVDCommandBlock) -> i32 {
            unsafe { $crate::ffi::dvd_get_command_block_status(block) }
        }

        /// Dolphin `DVDGetFileInfoStatus`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_file_info_status`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetFileInfoStatus(file_info: *const $crate::ffi::DVDFileInfo) -> i32 {
            unsafe { $crate::ffi::dvd_get_file_info_status(file_info) }
        }

        /// Dolphin `DVDGetTransferredSize`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_transferred_size`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetTransferredSize(file_info: *mut $crate::ffi::DVDFileInfo) -> i32 {
            unsafe { $crate::ffi::dvd_get_transferred_size(file_info) }
        }

        /// Dolphin `DVDSetAutoInvalidation`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_set_auto_invalidation`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDSetAutoInvalidation(auto_inval: ::std::ffi::c_int) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_set_auto_invalidation(auto_inval) }
        }

        /// Dolphin `DVDSetAutoFatalMessaging`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_set_auto_fatal_messaging`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDSetAutoFatalMessaging(enable: ::std::ffi::c_int) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_set_auto_fatal_messaging(enable) }
        }

        /// Dolphin `DVDConvertPathToEntrynum`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_convert_path_to_entrynum`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDConvertPathToEntrynum(path_ptr: *const ::std::ffi::c_char) -> i32 {
            unsafe { $crate::ffi::dvd_convert_path_to_entrynum(path_ptr) }
        }

        /// Dolphin `DVDConvertEntrynumToPath`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_convert_entrynum_to_path`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDConvertEntrynumToPath(
            entrynum: i32,
            path: *mut ::std::ffi::c_char,
            maxlen: u32,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_convert_entrynum_to_path(entrynum, path, maxlen) }
        }

        /// Dolphin `DVDFastOpen`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_fast_open`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDFastOpen(
            entrynum: i32,
            file_info: *mut $crate::ffi::DVDFileInfo,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_fast_open(entrynum, file_info) }
        }

        /// Dolphin `DVDOpen`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_open`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDOpen(
            file_name: *const ::std::ffi::c_char,
            file_info: *mut $crate::ffi::DVDFileInfo,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_open(file_name, file_info) }
        }

        /// Dolphin `DVDClose`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_close`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDClose(file_info: *mut $crate::ffi::DVDFileInfo) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_close(file_info) }
        }

        /// Dolphin `DVDReadAsyncPrio`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_read_async_prio`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDReadAsyncPrio(
            file_info: *mut $crate::ffi::DVDFileInfo,
            addr: *mut ::std::ffi::c_void,
            length: i32,
            offset: i32,
            callback: ::std::option::Option<$crate::ffi::DVDCallback>,
            prio: i32,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_read_async_prio(file_info, addr, length, offset, callback, prio) }
        }

        /// Dolphin `DVDReadPrio`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_read_prio`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDReadPrio(
            file_info: *mut $crate::ffi::DVDFileInfo,
            addr: *mut ::std::ffi::c_void,
            length: i32,
            offset: i32,
            prio: i32,
        ) -> i32 {
            unsafe { $crate::ffi::dvd_read_prio(file_info, addr, length, offset, prio) }
        }

        /// Dolphin `DVDSeekAsyncPrio`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_seek_async_prio`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDSeekAsyncPrio(
            file_info: *mut $crate::ffi::DVDFileInfo,
            offset: i32,
            callback: ::std::option::Option<$crate::ffi::DVDCallback>,
            prio: i32,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_seek_async_prio(file_info, offset, callback, prio) }
        }

        /// Dolphin `DVDSeekPrio`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_seek_prio`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDSeekPrio(file_info: *mut $crate::ffi::DVDFileInfo, offset: i32, prio: i32) -> i32 {
            unsafe { $crate::ffi::dvd_seek_prio(file_info, offset, prio) }
        }

        /// Dolphin `DVDGetCurrentDir`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_current_dir`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetCurrentDir(path: *mut ::std::ffi::c_char, maxlen: u32) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_get_current_dir(path, maxlen) }
        }

        /// Dolphin `DVDChangeDir`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_change_dir`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDChangeDir(dir_name: *const ::std::ffi::c_char) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_change_dir(dir_name) }
        }

        /// Dolphin `DVDFastOpenDir`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_fast_open_dir`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDFastOpenDir(entrynum: i32, dir: *mut $crate::ffi::DVDDir) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_fast_open_dir(entrynum, dir) }
        }

        /// Dolphin `DVDOpenDir`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_open_dir`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDOpenDir(
            dir_name: *const ::std::ffi::c_char,
            dir: *mut $crate::ffi::DVDDir,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_open_dir(dir_name, dir) }
        }

        /// Dolphin `DVDReadDir`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_read_dir`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDReadDir(
            dir: *mut $crate::ffi::DVDDir,
            dirent: *mut $crate::ffi::DVDDirEntry,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_read_dir(dir, dirent) }
        }

        /// Dolphin `DVDCloseDir`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_close_dir`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDCloseDir(dir: *mut $crate::ffi::DVDDir) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_close_dir(dir) }
        }

        /// Dolphin `DVDRewindDir`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_rewind_dir`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDRewindDir(dir: *mut $crate::ffi::DVDDir) {
            unsafe { $crate::ffi::dvd_rewind_dir(dir) }
        }

        /// Dolphin `DVDCancelAsync`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_cancel_async`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDCancelAsync(
            block: *mut $crate::ffi::DVDCommandBlock,
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_cancel_async(block, callback) }
        }

        /// Dolphin `DVDCancel`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_cancel`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDCancel(block: *mut $crate::ffi::DVDCommandBlock) -> i32 {
            unsafe { $crate::ffi::dvd_cancel(block) }
        }

        /// Dolphin `DVDCancelAllAsync`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_cancel_all_async`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDCancelAllAsync(
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_cancel_all_async(callback) }
        }

        /// Dolphin `DVDCancelAll`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_cancel_all`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDCancelAll() -> i32 {
            unsafe { $crate::ffi::dvd_cancel_all() }
        }

        /// Dolphin `DVDReadDiskID`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_read_disk_id`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDReadDiskID(
            block: *mut $crate::ffi::DVDCommandBlock,
            disk_id: *mut $crate::ffi::DVDDiskID,
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_read_disk_id(block, disk_id, callback) }
        }

        /// Dolphin `DVDInquiryAsync`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_inquiry_async`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDInquiryAsync(
            block: *mut $crate::ffi::DVDCommandBlock,
            info: *mut $crate::ffi::DVDDriveInfo,
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_inquiry_async(block, info, callback) }
        }

        /// Dolphin `DVDInquiry`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_inquiry`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDInquiry(
            block: *mut $crate::ffi::DVDCommandBlock,
            info: *mut $crate::ffi::DVDDriveInfo,
        ) -> i32 {
            unsafe { $crate::ffi::dvd_inquiry(block, info) }
        }

        /// Dolphin `DVDCompareDiskID`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_compare_disk_id`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDCompareDiskID(
            id1: *const $crate::ffi::DVDDiskID,
            id2: *const $crate::ffi::DVDDiskID,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_compare_disk_id(id1, id2) }
        }

        /// Dolphin `DVDGenerateDiskID`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_generate_disk_id`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGenerateDiskID(
            id: *mut $crate::ffi::DVDDiskID,
            game: *const ::std::ffi::c_char,
            company: *const ::std::ffi::c_char,
            disk_num: u8,
            version: u8,
        ) -> *mut $crate::ffi::DVDDiskID {
            unsafe { $crate::ffi::dvd_generate_disk_id(id, game, company, disk_num, version) }
        }

        /// Dolphin `DVDPrepareStreamAbsAsync`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_prepare_stream_abs_async`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDPrepareStreamAbsAsync(
            block: *mut $crate::ffi::DVDCommandBlock,
            length: u32,
            offset: u32,
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_prepare_stream_abs_async(block, length, offset, callback) }
        }

        /// Dolphin `DVDPrepareStreamAsync`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_prepare_stream_async`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDPrepareStreamAsync(
            file_info: *mut $crate::ffi::DVDFileInfo,
            length: u32,
            offset: u32,
            callback: ::std::option::Option<$crate::ffi::DVDCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_prepare_stream_async(file_info, length, offset, callback) }
        }

        /// Dolphin `DVDPrepareStream`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_prepare_stream`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDPrepareStream(
            file_info: *mut $crate::ffi::DVDFileInfo,
            length: u32,
            offset: u32,
        ) -> i32 {
            unsafe { $crate::ffi::dvd_prepare_stream(file_info, length, offset) }
        }

        /// Dolphin `DVDCancelStreamAsync`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_cancel_stream_async`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDCancelStreamAsync(
            block: *mut $crate::ffi::DVDCommandBlock,
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_cancel_stream_async(block, callback) }
        }

        /// Dolphin `DVDCancelStream`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_cancel_stream`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDCancelStream(block: *mut $crate::ffi::DVDCommandBlock) -> i32 {
            unsafe { $crate::ffi::dvd_cancel_stream(block) }
        }

        /// Dolphin `DVDStopStreamAtEndAsync`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_stop_stream_at_end_async`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDStopStreamAtEndAsync(
            block: *mut $crate::ffi::DVDCommandBlock,
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_stop_stream_at_end_async(block, callback) }
        }

        /// Dolphin `DVDStopStreamAtEnd`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_stop_stream_at_end`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDStopStreamAtEnd(block: *mut $crate::ffi::DVDCommandBlock) -> i32 {
            unsafe { $crate::ffi::dvd_stop_stream_at_end(block) }
        }

        /// Dolphin `DVDGetStreamErrorStatusAsync`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_stream_error_status_async`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetStreamErrorStatusAsync(
            block: *mut $crate::ffi::DVDCommandBlock,
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_get_stream_error_status_async(block, callback) }
        }

        /// Dolphin `DVDGetStreamErrorStatus`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_stream_error_status`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetStreamErrorStatus(block: *mut $crate::ffi::DVDCommandBlock) -> i32 {
            unsafe { $crate::ffi::dvd_get_stream_error_status(block) }
        }

        /// Dolphin `DVDGetStreamPlayAddrAsync`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_stream_play_addr_async`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetStreamPlayAddrAsync(
            block: *mut $crate::ffi::DVDCommandBlock,
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_get_stream_play_addr_async(block, callback) }
        }

        /// Dolphin `DVDGetStreamPlayAddr`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_stream_play_addr`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetStreamPlayAddr(block: *mut $crate::ffi::DVDCommandBlock) -> i32 {
            unsafe { $crate::ffi::dvd_get_stream_play_addr(block) }
        }

        /// Dolphin `DVDGetStreamStartAddrAsync`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_stream_start_addr_async`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetStreamStartAddrAsync(
            block: *mut $crate::ffi::DVDCommandBlock,
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_get_stream_start_addr_async(block, callback) }
        }

        /// Dolphin `DVDGetStreamStartAddr`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_stream_start_addr`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetStreamStartAddr(block: *mut $crate::ffi::DVDCommandBlock) -> i32 {
            unsafe { $crate::ffi::dvd_get_stream_start_addr(block) }
        }

        /// Dolphin `DVDGetStreamLengthAsync`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_stream_length_async`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetStreamLengthAsync(
            block: *mut $crate::ffi::DVDCommandBlock,
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_get_stream_length_async(block, callback) }
        }

        /// Dolphin `DVDGetStreamLength`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_get_stream_length`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDGetStreamLength(block: *mut $crate::ffi::DVDCommandBlock) -> i32 {
            unsafe { $crate::ffi::dvd_get_stream_length(block) }
        }

        /// Dolphin `DVDChangeDiskAsyncForBS`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_change_disk_async_for_bs`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDChangeDiskAsyncForBS(
            block: *mut $crate::ffi::DVDCommandBlock,
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_change_disk_async_for_bs(block, callback) }
        }

        /// Dolphin `DVDChangeDiskAsync`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_change_disk_async`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDChangeDiskAsync(
            block: *mut $crate::ffi::DVDCommandBlock,
            id: *mut $crate::ffi::DVDDiskID,
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_change_disk_async(block, id, callback) }
        }

        /// Dolphin `DVDChangeDisk`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_change_disk`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDChangeDisk(
            block: *mut $crate::ffi::DVDCommandBlock,
            id: *mut $crate::ffi::DVDDiskID,
        ) -> i32 {
            unsafe { $crate::ffi::dvd_change_disk(block, id) }
        }

        /// Dolphin `DVDStopMotorAsync`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_stop_motor_async`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDStopMotorAsync(
            block: *mut $crate::ffi::DVDCommandBlock,
            callback: ::std::option::Option<$crate::ffi::DVDCBCallback>,
        ) -> ::std::ffi::c_int {
            unsafe { $crate::ffi::dvd_stop_motor_async(block, callback) }
        }

        /// Dolphin `DVDStopMotor`.
        ///
        /// # Safety
        /// See [`gc_iso::ffi::dvd_stop_motor`].
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn DVDStopMotor(block: *mut $crate::ffi::DVDCommandBlock) -> i32 {
            unsafe { $crate::ffi::dvd_stop_motor(block) }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dvd::test_support::build_synthetic_gcm;
    use std::fs::{self, File};
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;

    static TEST_LOCK: Mutex<()> = Mutex::new(());
    static CB_HITS: AtomicUsize = AtomicUsize::new(0);
    static LAST_CB_RESULT: AtomicI32 = AtomicI32::new(0);
    static POST_HITS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn test_cb(result: i32, _block: *mut DVDCommandBlock) {
        LAST_CB_RESULT.store(result, Ordering::SeqCst);
        CB_HITS.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn test_file_cb(result: i32, _fi: *mut DVDFileInfo) {
        LAST_CB_RESULT.store(result, Ordering::SeqCst);
        CB_HITS.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn test_post() {
        POST_HITS.fetch_add(1, Ordering::SeqCst);
    }

    fn zero_file_info() -> DVDFileInfo {
        DVDFileInfo {
            cb: DVDCommandBlock {
                next: std::ptr::null_mut(),
                prev: std::ptr::null_mut(),
                command: 0,
                state: AtomicI32::new(DVD_STATE_END),
                offset: 0,
                length: 0,
                addr: std::ptr::null_mut(),
                curr_transfer_size: 0,
                transferred_size: AtomicU32::new(0),
                id: std::ptr::null_mut(),
                callback: None,
                user_data: std::ptr::null_mut(),
            },
            start_addr: 0,
            length: 0,
            callback: None,
            handle: std::ptr::null_mut(),
        }
    }

    #[test]
    fn sync_read_publishes_state_before_waking_waiter() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync-stress.bin");
        let payload: Vec<u8> = (0..1024u32).map(|i| (i.wrapping_mul(37) & 0xFF) as u8).collect();
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&payload).unwrap();
        }

        assert!(start_worker());
        let handle = Arc::new(OpenHandle {
            source: Mutex::new(DvdFileHandle::from_host_file(File::open(&path).unwrap())),
        });
        let mut buf = vec![0u8; payload.len()];
        let mut fi = zero_file_info();
        fi.length = payload.len() as u32;
        fi.handle = Arc::into_raw(handle) as *mut c_void;

        for _ in 0..2000 {
            buf.fill(0);
            let got = unsafe { dvd_read_prio(&mut fi, buf.as_mut_ptr() as *mut c_void, payload.len() as i32, 0, 2) };
            assert_eq!(got, payload.len() as i32);
            assert_eq!(buf, payload);
        }

        unsafe { dvd_close(&mut fi) };
        stop_worker();
    }

    #[test]
    fn direct_sync_helpers_null_guards_and_allocations() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            gc_dvd_close();
            let mut out_files: *mut GcDvdFile = std::ptr::null_mut();
            let mut out_count: usize = 99;
            assert_eq!(gc_dvd_list_files(std::ptr::null_mut(), &mut out_count), FALSE);
            assert_eq!(gc_dvd_list_files(&mut out_files, std::ptr::null_mut()), FALSE);
            assert_eq!(gc_dvd_list_files(&mut out_files, &mut out_count), FALSE);

            let mut size: usize = 99;
            assert!(gc_dvd_read_file(std::ptr::null(), &mut size).is_null());
            assert!(gc_dvd_read_file(c"/PlFxNr.dat".as_ptr(), std::ptr::null_mut()).is_null());
            assert!(gc_dvd_read_file(c"/PlFxNr.dat".as_ptr(), &mut size).is_null());

            let sample = vec![
                CString::new("/PlFxNr.dat").unwrap(),
                CString::new("/audio/bgm.hps").unwrap(),
            ];
            assert_eq!(write_c_file_list(&sample, &mut out_files, &mut out_count), TRUE);
            assert_eq!(out_count, 2);
            assert!(!out_files.is_null());
            assert_eq!(
                CStr::from_ptr((*out_files.add(0)).path).to_str().unwrap(),
                "/PlFxNr.dat"
            );
            assert_eq!(
                CStr::from_ptr((*out_files.add(1)).path).to_str().unwrap(),
                "/audio/bgm.hps"
            );
            gc_dvd_free_file_list(out_files, out_count);

            assert_eq!(write_c_file_list(&[], &mut out_files, &mut out_count), TRUE);
            assert!(out_files.is_null());
            assert_eq!(out_count, 0);

            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("direct-read.bin");
            let payload = b"melee-direct-read-test";
            fs::write(&path, payload).unwrap();
            let mut handle = DvdFileHandle::from_host_file(File::open(&path).unwrap());
            let ptr = read_handle_to_malloc(&mut handle, payload.len());
            assert!(!ptr.is_null());
            assert_eq!(std::slice::from_raw_parts(ptr, payload.len()), payload);
            gc_dvd_free(ptr as *mut c_void);

            let empty_ptr = read_handle_to_malloc(&mut handle, 0);
            assert!(!empty_ptr.is_null());
            gc_dvd_free(empty_ptr as *mut c_void);

            let short_ptr = read_handle_to_malloc(&mut handle, payload.len() + 16);
            assert!(short_ptr.is_null());
        }
    }

    #[test]
    fn full_dvd_lifecycle_async_delivery_deferred_callbacks_and_readdir_lifetime() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let iso_path = dir.path().join("melee.iso");
        let pl = b"fox-costume-vanilla-bytes";
        let bgm = b"bgm-hps-track-bytes";
        fs::write(&iso_path, build_synthetic_gcm(pl, bgm)).unwrap();

        let overlay_path = dir.path().join("overlay.dat");
        let overlay_bytes = b"overlaid-fox-bytes-32-chars-long";
        fs::write(&overlay_path, overlay_bytes).unwrap();

        let c_iso = CString::new(iso_path.to_str().unwrap()).unwrap();
        let c_overlay = CString::new(overlay_path.to_str().unwrap()).unwrap();

        CB_HITS.store(0, Ordering::SeqCst);
        POST_HITS.store(0, Ordering::SeqCst);

        unsafe {
            gc_dvd_set_hooks(None, Some(test_post));
            assert_eq!(dvd_get_drive_status(), DVD_STATE_NO_DISK);
            assert_eq!(gc_dvd_open(c_iso.as_ptr()), TRUE);
            assert_eq!(dvd_get_drive_status(), DVD_STATE_END);
            assert_eq!(dvd_check_disk(), TRUE);

            // Synchronized DiskID + DOL location
            let id_ptr = dvd_get_current_disk_id();
            assert!(!id_ptr.is_null());
            assert_eq!(&(*id_ptr).game_name, b"GALE");
            assert_eq!(&(*id_ptr).company, b"01");
            assert_eq!((*id_ptr).game_version, 2);

            let mut dol_size = 0i32;
            let dol_ptr = dvd_get_dol_location(&mut dol_size);
            assert!(!dol_ptr.is_null());
            assert_eq!(dol_size, 0x120);

            // Async read + wait_idle + deliver
            let mut fi = zero_file_info();
            assert_eq!(dvd_open(c"/plfxnr.dat".as_ptr(), &mut fi), TRUE);
            assert_eq!(fi.length, pl.len() as u32);
            let mut buf = vec![0u8; pl.len()];
            assert_eq!(
                dvd_read_async_prio(
                    &mut fi,
                    buf.as_mut_ptr() as *mut c_void,
                    pl.len() as i32,
                    0,
                    Some(test_file_cb),
                    2,
                ),
                TRUE
            );
            gc_dvd_wait_idle();
            assert_eq!(CB_HITS.load(Ordering::SeqCst), 0); // NOT fired inline!
            assert_eq!(gc_dvd_deliver(), 1);
            assert_eq!(CB_HITS.load(Ordering::SeqCst), 1);
            assert_eq!(LAST_CB_RESULT.load(Ordering::SeqCst), pl.len() as i32);
            assert_eq!(buf, pl);
            assert_eq!(dvd_close(&mut fi), TRUE);

            // DVDReadDir entry name pointer stays valid even after overlay rebuild!
            let mut d = DVDDir::default();
            let mut ent = DVDDirEntry {
                entry_num: 0,
                is_dir: 0,
                name: std::ptr::null_mut(),
            };
            assert_eq!(dvd_open_dir(c"/".as_ptr(), &mut d), TRUE);
            assert_eq!(dvd_read_dir(&mut d, &mut ent), TRUE);
            let saved_name_ptr = ent.name;
            assert!(!saved_name_ptr.is_null());
            assert_eq!(CStr::from_ptr(saved_name_ptr).to_str().unwrap(), "PlFxNr.dat");

            let ov = [GcOverlayFile {
                disc_path: c"/PlFxNr.dat".as_ptr(),
                host_path: c_overlay.as_ptr(),
                size: overlay_bytes.len(),
            }];
            gc_dvd_overlay_files(ov.as_ptr(), ov.len());
            // Previously returned pointer must STILL be valid and unchanged!
            assert_eq!(CStr::from_ptr(saved_name_ptr).to_str().unwrap(), "PlFxNr.dat");
            assert_eq!(dvd_close_dir(&mut d), TRUE);

            // Sync read sees overlay bytes
            let mut read_len = 0usize;
            let raw = gc_dvd_read_file(c"/PlFxNr.dat".as_ptr(), &mut read_len);
            assert!(!raw.is_null());
            assert_eq!(read_len, overlay_bytes.len());
            assert_eq!(std::slice::from_raw_parts(raw, read_len), overlay_bytes);
            gc_dvd_free(raw as *mut c_void);

            // Deferred callbacks for DVDCancelAsync, DVDCancelAllAsync, DVDReadDiskID, DVDInquiryAsync
            let before = CB_HITS.load(Ordering::SeqCst);
            let mut cb_disk = zero_file_info().cb;
            let mut cb_inq = zero_file_info().cb;
            let mut cb_cancel = zero_file_info().cb;
            let mut disk_copy = DVDDiskID::default();
            let mut drive_info = DVDDriveInfo::default();

            assert_eq!(dvd_read_disk_id(&mut cb_disk, &mut disk_copy, Some(test_cb)), TRUE);
            assert_eq!(disk_copy.game_name, *b"GALE");
            assert_eq!(CB_HITS.load(Ordering::SeqCst), before); // deferred!

            assert_eq!(dvd_inquiry_async(&mut cb_inq, &mut drive_info, Some(test_cb)), TRUE);
            assert_eq!(CB_HITS.load(Ordering::SeqCst), before); // deferred!

            assert_eq!(dvd_cancel_async(&mut cb_cancel, Some(test_cb)), TRUE);
            assert_eq!(CB_HITS.load(Ordering::SeqCst), before); // deferred!
            assert_eq!(gc_dvd_deliver(), 3);
            assert_eq!(CB_HITS.load(Ordering::SeqCst), before + 3);

            assert_eq!(dvd_cancel_all_async(Some(test_cb)), TRUE);
            assert_eq!(CB_HITS.load(Ordering::SeqCst), before + 3); // deferred!
            assert_eq!(gc_dvd_deliver(), 1);
            assert_eq!(CB_HITS.load(Ordering::SeqCst), before + 4);
            assert_eq!(LAST_CB_RESULT.load(Ordering::SeqCst), DVD_RESULT_CANCELED);
            assert!(POST_HITS.load(Ordering::SeqCst) >= 5);

            gc_dvd_close();
            gc_dvd_set_hooks(None, None);
        }
    }
}
