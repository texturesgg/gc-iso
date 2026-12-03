//! Low-level big-endian binary helpers for GameCube disc headers and FSTs.

/// Read a big-endian `u32` from `data` at `offset`.
pub(crate) fn read_u32_be(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([data[offset], data[offset + 1], data[offset + 2], data[offset + 3]])
}

/// Read a big-endian 24-bit unsigned integer (3 bytes) from `data` at `offset`.
pub(crate) fn read_u24_be(data: &[u8], offset: usize) -> u32 {
    ((data[offset] as u32) << 16) | ((data[offset + 1] as u32) << 8) | (data[offset + 2] as u32)
}

/// Read a NUL-terminated string from `data` starting at `offset`.
pub(crate) fn read_cstring(data: &[u8], offset: usize) -> String {
    let mut end = offset;
    while end < data.len() && data[end] != 0 {
        end += 1;
    }
    String::from_utf8_lossy(&data[offset..end]).into_owned()
}
