//! Pure-Rust GameCube/Wii runtime DVD layer: case-insensitive FST with file
//! overlays, thread-safe synchronous reads/listing, DOL extraction, and
//! [`DiskId`] metadata.
//!
//! Works out of the box on raw `.iso`/`.gcm` images without `nod` or C
//! dependencies, and automatically handles `.ciso`, `.gcz`, `.rvz`, `.wia`,
//! `.wbfs`, and Wii discs when the `compressed` feature is also enabled.

pub mod fst;

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::{DiscHeader, Error, GAMECUBE_MAGIC, MAX_DISK_FST_BYTES, Result, io};

pub use fst::{DiscFileExtent, OverlayEntry, OverlayFst, OverlaySpec};

/// Maximum DOL binary size accepted from an unverified raw image (64 MiB).
const MAX_DOL_BYTES: usize = 64 * 1024 * 1024;
const DOL_HEADER_SIZE: usize = 0x100;

/// Dolphin-compatible 32-byte disc identifier (`DVDDiskID`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub struct DiskId {
    /// Four-byte game code (e.g. `b"GALE"`).
    pub game_name: [u8; 4],
    /// Two-byte publisher/maker code (e.g. `b"01"`).
    pub company: [u8; 2],
    /// Multi-disc index (0 for disc 1).
    pub disk_number: u8,
    /// Disc revision (e.g. `2` for Melee NTSC 1.02).
    pub game_version: u8,
    /// Audio streaming flag.
    pub streaming: u8,
    /// Audio streaming buffer size.
    pub streaming_buf_size: u8,
    /// Trailing reserved header bytes.
    pub padding: [u8; 22],
}

impl DiskId {
    /// Combined 6-byte game ID string (e.g. `"GALE01"`).
    pub fn game_id(&self) -> String {
        let mut bytes = [0u8; 6];
        bytes[..4].copy_from_slice(&self.game_name);
        bytes[4..6].copy_from_slice(&self.company);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// An open file handle backed by either a raw disc slice, a `nod` partition
/// stream (when `compressed` is enabled), or an overlaid host file.
pub struct DvdFileHandle {
    source: FileSource,
}

enum FileSource {
    RawDisc {
        file: File,
        base_offset: u64,
        length: u64,
    },
    #[cfg(feature = "compressed")]
    NodDisc(nod::read::OwnedFileReader),
    Overlay(File),
}

impl DvdFileHandle {
    /// Construct a file handle directly backed by an open host file.
    pub fn from_host_file(file: File) -> Self {
        Self {
            source: FileSource::Overlay(file),
        }
    }

    /// Read up to `dst.len()` bytes starting at `offset` within the file.
    pub fn read_at(&mut self, offset: u64, dst: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.source {
            FileSource::RawDisc {
                file,
                base_offset,
                length,
            } => {
                if offset >= *length || dst.is_empty() {
                    return Ok(0);
                }
                let avail = (*length - offset).min(dst.len() as u64) as usize;
                let abs = base_offset
                    .checked_add(offset)
                    .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "offset overflow"))?;
                file.seek(SeekFrom::Start(abs))?;
                read_fully(file, &mut dst[..avail])
            }
            #[cfg(feature = "compressed")]
            FileSource::NodDisc(reader) => {
                reader.seek(SeekFrom::Start(offset))?;
                read_fully(reader, dst)
            }
            FileSource::Overlay(file) => {
                file.seek(SeekFrom::Start(offset))?;
                read_fully(file, dst)
            }
        }
    }

    /// Seek the underlying file stream to `offset`.
    pub fn seek_to(&mut self, offset: u64) -> std::io::Result<()> {
        match &mut self.source {
            FileSource::RawDisc {
                file,
                base_offset,
                length,
            } => {
                let clamped = offset.min(*length);
                let abs = base_offset
                    .checked_add(clamped)
                    .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "offset overflow"))?;
                file.seek(SeekFrom::Start(abs))?;
                Ok(())
            }
            #[cfg(feature = "compressed")]
            FileSource::NodDisc(reader) => {
                reader.seek(SeekFrom::Start(offset))?;
                Ok(())
            }
            FileSource::Overlay(file) => {
                file.seek(SeekFrom::Start(offset))?;
                Ok(())
            }
        }
    }
}

fn read_fully(reader: &mut impl Read, dst: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0usize;
    while total < dst.len() {
        match reader.read(&mut dst[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

pub(crate) enum DiscBackend {
    Raw {
        path: PathBuf,
        file_len: u64,
    },
    #[cfg(feature = "compressed")]
    Nod(Box<crate::compressed::NodBackend>),
}

impl DiscBackend {
    fn open_extent(&self, extent: DiscFileExtent) -> Result<DvdFileHandle> {
        match self {
            DiscBackend::Raw { path, file_len } => {
                let end = extent
                    .offset
                    .checked_add(u64::from(extent.length))
                    .ok_or_else(|| Error::InvalidIso("disc file extent overflow".into()))?;
                if end > *file_len {
                    return Err(Error::InvalidIso("disc file extends past end of ISO".into()));
                }
                let file = File::open(path)?;
                Ok(DvdFileHandle {
                    source: FileSource::RawDisc {
                        file,
                        base_offset: extent.offset,
                        length: u64::from(extent.length),
                    },
                })
            }
            #[cfg(feature = "compressed")]
            DiscBackend::Nod(nod_backend) => {
                let reader = nod_backend.open_extent(extent)?;
                Ok(DvdFileHandle {
                    source: FileSource::NodDisc(reader),
                })
            }
        }
    }
}

/// Thread-safe open GameCube/Wii disc with case-insensitive FST, runtime file
/// overlays, DOL access, and synchronous or handle-based file reads.
pub struct DvdDisc {
    backend: DiscBackend,
    header: DiscHeader,
    disk_id: DiskId,
    raw_dol: Arc<[u8]>,
    fst: Mutex<OverlayFst>,
}

impl DvdDisc {
    /// Open a GameCube `.iso`/`.gcm` image (or any compressed/Wii format such
    /// as `.ciso`, `.gcz`, `.rvz`, `.wia`, `.wbfs` when the `compressed`
    /// feature is enabled).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if looks_like_raw_gc_iso(path)? {
            return Self::open_raw_gc(path);
        }

        #[cfg(feature = "compressed")]
        {
            Self::open_via_nod(path, 1)
        }

        #[cfg(not(feature = "compressed"))]
        {
            Err(Error::InvalidIso(
                "not a raw GameCube disc image (enable the `compressed` feature for .ciso/.gcz/.rvz/.wia/.wbfs/Wii discs)"
                    .into(),
            ))
        }
    }

    /// Open a raw uncompressed GameCube `.iso`/`.gcm` image directly without `nod`.
    pub fn open_raw_gc(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < 0x440 {
            return Err(Error::InvalidIso("image is smaller than 0x440-byte boot header".into()));
        }

        let mut boot = [0u8; 0x440];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut boot)?;
        if io::read_u32_be(&boot, 0x1C) != GAMECUBE_MAGIC {
            return Err(Error::InvalidIso("not a GameCube disc image".into()));
        }

        let header = DiscHeader {
            game_id: String::from_utf8_lossy(&boot[0..6]).into_owned(),
            revision: boot[7],
            title: io::read_cstring(&boot[..0x400], 0x20),
        };
        let mut disk_id = DiskId::default();
        disk_id.game_name.copy_from_slice(&boot[0..4]);
        disk_id.company.copy_from_slice(&boot[4..6]);
        disk_id.disk_number = boot[6];
        disk_id.game_version = boot[7];
        disk_id.streaming = boot[8];
        disk_id.streaming_buf_size = boot[9];

        let dol_offset = u64::from(io::read_u32_be(&boot, 0x0420));
        let fst_offset = u64::from(io::read_u32_be(&boot, 0x0424));
        let fst_size = io::read_u32_be(&boot, 0x0428) as usize;
        if fst_size > MAX_DISK_FST_BYTES {
            return Err(Error::InvalidIso(format!(
                "FST exceeds {MAX_DISK_FST_BYTES} byte limit"
            )));
        }
        let fst_end = fst_offset
            .checked_add(fst_size as u64)
            .ok_or_else(|| Error::InvalidIso("FST range overflow".into()))?;
        if fst_end > file_len {
            return Err(Error::InvalidIso("FST extends past end of ISO".into()));
        }

        file.seek(SeekFrom::Start(fst_offset))?;
        let mut raw_fst = vec![0u8; fst_size];
        file.read_exact(&mut raw_fst)?;
        let fst = OverlayFst::from_raw_fst(&raw_fst)?;

        let raw_dol = read_raw_dol(&mut file, dol_offset, file_len)?;

        Ok(Self {
            backend: DiscBackend::Raw {
                path: path.to_path_buf(),
                file_len,
            },
            header,
            disk_id,
            raw_dol,
            fst: Mutex::new(fst),
        })
    }

    #[cfg(feature = "compressed")]
    pub(crate) fn from_opened_nod(opened: crate::compressed::OpenedNod) -> Self {
        Self {
            backend: DiscBackend::Nod(Box::new(opened.backend)),
            header: opened.header,
            disk_id: opened.disk_id,
            raw_dol: opened.raw_dol,
            fst: Mutex::new(opened.fst),
        }
    }

    #[cfg(feature = "compressed")]
    pub(crate) fn open_via_nod(path: &Path, preloader_threads: usize) -> Result<Self> {
        let opened = crate::compressed::open_nod(path, preloader_threads)?;
        Ok(Self::from_opened_nod(opened))
    }

    /// Return the disc boot header.
    pub fn header(&self) -> &DiscHeader {
        &self.header
    }

    /// Return the 32-byte Dolphin [`DiskId`].
    pub fn disk_id(&self) -> DiskId {
        self.disk_id
    }

    /// Return the main executable (`main.dol`) bytes, or an empty slice if the
    /// image has no DOL header.
    pub fn dol_bytes(&self) -> &[u8] {
        &self.raw_dol
    }

    /// Replace the active overlay file table and rebuild the merged FST.
    pub fn apply_overlays(&self, overlays: &[OverlaySpec]) {
        self.fst_lock().rebuild(overlays);
    }

    /// List every file path (`"/dir/name"`) in the active merged FST.
    pub fn list_files(&self) -> Vec<String> {
        self.fst_lock().list_files()
    }

    /// Resolve a path (case-insensitive, absolute or relative to current dir)
    /// to its Dolphin `EntryNum`.
    pub fn path_to_entrynum(&self, path: &str) -> Option<i32> {
        self.fst_lock().path_to_entrynum(path)
    }

    /// Open a streaming handle to a file by its Dolphin `EntryNum`, returning
    /// the handle and the file's active length in bytes.
    pub fn open_entry(&self, entry_num: i32) -> Result<(DvdFileHandle, u32)> {
        enum Pending {
            Overlay(PathBuf),
            Disc(DiscFileExtent),
        }

        let (pending, length) = {
            let fst = self.fst_lock();
            let Some((_, entry)) = fst.entry_by_num(entry_num) else {
                return Err(Error::FileNotFound(format!("entry {entry_num}")));
            };
            if entry.is_dir() {
                return Err(Error::FileNotFound(format!("entry {entry_num} is a directory")));
            }
            let length = entry.next_or_length();
            let pending = if let Some(host_path) = entry.overlay_path() {
                Pending::Overlay(host_path.to_path_buf())
            } else if let Some(extent) = entry.disc_extent() {
                Pending::Disc(extent)
            } else {
                return Err(Error::FileNotFound(format!("entry {entry_num}")));
            };
            (pending, length)
        };

        let handle = match pending {
            Pending::Overlay(host_path) => DvdFileHandle::from_host_file(File::open(host_path)?),
            Pending::Disc(extent) => self.backend.open_extent(extent)?,
        };
        Ok((handle, length))
    }

    /// Open a streaming handle to a file by path, returning the handle and its
    /// active length in bytes.
    pub fn open_file(&self, path: &str) -> Result<(DvdFileHandle, u32)> {
        let entry_num = self
            .path_to_entrynum(path)
            .ok_or_else(|| Error::FileNotFound(path.to_owned()))?;
        self.open_entry(entry_num)
    }

    /// Read a disc or overlay file synchronously into memory (thread-safe).
    pub fn read_file_sync(&self, path: &str) -> Result<Vec<u8>> {
        let (mut handle, length) = self.open_file(path)?;
        let len = length as usize;
        let mut buf = vec![0u8; len];
        if len > 0 {
            let got = handle.read_at(0, &mut buf)?;
            if got < len {
                return Err(Error::InvalidIso(format!(
                    "short read for {path}: expected {len} bytes, got {got}"
                )));
            }
        }
        Ok(buf)
    }

    #[cfg(any(feature = "c-api", test))]
    pub(crate) fn fst_lock(&self) -> MutexGuard<'_, OverlayFst> {
        self.fst.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(not(any(feature = "c-api", test)))]
    fn fst_lock(&self) -> MutexGuard<'_, OverlayFst> {
        self.fst.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Open a GameCube/Wii disc image for runtime FST, overlay, and sync file
/// access.
pub fn open_disc(path: impl AsRef<Path>) -> Result<DvdDisc> {
    DvdDisc::open(path)
}

fn looks_like_raw_gc_iso(path: &Path) -> Result<bool> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len < 0x20 {
        return Ok(false);
    }
    let mut prefix = [0u8; 0x20];
    file.read_exact(&mut prefix)?;
    let is_container = &prefix[0..4] == b"CISO"
        || &prefix[0..4] == b"WBFS"
        || &prefix[0..4] == b"WIA\x01"
        || &prefix[0..4] == b"RVZ\x01"
        || prefix[0..4] == [0x01, 0xC0, 0x0B, 0xB1];
    Ok(!is_container && io::read_u32_be(&prefix, 0x1C) == GAMECUBE_MAGIC)
}

fn read_raw_dol(file: &mut File, dol_offset: u64, file_len: u64) -> Result<Arc<[u8]>> {
    if dol_offset == 0 {
        return Ok(Arc::from([]));
    }
    let header_end = dol_offset
        .checked_add(DOL_HEADER_SIZE as u64)
        .ok_or_else(|| Error::InvalidIso("DOL header offset overflow".into()))?;
    if header_end > file_len {
        return Err(Error::InvalidIso("DOL header extends past end of ISO".into()));
    }
    let mut hdr = [0u8; DOL_HEADER_SIZE];
    file.seek(SeekFrom::Start(dol_offset))?;
    file.read_exact(&mut hdr)?;

    let mut dol_size = DOL_HEADER_SIZE as u64;
    // 7 text sections (offsets 0x00..0x1C, sizes 0x90..0xAC) +
    // 11 data sections (offsets 0x1C..0x48, sizes 0xAC..0xD8).
    for i in 0..18 {
        let sec_off = u64::from(io::read_u32_be(&hdr, i * 4));
        let sec_size = u64::from(io::read_u32_be(&hdr, 0x90 + i * 4));
        if sec_size > 0 {
            let end = sec_off
                .checked_add(sec_size)
                .ok_or_else(|| Error::InvalidIso("DOL section range overflow".into()))?;
            if end > dol_size {
                dol_size = end;
            }
        }
    }
    if dol_size as usize > MAX_DOL_BYTES {
        return Err(Error::InvalidIso(format!("DOL exceeds {MAX_DOL_BYTES} byte limit")));
    }
    let dol_end = dol_offset
        .checked_add(dol_size)
        .ok_or_else(|| Error::InvalidIso("DOL range overflow".into()))?;
    if dol_end > file_len {
        return Err(Error::InvalidIso("DOL extends past end of ISO".into()));
    }

    let mut buf = vec![0u8; dol_size as usize];
    buf[..DOL_HEADER_SIZE].copy_from_slice(&hdr);
    if dol_size as usize > DOL_HEADER_SIZE {
        file.read_exact(&mut buf[DOL_HEADER_SIZE..])?;
    }
    Ok(Arc::from(buf.into_boxed_slice()))
}

#[cfg(test)]
pub(crate) mod test_support {
    /// Build a spec-compliant synthetic GameCube `.iso` image with boot header,
    /// bi2, apploader, a valid DOL (`0x120` bytes), FST, and two files
    /// (`/PlFxNr.dat` and `/audio/bgm.hps`).
    pub fn build_synthetic_gcm(pl_data: &[u8], bgm_data: &[u8]) -> Vec<u8> {
        const APPLOADER_OFFSET: usize = 0x2440;
        const DOL_OFFSET: usize = 0x2500;
        const FST_OFFSET: usize = 0x2800;
        const FILE1_OFFSET: usize = 0x3000;

        let file2_offset = (FILE1_OFFSET + pl_data.len() + 31) & !31;
        let total_size = ((file2_offset + bgm_data.len() + 0x7FFF) & !0x7FFF).max(0x8000);
        let mut data = vec![0u8; total_size];

        // Boot header
        data[0..6].copy_from_slice(b"GALE01");
        data[6] = 0; // disc_num
        data[7] = 2; // revision 1.02
        data[8] = 1; // streaming
        data[9] = 0; // streaming_buf_size
        data[0x1C..0x20].copy_from_slice(&crate::GAMECUBE_MAGIC.to_be_bytes());
        let title = b"Super Smash Bros. Melee";
        data[0x20..0x20 + title.len()].copy_from_slice(title);

        // Minimal apploader header at 0x2440 (32 bytes, size=0, trailer=0)
        data[APPLOADER_OFFSET..APPLOADER_OFFSET + 10].copy_from_slice(b"2001/10/04");

        // Minimal valid DOL at DOL_OFFSET: text0 at offset 0x100, size 0x20
        data[DOL_OFFSET..DOL_OFFSET + 4].copy_from_slice(&0x100u32.to_be_bytes());
        data[DOL_OFFSET + 0x90..DOL_OFFSET + 0x94].copy_from_slice(&0x20u32.to_be_bytes());
        for i in 0..0x20 {
            data[DOL_OFFSET + 0x100 + i] = (0xA0 + i) as u8;
        }

        // FST: root, PlFxNr.dat, audio/, audio/bgm.hps
        let names = b"PlFxNr.dat\0audio\0bgm.hps\0";
        let entries: [(u8, u32, u32, u32); 4] = [
            (1, 0, 0, 4),
            (0, 0, FILE1_OFFSET as u32, pl_data.len() as u32),
            (1, 11, 0, 4),
            (0, 17, file2_offset as u32, bgm_data.len() as u32),
        ];
        let fst_size = entries.len() * 12 + names.len();
        for (idx, (flags, name_off, offset, size)) in entries.into_iter().enumerate() {
            let pos = FST_OFFSET + idx * 12;
            data[pos..pos + 4].copy_from_slice(&name_off.to_be_bytes());
            data[pos] = flags;
            data[pos + 4..pos + 8].copy_from_slice(&offset.to_be_bytes());
            data[pos + 8..pos + 12].copy_from_slice(&size.to_be_bytes());
        }
        let str_off = FST_OFFSET + entries.len() * 12;
        data[str_off..str_off + names.len()].copy_from_slice(names);

        // BB2 pointers
        data[0x0420..0x0424].copy_from_slice(&(DOL_OFFSET as u32).to_be_bytes());
        data[0x0424..0x0428].copy_from_slice(&(FST_OFFSET as u32).to_be_bytes());
        data[0x0428..0x042C].copy_from_slice(&(fst_size as u32).to_be_bytes());
        data[0x042C..0x0430].copy_from_slice(&(fst_size as u32).to_be_bytes());

        // File payloads
        data[FILE1_OFFSET..FILE1_OFFSET + pl_data.len()].copy_from_slice(pl_data);
        data[file2_offset..file2_offset + bgm_data.len()].copy_from_slice(bgm_data);

        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn raw_dvd_disc_reads_files_dol_disk_id_and_overlays() {
        let dir = tempfile::tempdir().unwrap();
        let iso_path = dir.path().join("melee.iso");
        let pl_bytes = b"fox-vanilla-costume-bytes";
        let bgm_bytes = b"battlefield-hps-audio";
        fs::write(&iso_path, test_support::build_synthetic_gcm(pl_bytes, bgm_bytes)).unwrap();

        let disc = open_disc(&iso_path).unwrap();
        assert_eq!(disc.header().game_id, "GALE01");
        assert_eq!(disc.header().revision, 2);
        assert_eq!(disc.header().title, "Super Smash Bros. Melee");
        assert_eq!(disc.disk_id().game_id(), "GALE01");
        assert_eq!(disc.disk_id().game_version, 2);
        assert_eq!(disc.disk_id().streaming, 1);
        assert_eq!(disc.dol_bytes().len(), 0x120);
        assert_eq!(disc.dol_bytes()[0x100], 0xA0);

        assert_eq!(disc.list_files(), vec!["/PlFxNr.dat", "/audio/bgm.hps"]);
        assert_eq!(disc.read_file_sync("/plfxnr.dat").unwrap(), pl_bytes);
        assert_eq!(disc.read_file_sync("AUDIO/BGM.HPS").unwrap(), bgm_bytes);

        // Apply overlay replacing PlFxNr.dat and adding /mods/new.dat
        let skin_path = dir.path().join("skin.dat");
        let new_path = dir.path().join("new.dat");
        let skin_bytes = b"overlaid-fox-skin-data-longer";
        let new_bytes = b"brand-new-mod-file";
        fs::write(&skin_path, skin_bytes).unwrap();
        fs::write(&new_path, new_bytes).unwrap();

        disc.apply_overlays(&[
            OverlaySpec {
                disc_path: "/PLFXNR.DAT".into(),
                host_path: skin_path,
                size: skin_bytes.len() as u32,
            },
            OverlaySpec {
                disc_path: "/mods/new.dat".into(),
                host_path: new_path,
                size: new_bytes.len() as u32,
            },
        ]);

        assert_eq!(disc.read_file_sync("/PlFxNr.dat").unwrap(), skin_bytes);
        assert_eq!(disc.read_file_sync("/mods/new.dat").unwrap(), new_bytes);
        assert_eq!(disc.read_file_sync("/audio/bgm.hps").unwrap(), bgm_bytes);
        assert_eq!(
            disc.list_files(),
            vec!["/PlFxNr.dat", "/audio/bgm.hps", "/mods/new.dat"]
        );

        // Concurrent multi-threaded sync reads must never race on file seek offsets.
        let disc = Arc::new(disc);
        let mut threads = Vec::new();
        for _ in 0..4 {
            let d = Arc::clone(&disc);
            threads.push(thread::spawn(move || {
                for _ in 0..50 {
                    assert_eq!(d.read_file_sync("/PlFxNr.dat").unwrap(), skin_bytes);
                    assert_eq!(d.read_file_sync("/audio/bgm.hps").unwrap(), bgm_bytes);
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
    }

    // macOS APFS rejects invalid UTF-8 bytes in filenames (EILSEQ); test on non-macOS Unix.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn non_utf8_osstr_paths_are_supported() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let iso_name = OsStr::from_bytes(b"disc-\xFF\xFE.iso");
        let iso_path = dir.path().join(iso_name);
        fs::write(&iso_path, test_support::build_synthetic_gcm(b"abc", b"def")).unwrap();

        let overlay_name = OsStr::from_bytes(b"mod-\xFE.dat");
        let overlay_path = dir.path().join(overlay_name);
        fs::write(&overlay_path, b"non-utf8-overlay").unwrap();

        let disc = open_disc(&iso_path).unwrap();
        disc.apply_overlays(&[OverlaySpec {
            disc_path: "/PlFxNr.dat".into(),
            host_path: overlay_path,
            size: 16,
        }]);
        assert_eq!(disc.read_file_sync("/PlFxNr.dat").unwrap(), b"non-utf8-overlay");
    }
}
