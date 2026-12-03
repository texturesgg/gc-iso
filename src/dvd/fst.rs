//! Pure-Rust GameCube/Wii FST tree with case-insensitive lookup, runtime file
//! overlays, and an append-only C-string arena so directory entry names remain
//! valid across overlay rebuilds.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char};
use std::path::{Path, PathBuf};

use crate::fst::MAX_NAME_BYTES;
use crate::{Error, Result, io};

/// Byte extent of a file within a disc partition.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DiscFileExtent {
    /// Byte offset from the start of the disc partition.
    pub offset: u64,
    /// File length in bytes.
    pub length: u32,
}

/// Overlay specification mapping a disc path to a host file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverlaySpec {
    /// Disc path (e.g. `"/PlFxNr.dat"` or `"mods/custom.dat"`, matched case-insensitively).
    pub disc_path: String,
    /// Path on the host filesystem supplying the file's bytes.
    pub host_path: PathBuf,
    /// File size in bytes exposed through the FST.
    pub size: u32,
}

/// Flattened DFS entry matching Dolphin's FST directory/file table layout.
#[derive(Clone, Debug)]
pub struct OverlayEntry {
    is_dir: bool,
    parent: usize,
    next_or_length: u32,
    name: String,
    name_ptr: *const c_char,
    entry_num: i32,
    disc_extent: Option<DiscFileExtent>,
    overlay_path: Option<PathBuf>,
}

// Safety: `name_ptr` is either null or points to an immutable NUL-terminated
// string owned by `OverlayFst`'s append-only `NameArena` for the lifetime of
// the `OverlayFst`.
unsafe impl Send for OverlayEntry {}
unsafe impl Sync for OverlayEntry {}

impl OverlayEntry {
    /// Whether this entry is a directory.
    pub fn is_dir(&self) -> bool {
        self.is_dir
    }

    /// Index of the parent directory in [`OverlayFst::entries`].
    pub fn parent(&self) -> usize {
        self.parent
    }

    /// For directories: exclusive end index of this subtree in `entries`.
    /// For files: file size in bytes.
    pub fn next_or_length(&self) -> u32 {
        self.next_or_length
    }

    /// Entry name (empty for the root directory).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Stable NUL-terminated C string pointer for this entry's name (null for
    /// the root directory). Remains valid across [`OverlayFst::rebuild`] calls
    /// for as long as the owning [`OverlayFst`] stays alive.
    pub fn name_ptr(&self) -> *const c_char {
        self.name_ptr
    }

    /// Stable C string view for this entry's name, if non-empty.
    pub fn name_cstr(&self) -> Option<&CStr> {
        if self.name_ptr.is_null() {
            None
        } else {
            // Safety: `name_ptr` comes from `NameArena::intern` and lives as
            // long as `&self` (which borrows from `OverlayFst`).
            Some(unsafe { CStr::from_ptr(self.name_ptr) })
        }
    }

    /// Public Dolphin `EntryNum` returned by path lookup and directory iteration.
    pub fn entry_num(&self) -> i32 {
        self.entry_num
    }

    /// Disc partition offset and length for unoverlaid disc files.
    pub fn disc_extent(&self) -> Option<DiscFileExtent> {
        self.disc_extent
    }

    /// Host filesystem path when this entry is served from an overlay.
    pub fn overlay_path(&self) -> Option<&Path> {
        self.overlay_path.as_deref()
    }
}

/// Append-only interned C-string arena.
///
/// Strings are owned as raw pointers created via [`CString::into_raw`] and
/// only freed in [`Drop`]. Existing pointers are never moved, retagged, or
/// freed across overlay rebuilds, preventing `DVDReadDir` `dirent.name`
/// pointers from dangling.
struct NameArena {
    by_name: HashMap<String, *mut c_char>,
    ptrs: Vec<*mut c_char>,
}

// Safety: stored pointers point to immutable heap-allocated C strings owned
// exclusively by this arena until Drop.
unsafe impl Send for NameArena {}
unsafe impl Sync for NameArena {}

impl NameArena {
    fn new() -> Self {
        Self {
            by_name: HashMap::new(),
            ptrs: Vec::new(),
        }
    }

    fn intern(&mut self, name: &str) -> *const c_char {
        if name.is_empty() {
            return std::ptr::null();
        }
        if let Some(&ptr) = self.by_name.get(name) {
            return ptr as *const c_char;
        }
        let sanitized = match CString::new(name) {
            Ok(c) => c,
            Err(_) => {
                let prefix = name.split('\0').next().unwrap_or("");
                if prefix.is_empty() {
                    return std::ptr::null();
                }
                CString::new(prefix).unwrap_or_default()
            }
        };
        let ptr = sanitized.into_raw();
        self.ptrs.push(ptr);
        self.by_name.insert(name.to_owned(), ptr);
        ptr as *const c_char
    }
}

impl Drop for NameArena {
    fn drop(&mut self) {
        for ptr in self.ptrs.drain(..) {
            // Safety: every pointer in `ptrs` came from `CString::into_raw`
            // and is freed exactly once here.
            unsafe {
                drop(CString::from_raw(ptr));
            }
        }
    }
}

#[derive(Clone)]
struct TreeNode {
    name: String,
    is_dir: bool,
    entry_num: i32,
    size: u32,
    disc_extent: Option<DiscFileExtent>,
    overlay_path: Option<PathBuf>,
    children: Vec<TreeNode>,
}

/// Mutable runtime FST supporting case-insensitive path lookup, stable overlay
/// `EntryNum` assignment, current working directory tracking, and lifetime-safe
/// directory entry names.
pub struct OverlayFst {
    base_root: TreeNode,
    /// Stable `EntryNum` assignments for overlay-added paths (lowercased canonical path -> entry_num).
    overlay_entry_nums: HashMap<String, i32>,
    next_entry_num: i32,
    /// Append-only interned C-string arena keeping `DVDReadDir` names alive across rebuilds.
    name_arena: NameArena,
    /// Flattened DFS entries (index 0 is root `"/"`).
    entries: Vec<OverlayEntry>,
    /// Public `EntryNum` -> index in `entries` (`None` if removed by an overlay update).
    entry_num_to_index: Vec<Option<usize>>,
    /// Current working directory index in `entries`.
    current_dir: usize,
    current_path: String,
}

impl OverlayFst {
    /// Parse a GameCube FST from raw `fst.bin` bytes (unshifted 32-bit offsets).
    pub fn from_raw_fst(raw_fst: &[u8]) -> Result<Self> {
        Self::from_raw_fst_wii(raw_fst, false)
    }

    /// Parse a GameCube or Wii FST from raw `fst.bin` bytes.
    ///
    /// When `is_wii` is `true`, file offsets are multiplied by 4 per the Wii
    /// partition FST encoding.
    pub fn from_raw_fst_wii(raw_fst: &[u8], is_wii: bool) -> Result<Self> {
        if raw_fst.len() < 12 {
            return Err(Error::InvalidIso("FST is too small".into()));
        }
        let total = io::read_u32_be(raw_fst, 8) as usize;
        if total == 0 {
            return Err(Error::InvalidIso("FST has zero entries".into()));
        }
        let string_table_offset = total
            .checked_mul(12)
            .ok_or_else(|| Error::InvalidIso("FST entry count overflow".into()))?;
        if string_table_offset > raw_fst.len() {
            return Err(Error::InvalidIso("FST entries exceed FST size".into()));
        }

        let mut name_bytes = 0usize;
        let (base_root, _) = parse_dir(raw_fst, string_table_offset, 0, total, is_wii, 0, &mut name_bytes)?;
        let next_entry_num =
            i32::try_from(total).map_err(|_| Error::InvalidIso("FST entry count exceeds i32::MAX".into()))?;

        let mut state = Self {
            base_root,
            overlay_entry_nums: HashMap::new(),
            next_entry_num,
            name_arena: NameArena::new(),
            entries: Vec::new(),
            entry_num_to_index: Vec::new(),
            current_dir: 0,
            current_path: "/".to_string(),
        };
        state.rebuild(&[]);
        Ok(state)
    }

    /// Rebuild the merged FST from the base disc FST and `overlays`.
    ///
    /// Overlay-added paths receive stable `EntryNum` values that persist across
    /// removals and re-additions. Previously interned entry name pointers
    /// remain valid for the lifetime of this [`OverlayFst`].
    pub fn rebuild(&mut self, overlays: &[OverlaySpec]) {
        let mut root = self.base_root.clone();
        for spec in overlays {
            apply_overlay(&mut root, spec, &mut self.overlay_entry_nums, &mut self.next_entry_num);
        }

        let mut entries = Vec::new();
        flatten(&root, 0, &mut self.name_arena, &mut entries);

        let mut max_entry_num = self.next_entry_num.max(0) as usize;
        for e in &entries {
            if e.entry_num >= 0 && (e.entry_num as usize) >= max_entry_num {
                max_entry_num = e.entry_num as usize + 1;
            }
        }
        let mut map = vec![None; max_entry_num];
        for (idx, e) in entries.iter().enumerate() {
            if e.entry_num >= 0 {
                map[e.entry_num as usize] = Some(idx);
            }
        }

        self.entries = entries;
        self.entry_num_to_index = map;

        // Re-resolve current_dir by path so DVDChangeDir survives overlay rebuilds.
        let path = self.current_path.clone();
        if let Some(entry_num) = self.path_to_entrynum(&path)
            && let Some(idx) = self.entry_num_to_index.get(entry_num as usize).copied().flatten()
            && self.entries[idx].is_dir
        {
            self.current_dir = idx;
            return;
        }
        self.current_dir = 0;
        self.current_path = "/".to_string();
    }

    /// All flattened DFS entries in the active merged FST.
    pub fn entries(&self) -> &[OverlayEntry] {
        &self.entries
    }

    /// Look up an active entry by its Dolphin `EntryNum`, returning its flat
    /// index and entry metadata.
    pub fn entry_by_num(&self, entry_num: i32) -> Option<(usize, &OverlayEntry)> {
        if entry_num < 0 {
            return None;
        }
        let idx = self.entry_num_to_index.get(entry_num as usize).copied().flatten()?;
        let entry = self.entries.get(idx)?;
        Some((idx, entry))
    }

    /// Resolve a path (absolute or relative to [`Self::current_path`],
    /// case-insensitive, supporting `.` and `..`) to its Dolphin `EntryNum`.
    pub fn path_to_entrynum(&self, path: &str) -> Option<i32> {
        if self.entries.is_empty() {
            return None;
        }
        let mut cur = if path.starts_with('/') { 0 } else { self.current_dir };
        for comp in path.split('/').filter(|s| !s.is_empty()) {
            if !self.entries.get(cur).is_some_and(|e| e.is_dir) {
                return None;
            }
            if comp == "." {
                continue;
            }
            if comp == ".." {
                cur = self.entries[cur].parent;
                continue;
            }
            cur = self.find_in_dir(cur, comp)?;
        }
        Some(self.entries[cur].entry_num)
    }

    /// Reconstruct the canonical absolute path for the entry at flat `index`.
    /// Directories include a trailing `'/'`.
    pub fn build_path(&self, index: usize) -> String {
        if index == 0 || index >= self.entries.len() {
            return "/".to_string();
        }
        let is_dir = self.entries[index].is_dir;
        let mut parts = Vec::new();
        let mut cur = index;
        while cur > 0 && cur < self.entries.len() {
            parts.push(self.entries[cur].name.as_str());
            let parent = self.entries[cur].parent;
            if parent == cur {
                break;
            }
            cur = parent;
        }
        let mut out = String::from("/");
        for (i, part) in parts.iter().rev().enumerate() {
            if i > 0 {
                out.push('/');
            }
            out.push_str(part);
        }
        if is_dir {
            out.push('/');
        }
        out
    }

    /// List every file path (canonical `"/dir/name"`) in the active merged FST.
    pub fn list_files(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (idx, entry) in self.entries.iter().enumerate() {
            if entry.is_dir || entry.name.is_empty() {
                continue;
            }
            out.push(self.build_path(idx));
        }
        out
    }

    /// Flat index of the current working directory.
    pub fn current_dir(&self) -> usize {
        self.current_dir
    }

    /// Canonical path of the current working directory (e.g. `"/"` or `"/audio/"`).
    pub fn current_path(&self) -> &str {
        &self.current_path
    }

    /// Change the current working directory by path. Returns `true` on success.
    pub fn change_dir(&mut self, path: &str) -> bool {
        let Some(entry_num) = self.path_to_entrynum(path) else {
            return false;
        };
        self.change_dir_entry(entry_num)
    }

    /// Change the current working directory by `EntryNum`. Returns `true` on success.
    pub fn change_dir_entry(&mut self, entry_num: i32) -> bool {
        let Some((idx, entry)) = self.entry_by_num(entry_num) else {
            return false;
        };
        if !entry.is_dir {
            return false;
        }
        self.current_dir = idx;
        self.current_path = self.build_path(idx);
        true
    }

    fn find_in_dir(&self, dir_idx: usize, name: &str) -> Option<usize> {
        let dir = self.entries.get(dir_idx)?;
        if !dir.is_dir {
            return None;
        }
        let end = (dir.next_or_length as usize).min(self.entries.len());
        let mut i = dir_idx + 1;
        while i < end {
            let e = &self.entries[i];
            if e.name.eq_ignore_ascii_case(name) {
                return Some(i);
            }
            if e.is_dir {
                let next = e.next_or_length as usize;
                i = if next > i { next } else { i + 1 };
            } else {
                i += 1;
            }
        }
        None
    }
}

const MAX_DIR_DEPTH: usize = 128;

fn read_node_name(
    raw_fst: &[u8],
    string_table_offset: usize,
    entry_offset: usize,
    name_bytes: &mut usize,
) -> Result<String> {
    let name_offset = io::read_u24_be(raw_fst, entry_offset + 1) as usize;
    let slice = string_table_offset
        .checked_add(name_offset)
        .and_then(|start| raw_fst.get(start..))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::InvalidIso("FST name offset is out of bounds".into()))?;
    let raw_name = &slice[..slice.iter().position(|&b| b == 0).unwrap_or(slice.len())];
    *name_bytes = name_bytes.saturating_add(raw_name.len());
    if *name_bytes > MAX_NAME_BYTES {
        return Err(Error::InvalidIso(format!(
            "FST names exceed {MAX_NAME_BYTES} byte limit"
        )));
    }
    Ok(String::from_utf8_lossy(raw_name).into_owned())
}

fn parse_dir(
    raw_fst: &[u8],
    string_table_offset: usize,
    dir_idx: usize,
    limit: usize,
    is_wii: bool,
    depth: usize,
    name_bytes: &mut usize,
) -> Result<(TreeNode, usize)> {
    if depth > MAX_DIR_DEPTH {
        return Err(Error::InvalidIso("FST directory nesting exceeds depth limit".into()));
    }
    let dir_off = dir_idx * 12;
    let name = if dir_idx == 0 {
        String::new()
    } else {
        read_node_name(raw_fst, string_table_offset, dir_off, name_bytes)?
    };
    let raw_end = io::read_u32_be(raw_fst, dir_off + 8) as usize;
    let end = raw_end.min(limit).max(dir_idx + 1);
    let mut children = Vec::new();
    let mut i = dir_idx + 1;
    while i < end {
        let child_off = i * 12;
        let is_dir = raw_fst[child_off] != 0;
        if is_dir {
            let (sub, next_i) = parse_dir(raw_fst, string_table_offset, i, end, is_wii, depth + 1, name_bytes)?;
            children.push(sub);
            i = if next_i > i { next_i } else { i + 1 };
        } else {
            let child_name = read_node_name(raw_fst, string_table_offset, child_off, name_bytes)?;
            let raw_file_offset = io::read_u32_be(raw_fst, child_off + 4);
            let file_size = io::read_u32_be(raw_fst, child_off + 8);
            let byte_offset = if is_wii {
                u64::from(raw_file_offset) * 4
            } else {
                u64::from(raw_file_offset)
            };
            children.push(TreeNode {
                name: child_name,
                is_dir: false,
                entry_num: i as i32,
                size: file_size,
                disc_extent: Some(DiscFileExtent {
                    offset: byte_offset,
                    length: file_size,
                }),
                overlay_path: None,
                children: Vec::new(),
            });
            i += 1;
        }
    }
    Ok((
        TreeNode {
            name,
            is_dir: true,
            entry_num: dir_idx as i32,
            size: 0,
            disc_extent: None,
            overlay_path: None,
            children,
        },
        end,
    ))
}

fn apply_overlay(
    root: &mut TreeNode,
    spec: &OverlaySpec,
    entry_nums: &mut HashMap<String, i32>,
    next_entry_num: &mut i32,
) {
    let comps: Vec<&str> = spec
        .disc_path
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if comps.is_empty() || comps.contains(&"..") {
        return;
    }

    let mut cur = root;
    let mut canonical = String::new();
    for &dir_name in &comps[..comps.len() - 1] {
        canonical.push('/');
        canonical.push_str(&dir_name.to_ascii_lowercase());
        if let Some(pos) = cur.children.iter().position(|c| c.name.eq_ignore_ascii_case(dir_name)) {
            if !cur.children[pos].is_dir {
                return; // conflict with existing file
            }
            cur = &mut cur.children[pos];
        } else {
            let entry_num = *entry_nums.entry(canonical.clone()).or_insert_with(|| {
                let n = *next_entry_num;
                *next_entry_num += 1;
                n
            });
            cur.children.push(TreeNode {
                name: dir_name.to_string(),
                is_dir: true,
                entry_num,
                size: 0,
                disc_extent: None,
                overlay_path: None,
                children: Vec::new(),
            });
            cur = cur.children.last_mut().unwrap();
        }
    }

    let file_name = comps[comps.len() - 1];
    canonical.push('/');
    canonical.push_str(&file_name.to_ascii_lowercase());

    if let Some(pos) = cur.children.iter().position(|c| c.name.eq_ignore_ascii_case(file_name)) {
        if cur.children[pos].is_dir {
            return; // conflict with existing directory
        }
        cur.children[pos].size = spec.size;
        cur.children[pos].disc_extent = None;
        cur.children[pos].overlay_path = Some(spec.host_path.clone());
    } else {
        let entry_num = *entry_nums.entry(canonical).or_insert_with(|| {
            let n = *next_entry_num;
            *next_entry_num += 1;
            n
        });
        cur.children.push(TreeNode {
            name: file_name.to_string(),
            is_dir: false,
            entry_num,
            size: spec.size,
            disc_extent: None,
            overlay_path: Some(spec.host_path.clone()),
            children: Vec::new(),
        });
    }
}

fn flatten(node: &TreeNode, parent_idx: usize, arena: &mut NameArena, out: &mut Vec<OverlayEntry>) {
    let my_idx = out.len();
    let name_ptr = arena.intern(&node.name);
    out.push(OverlayEntry {
        is_dir: node.is_dir,
        parent: parent_idx,
        next_or_length: if node.is_dir { 0 } else { node.size },
        name: node.name.clone(),
        name_ptr,
        entry_num: node.entry_num,
        disc_extent: node.disc_extent,
        overlay_path: node.overlay_path.clone(),
    });
    if node.is_dir {
        for child in &node.children {
            flatten(child, my_idx, arena, out);
        }
        let end_idx = out.len() as u32;
        out[my_idx].next_or_length = end_idx;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_node(is_dir: bool, name_off: u32, offset: u32, length: u32) -> [u8; 12] {
        let mut b = [0u8; 12];
        b[0] = u8::from(is_dir);
        let nb = name_off.to_be_bytes();
        b[1..4].copy_from_slice(&nb[1..4]);
        b[4..8].copy_from_slice(&offset.to_be_bytes());
        b[8..12].copy_from_slice(&length.to_be_bytes());
        b
    }

    fn make_test_fst() -> Vec<u8> {
        let mut strings = Vec::new();
        let add_str = |s: &mut Vec<u8>, name: &str| -> u32 {
            let off = s.len() as u32;
            s.extend_from_slice(name.as_bytes());
            s.push(0);
            off
        };
        let n_file = add_str(&mut strings, "PlFxNr.dat");
        let n_dir = add_str(&mut strings, "audio");
        let n_sub = add_str(&mut strings, "bgm.hps");

        let nodes = [
            encode_node(true, 0, 0, 4),
            encode_node(false, n_file, 0x1000, 1024),
            encode_node(true, n_dir, 0, 4),
            encode_node(false, n_sub, 0x2000, 4096),
        ];
        let mut raw = Vec::new();
        for n in &nodes {
            raw.extend_from_slice(n);
        }
        raw.extend_from_slice(&strings);
        raw
    }

    #[test]
    fn overlay_preserves_base_and_assigns_stable_entrynums() {
        let raw = make_test_fst();
        let mut fst = OverlayFst::from_raw_fst(&raw).unwrap();
        assert_eq!(fst.path_to_entrynum("/PlFxNr.dat"), Some(1));
        assert_eq!(fst.path_to_entrynum("/plfxnr.dat"), Some(1));
        assert_eq!(fst.path_to_entrynum("/audio/bgm.hps"), Some(3));
        assert_eq!(fst.list_files(), vec!["/PlFxNr.dat", "/audio/bgm.hps"]);

        // Capture a raw name pointer before overlay rebuilds.
        let ptr_before = fst.entry_by_num(1).unwrap().1.name_ptr();
        assert!(!ptr_before.is_null());

        let overlays = vec![
            OverlaySpec {
                disc_path: "/plfxnr.dat".into(),
                host_path: PathBuf::from("/tmp/skin.dat"),
                size: 2048,
            },
            OverlaySpec {
                disc_path: "/mods/custom.dat".into(),
                host_path: PathBuf::from("/tmp/custom.dat"),
                size: 512,
            },
        ];
        fst.rebuild(&overlays);
        assert_eq!(fst.path_to_entrynum("/PlFxNr.dat"), Some(1));
        let (_, e1) = fst.entry_by_num(1).unwrap();
        assert_eq!(e1.next_or_length(), 2048);
        assert_eq!(e1.overlay_path(), Some(Path::new("/tmp/skin.dat")));
        assert_eq!(e1.name_ptr(), ptr_before);

        let custom_num = fst.path_to_entrynum("/mods/custom.dat").unwrap();
        assert!(custom_num >= 4);
        let custom_ptr = fst.entry_by_num(custom_num).unwrap().1.name_ptr();

        // Rebuilding without custom.dat removes it from FST, while keeping its
        // previously handed-out name pointer alive in the arena.
        fst.rebuild(&[]);
        assert_eq!(fst.path_to_entrynum("/mods/custom.dat"), None);
        assert_eq!(fst.entry_by_num(1).unwrap().1.next_or_length(), 1024);
        let old_custom_name = unsafe { CStr::from_ptr(custom_ptr) }.to_str().unwrap();
        assert_eq!(old_custom_name, "custom.dat");

        // Re-adding gets the exact same EntryNum and interned name pointer.
        fst.rebuild(&overlays);
        assert_eq!(fst.path_to_entrynum("/mods/custom.dat"), Some(custom_num));
        assert_eq!(fst.entry_by_num(custom_num).unwrap().1.name_ptr(), custom_ptr);
    }

    #[test]
    fn change_dir_and_relative_paths_survive_overlay_rebuild() {
        let raw = make_test_fst();
        let mut fst = OverlayFst::from_raw_fst(&raw).unwrap();
        assert!(fst.change_dir("audio"));
        assert_eq!(fst.current_path(), "/audio/");
        assert_eq!(fst.path_to_entrynum("bgm.hps"), Some(3));
        assert_eq!(fst.path_to_entrynum("../PlFxNr.dat"), Some(1));
        assert_eq!(fst.path_to_entrynum("./BGM.HPS"), Some(3));

        fst.rebuild(&[OverlaySpec {
            disc_path: "/mods/extra.dat".into(),
            host_path: PathBuf::from("/tmp/extra.dat"),
            size: 64,
        }]);
        assert_eq!(fst.current_path(), "/audio/");
        assert_eq!(fst.path_to_entrynum("bgm.hps"), Some(3));
    }
}
