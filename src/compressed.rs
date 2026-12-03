//! Compressed GameCube/Wii disc image support (`.ciso`, `.gcz`, `.rvz`,
//! `.wia`, `.wbfs`, `.iso`, `.gcm`) powered by `nod` from crates.io, with
//! case-insensitive FST lookup and runtime file overlays.

use std::path::Path;
use std::sync::{Arc, Mutex};

use nod::common::{Compression, Format, PartitionKind};
use nod::disc::fst::{Node, NodeKind};
use nod::read::{DiscOptions, DiscReader as NodDiscReader, OwnedFileReader, PartitionOptions, PartitionReader};

use crate::dvd::{DiscFileExtent, DiskId, DvdDisc, OverlayFst, OverlaySpec};
use crate::{DiscHeader, Error, Result};

/// Unified GameCube/Wii disc reader supporting raw `.iso`/`.gcm` and
/// compressed formats (`.ciso`, `.gcz`, `.rvz`, `.wia`, `.wbfs`) with
/// case-insensitive FST lookup and runtime file overlays.
pub type DiscReader = DvdDisc;

pub(crate) struct NodBackend {
    _disc: Mutex<NodDiscReader>,
    partition: Mutex<Box<dyn PartitionReader>>,
    is_wii: bool,
    format: Format,
    compression: Compression,
}

impl NodBackend {
    pub(crate) fn open_extent(&self, extent: DiscFileExtent) -> Result<OwnedFileReader> {
        let node = Node::new(NodeKind::File, 0, extent.offset, extent.length, self.is_wii);
        let cloned = self.partition.lock().unwrap_or_else(|e| e.into_inner()).clone();
        cloned.into_open_file(node).map_err(Error::Io)
    }
}

pub(crate) struct OpenedNod {
    pub(crate) backend: NodBackend,
    pub(crate) header: DiscHeader,
    pub(crate) disk_id: DiskId,
    pub(crate) raw_dol: Arc<[u8]>,
    pub(crate) fst: OverlayFst,
}

pub(crate) fn open_nod(path: &Path, preloader_threads: usize) -> Result<OpenedNod> {
    let disc_opts = DiscOptions {
        preloader_threads,
        ..Default::default()
    };
    let disc = NodDiscReader::new(path, &disc_opts).map_err(|e| Error::Nod(e.to_string()))?;
    let meta_info = disc.meta();
    let part_opts = PartitionOptions::default();
    let mut partition = disc
        .open_partition_kind(PartitionKind::Data, &part_opts)
        .map_err(|e| Error::Nod(e.to_string()))?;
    let is_wii = partition.is_wii();
    let part_meta = partition.meta().map_err(|e| Error::Nod(e.to_string()))?;
    let fst = OverlayFst::from_raw_fst_wii(part_meta.raw_fst.as_ref(), is_wii)?;

    let hdr = disc.header();
    let header = DiscHeader {
        game_id: String::from_utf8_lossy(&hdr.game_id).into_owned(),
        revision: hdr.disc_version,
        title: hdr.game_title_str().to_owned(),
    };
    let mut disk_id = DiskId::default();
    disk_id.game_name.copy_from_slice(&hdr.game_id[..4]);
    disk_id.company.copy_from_slice(&hdr.game_id[4..6]);
    disk_id.disk_number = hdr.disc_num;
    disk_id.game_version = hdr.disc_version;
    disk_id.streaming = hdr.audio_streaming;
    disk_id.streaming_buf_size = hdr.audio_stream_buf_size;

    let raw_dol = Arc::clone(&part_meta.raw_dol);
    let backend = NodBackend {
        _disc: Mutex::new(disc),
        partition: Mutex::new(partition),
        is_wii,
        format: meta_info.format,
        compression: meta_info.compression,
    };

    Ok(OpenedNod {
        backend,
        header,
        disk_id,
        raw_dol,
        fst,
    })
}

/// Read-only GameCube/Wii disc opened explicitly through `nod` (supports
/// `.ciso`, `.gcz`, `.rvz`, `.wia`, `.wbfs`, `.iso`, `.gcm`), exposing
/// container format metadata alongside case-insensitive FST and file overlays.
pub struct CompressedDisc {
    inner: DvdDisc,
    is_wii: bool,
    format: Format,
    compression: Compression,
}

impl CompressedDisc {
    /// Open any GameCube/Wii disc image supported by `nod` using 1 preloader thread.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_preloader_threads(path, 1)
    }

    /// Open a disc image via `nod` with a custom preloader thread count (`0` disables preloading).
    pub fn open_with_preloader_threads(path: impl AsRef<Path>, preloader_threads: usize) -> Result<Self> {
        let opened = open_nod(path.as_ref(), preloader_threads)?;
        let is_wii = opened.backend.is_wii;
        let format = opened.backend.format;
        let compression = opened.backend.compression;
        let inner = DvdDisc::from_opened_nod(opened);
        Ok(Self {
            inner,
            is_wii,
            format,
            compression,
        })
    }

    /// Return the disc boot header.
    pub fn header(&self) -> &DiscHeader {
        self.inner.header()
    }

    /// Return the 32-byte Dolphin [`DiskId`].
    pub fn disk_id(&self) -> DiskId {
        self.inner.disk_id()
    }

    /// Return the main executable (`main.dol`) bytes.
    pub fn dol_bytes(&self) -> &[u8] {
        self.inner.dol_bytes()
    }

    /// Whether the opened data partition is a Wii partition (`false` for GameCube).
    pub fn is_wii(&self) -> bool {
        self.is_wii
    }

    /// Human-readable disc container format (e.g. `"ISO"`, `"CISO"`, `"RVZ"`, `"GCZ"`).
    pub fn format_name(&self) -> &'static str {
        match self.format {
            Format::Iso => "ISO",
            Format::Ciso => "CISO",
            Format::Gcz => "GCZ",
            Format::Nfs => "NFS",
            Format::Rvz => "RVZ",
            Format::Wbfs => "WBFS",
            Format::Wia => "WIA",
            Format::Tgc => "TGC",
        }
    }

    /// Human-readable compression algorithm name (e.g. `"none"`, `"zstd"`, `"deflate"`).
    pub fn compression_name(&self) -> &'static str {
        match self.compression {
            Compression::None => "none",
            Compression::Bzip2(_) => "bzip2",
            Compression::Deflate(_) => "deflate",
            Compression::Lzma(_) => "lzma",
            Compression::Lzma2(_) => "lzma2",
            Compression::Zstandard(_) => "zstd",
        }
    }

    /// Replace the active overlay file table and rebuild the merged FST.
    pub fn apply_overlays(&self, overlays: &[OverlaySpec]) {
        self.inner.apply_overlays(overlays);
    }

    /// List every file path (`"/dir/name"`) in the active merged FST.
    pub fn list_files(&self) -> Vec<String> {
        self.inner.list_files()
    }

    /// Resolve a path (case-insensitive) to its Dolphin `EntryNum`.
    pub fn path_to_entrynum(&self, path: &str) -> Option<i32> {
        self.inner.path_to_entrynum(path)
    }

    /// Read a disc or overlay file synchronously into memory (thread-safe).
    pub fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        self.inner.read_file_sync(path)
    }

    /// Convert into the underlying unified [`DvdDisc`].
    pub fn into_dvd_disc(self) -> DvdDisc {
        self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dvd::test_support::build_synthetic_gcm;
    use std::fs;

    /// Wrap a raw GameCube ISO in a valid CISO container (block size = 0x8000).
    fn wrap_as_ciso(raw_iso: &[u8]) -> Vec<u8> {
        const BLOCK_SIZE: usize = 0x8000;
        let block_count = raw_iso.len().div_ceil(BLOCK_SIZE);
        let mut out = vec![0u8; 0x8000 + block_count * BLOCK_SIZE];
        out[0..4].copy_from_slice(b"CISO");
        out[4..8].copy_from_slice(&(BLOCK_SIZE as u32).to_le_bytes());
        for b in 0..block_count {
            out[8 + b] = 1;
            let src_start = b * BLOCK_SIZE;
            let src_end = (src_start + BLOCK_SIZE).min(raw_iso.len());
            let dst_start = 0x8000 + b * BLOCK_SIZE;
            out[dst_start..dst_start + (src_end - src_start)].copy_from_slice(&raw_iso[src_start..src_end]);
        }
        out
    }

    #[test]
    fn compressed_disc_reads_iso_and_ciso_with_overlays() {
        let dir = tempfile::tempdir().unwrap();
        let pl = b"nod-fox-data-payload";
        let bgm = b"nod-bgm-audio-payload";
        let raw_iso = build_synthetic_gcm(pl, bgm);

        // 1. Open raw ISO directly via nod
        let iso_path = dir.path().join("test.iso");
        fs::write(&iso_path, &raw_iso).unwrap();
        let disc = CompressedDisc::open(&iso_path).unwrap();
        assert_eq!(disc.format_name(), "ISO");
        assert_eq!(disc.compression_name(), "none");
        assert!(!disc.is_wii());
        assert_eq!(disc.header().game_id, "GALE01");
        assert_eq!(disc.header().revision, 2);
        assert_eq!(disc.dol_bytes().len(), 0x120);
        assert_eq!(disc.read_file("/plfxnr.dat").unwrap(), pl);
        assert_eq!(disc.read_file("/AUDIO/BGM.HPS").unwrap(), bgm);

        // 2. Open CISO via both CompressedDisc and unified DiscReader (DvdDisc)
        let ciso_path = dir.path().join("test.ciso");
        fs::write(&ciso_path, wrap_as_ciso(&raw_iso)).unwrap();

        let cdisc = CompressedDisc::open(&ciso_path).unwrap();
        assert_eq!(cdisc.format_name(), "CISO");
        assert_eq!(cdisc.read_file("/PlFxNr.dat").unwrap(), pl);
        assert_eq!(cdisc.read_file("/audio/bgm.hps").unwrap(), bgm);

        let reader = DiscReader::open(&ciso_path).unwrap();
        assert_eq!(reader.header().game_id, "GALE01");
        assert_eq!(reader.list_files(), vec!["/PlFxNr.dat", "/audio/bgm.hps"]);
        assert_eq!(reader.read_file_sync("/plfxnr.dat").unwrap(), pl);

        // 3. Apply runtime overlay on top of compressed CISO
        let mod_path = dir.path().join("mod.dat");
        fs::write(&mod_path, b"overlaid-on-ciso").unwrap();
        reader.apply_overlays(&[OverlaySpec {
            disc_path: "/PlFxNr.dat".into(),
            host_path: mod_path,
            size: 16,
        }]);
        assert_eq!(reader.read_file_sync("/PlFxNr.dat").unwrap(), b"overlaid-on-ciso");
        assert_eq!(reader.read_file_sync("/audio/bgm.hps").unwrap(), bgm);
    }
}
