//! Aligned reads from the shared OBMM device.
use anyhow::{bail, Context, Result};
use std::os::unix::fs::FileExt;

/// The stable volume is rounded to 4 KiB. O_DIRECT needs aligned file
/// offsets, lengths and user addresses even when the OverlayBD read does not.
pub fn read_direct_range(file: &std::fs::File, offset: u64, dst: &mut [u8]) -> Result<()> {
    const ALIGN: usize = 4096;
    let prefix = (offset % ALIGN as u64) as usize;
    let span = prefix
        .checked_add(dst.len())
        .context("direct read overflow")?;
    let size = span
        .checked_next_multiple_of(ALIGN)
        .context("direct read overflow")?;
    let mut scratch = vec![0u8; size.checked_add(ALIGN - 1).context("buffer overflow")?];
    let first = scratch.as_ptr().align_offset(ALIGN);
    let buffer = &mut scratch[first..first + size];
    let base = offset - prefix as u64;
    loop {
        match file.read_at(buffer, base) {
            Ok(n) if n == size => break,
            Ok(_) => bail!("short direct read from stable volume"),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("read stable volume with O_DIRECT"),
        }
    }
    dst.copy_from_slice(&buffer[prefix..span]);
    Ok(())
}
