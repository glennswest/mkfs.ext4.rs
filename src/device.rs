//! The device seam.
//!
//! Everything this crate writes goes through [`BlockDevice`]. The trait takes
//! `&self` rather than `&mut self` for reads *and* writes, which is the whole
//! reason a format can fan out: block groups are disjoint byte ranges, so
//! writing them concurrently needs no exclusion, only positional I/O.
//!
//! A consumer with its own storage — stormblock's thin volumes, an in-memory
//! image, a network-backed device — implements this trait and never materialises
//! a file or a `/dev` node.

#[cfg(not(feature = "std"))]
use alloc::{vec::Vec};

use std::io;
use std::path::Path;
use std::sync::Mutex;

use crate::error::{Error, Result};

/// A device this crate can lay a filesystem onto.
///
/// Implementations must be safe to call concurrently from many tasks. Writes to
/// disjoint ranges must not interfere; the formatter relies on it.
#[async_trait::async_trait]
pub trait BlockDevice: Send + Sync {
    /// Total addressable size in bytes.
    fn size(&self) -> u64;

    /// The device's logical sector size — the smallest I/O it will accept.
    ///
    /// This is not cosmetic. A filesystem whose block size is smaller than the
    /// device's sector cannot be written to a block at a time, and an
    /// implementation that tries is entitled to refuse. `mke2fs` raises its
    /// default block size to the sector size for exactly this reason, so a
    /// 256 MiB filesystem gets 1 KiB blocks on a 512-byte-sector device and
    /// 4 KiB blocks on a 4 KiB-sector one.
    ///
    /// Defaults to 512. A device that knows better — a network-backed volume
    /// exporting 4 KiB sectors, say — should say so.
    fn logical_sector_size(&self) -> u32 {
        512
    }

    /// Read exactly `buf.len()` bytes starting at `offset`.
    ///
    /// Every read this crate issues is whole filesystem blocks at a block
    /// boundary, and a block is never smaller than a sector — so an
    /// implementation may refuse anything that is not whole sectors, as a
    /// device enforcing its logical block does (#5, fio.ext4.rs#4). The
    /// exception is the first read of [`crate::fs::Filesystem::open`], made
    /// before the block size is known: it is whole *sectors* instead.
    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;

    /// Write all of `buf` starting at `offset`.
    ///
    /// The same promise as [`read_at`](Self::read_at): whole blocks at block
    /// boundaries, so whole sectors.
    async fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()>;

    /// Flush any buffered writes to stable storage.
    async fn flush(&self) -> Result<()>;

    /// Read as [`read_at`](Self::read_at) does, but from the medium itself,
    /// past any cache between this handle and it: what another host wrote
    /// since this one last looked. Multiple mount protection reads its block
    /// this way, as `ext2fs_mmp_read` opens the device `O_DIRECT` "to avoid
    /// caching of the MMP block by the io_manager or the VM": a cached read
    /// would show this host its own claim and hide the other's.
    ///
    /// The default is `read_at`, right for a device with no cache of its own.
    /// A device that caches must override it.
    async fn read_uncached(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.read_at(offset, buf).await
    }

    /// Write `len` zero bytes at `offset`.
    ///
    /// The default implementation writes zeroes in chunks. Devices with a
    /// discard or write-zeroes primitive should override it — a format zeroes a
    /// great deal, and on a thin volume the difference is allocation, not just
    /// speed.
    async fn write_zeroes(&self, offset: u64, len: u64) -> Result<()> {
        const CHUNK: u64 = 1 << 20;
        // In u64 until bounded: `len as usize` truncates on 32-bit targets.
        let zeroes = vec![0u8; CHUNK.min(len).max(1) as usize];
        let mut written = 0u64;
        while written < len {
            let n = (len - written).min(zeroes.len() as u64) as usize;
            self.write_at(offset + written, &zeroes[..n]).await?;
            written += n as u64;
        }
        Ok(())
    }
}

/// Bounds-check a request against a device size.
pub(crate) fn check_bounds(offset: u64, len: u64, size: u64) -> Result<()> {
    match offset.checked_add(len) {
        Some(end) if end <= size => Ok(()),
        _ => Err(Error::OutOfBounds { offset, len, size }),
    }
}

/// A device backed by a file or a raw block device.
///
/// Uses positional I/O so concurrent writes to disjoint ranges do not contend
/// on a file cursor.
pub struct FileDevice {
    file: std::fs::File,
    /// A second, `O_DIRECT` read-only handle on a Linux block device, for
    /// [`BlockDevice::read_uncached`]. A regular file has none, as
    /// `ext2fs_mmp_read` uses `O_DIRECT` only on a device.
    direct: Option<std::fs::File>,
    size: u64,
    sector_size: u32,
}

impl FileDevice {
    /// Open an existing file or block device for formatting.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_mode(path.as_ref(), true).await
    }

    /// Open an existing file or block device for reading only, as `e2fsck
    /// -n` and `mke2fs -n` do: a read-only image, a read-only block device or
    /// a snapshot opens, and every write fails with the system's error
    /// (`EBADF`) rather than reaching the device.
    pub async fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_mode(path.as_ref(), false).await
    }

    async fn open_mode(path: &Path, write: bool) -> Result<Self> {
        let path = path.to_path_buf();
        let (file, direct) = tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new().read(true).write(write).open(&path)?;
            Ok::<_, io::Error>((file, open_direct(&path)))
        })
        .await
        .map_err(|e| Error::io(0, io::Error::other(e)))?
        .map_err(|e| Error::io(0, e))?;

        let size = device_size(&file)?;
        let sector_size = detect_sector_size(&file);
        Ok(Self {
            file,
            direct,
            size,
            sector_size,
        })
    }

    /// Open for a CLI operation that may write a Linux block device.
    ///
    /// `O_EXCL` makes the kernel refuse a block device that is mounted or
    /// otherwise claimed. The open file holds that claim until the operation
    /// ends; checking `/proc/mounts` first would leave a race before writing.
    /// Regular image files still open normally with this flag.
    #[cfg(target_os = "linux")]
    pub async fn open_exclusive(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = tokio::task::spawn_blocking(move || {
            use rustix::fs::{Mode, OFlags};

            let file = rustix::fs::open(&path, OFlags::RDWR | OFlags::EXCL, Mode::empty())
                .map(std::fs::File::from)
                .map_err(|e| {
                    if e == rustix::io::Errno::BUSY {
                        io::Error::other("block device is mounted or in use (exclusive open refused)")
                    } else {
                        io::Error::from_raw_os_error(e.raw_os_error())
                    }
                })?;
            // Not exclusive: this process already holds the claim.
            Ok::<_, io::Error>((file, open_direct(&path)))
        })
        .await
        .map_err(|e| Error::io(0, io::Error::other(e)))?
        .map_err(|e| Error::io(0, e))?;
        let (file, direct) = file;

        let size = device_size(&file)?;
        let sector_size = detect_sector_size(&file);
        Ok(Self {
            file,
            direct,
            size,
            sector_size,
        })
    }

    /// Create (or truncate) a file of exactly `size` bytes to format into.
    pub async fn create(path: impl AsRef<Path>, size: u64) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(path)?;
            file.set_len(size)?;
            Ok::<_, io::Error>(file)
        })
        .await
        .map_err(|e| Error::io(0, io::Error::other(e)))?
        .map_err(|e| Error::io(0, e))?;

        Ok(Self {
            file,
            direct: None,
            size,
            sector_size: 512,
        })
    }

    /// Declare the device's logical sector size.
    ///
    /// A plain file has no sectors of its own, so a caller building an image
    /// for a device with 4 KiB sectors has to say so — otherwise the
    /// filesystem is laid out for the file, not for where it is going.
    pub fn with_sector_size(mut self, sector_size: u32) -> Self {
        self.sector_size = sector_size;
        self
    }
}

/// An `O_DIRECT` read-only handle on `path` if it is a Linux block device
/// (`ext2fs_mmp_read`); `None` for anything else, or if the open fails, in
/// which case uncached reads fall back to the ordinary handle.
fn open_direct(path: &Path) -> Option<std::fs::File> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::FileTypeExt;
        if !std::fs::metadata(path).ok()?.file_type().is_block_device() {
            return None;
        }
        use rustix::fs::{Mode, OFlags};
        rustix::fs::open(path, OFlags::RDONLY | OFlags::DIRECT, Mode::empty())
            .ok()
            .map(std::fs::File::from)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        None
    }
}

/// The device's logical sector size, asked of the kernel.
///
/// A filesystem's block size can never be smaller than this, so guessing is not
/// good enough: on a 4 KiB-sector device, assuming 512 produces a 1 KiB-block
/// filesystem that cannot be written a block at a time. `mke2fs` queries the
/// device and so does this.
///
/// A regular file has no sectors of its own and reports 512, which is what
/// `mke2fs` falls back to as well.
fn detect_sector_size(file: &std::fs::File) -> u32 {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::FileTypeExt;
        if file
            .metadata()
            .map(|m| m.file_type().is_block_device())
            .unwrap_or(false)
        {
            if let Ok(size) = rustix::fs::ioctl_blksszget(file) {
                if size > 0 {
                    return size;
                }
            }
        }
    }
    let _ = file;
    512
}

/// Size of a file, or of the block device it refers to.
fn device_size(file: &std::fs::File) -> Result<u64> {
    let meta = file.metadata().map_err(|e| Error::io(0, e))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if meta.file_type().is_block_device() {
            // A block device reports zero length in metadata; seek to the end
            // to learn its real size.
            use std::io::{Seek, SeekFrom};
            let mut f = file.try_clone().map_err(|e| Error::io(0, e))?;
            let size = f.seek(SeekFrom::End(0)).map_err(|e| Error::io(0, e))?;
            f.seek(SeekFrom::Start(0)).map_err(|e| Error::io(0, e))?;
            return Ok(size);
        }
    }

    Ok(meta.len())
}

#[async_trait::async_trait]
impl BlockDevice for FileDevice {
    fn size(&self) -> u64 {
        self.size
    }

    fn logical_sector_size(&self) -> u32 {
        self.sector_size
    }

    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_bounds(offset, buf.len() as u64, self.size)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file
                .read_exact_at(buf, offset)
                .map_err(|e| Error::io(offset, e))
        }
        #[cfg(not(unix))]
        {
            use std::os::windows::fs::FileExt;
            let mut done = 0;
            while done < buf.len() {
                let n = self
                    .file
                    .seek_read(&mut buf[done..], offset + done as u64)
                    .map_err(|e| Error::io(offset, e))?;
                if n == 0 {
                    return Err(Error::io(
                        offset,
                        io::Error::from(io::ErrorKind::UnexpectedEof),
                    ));
                }
                done += n;
            }
            Ok(())
        }
    }

    async fn read_uncached(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_bounds(offset, buf.len() as u64, self.size)?;
        #[cfg(unix)]
        {
        if let Some(direct) = &self.direct {
            use std::os::unix::fs::FileExt;
            // O_DIRECT wants the buffer aligned to the logical block: read
            // into an aligned window of a larger one (no unsafe needed).
            let align = (self.sector_size as usize).max(4096);
            let mut raw = vec![0u8; buf.len() + align];
            let at = raw.as_ptr().align_offset(align);
            let window = &mut raw[at..at + buf.len()];
            direct
                .read_exact_at(window, offset)
                .map_err(|e| Error::io(offset, e))?;
            buf.copy_from_slice(window);
            return Ok(());
        }
        }
        self.read_at(offset, buf).await
    }

    async fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        check_bounds(offset, buf.len() as u64, self.size)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file
                .write_all_at(buf, offset)
                .map_err(|e| Error::io(offset, e))
        }
        #[cfg(not(unix))]
        {
            use std::os::windows::fs::FileExt;
            let mut done = 0;
            while done < buf.len() {
                let n = self
                    .file
                    .seek_write(&buf[done..], offset + done as u64)
                    .map_err(|e| Error::io(offset, e))?;
                done += n;
            }
            Ok(())
        }
    }

    async fn flush(&self) -> Result<()> {
        self.file.sync_data().map_err(|e| Error::io(0, e))
    }
}

/// A device held entirely in memory.
///
/// For tests, and for building an image to ship elsewhere without touching a
/// filesystem.
pub struct MemDevice {
    data: Mutex<Vec<u8>>,
    size: u64,
    sector_size: u32,
    strict: bool,
}

impl MemDevice {
    /// A zeroed device of `size` bytes.
    pub fn new(size: u64) -> Self {
        Self {
            data: Mutex::new(vec![0u8; size as usize]),
            size,
            sector_size: 512,
            strict: false,
        }
    }

    /// A device that reports the given logical sector size.
    pub fn with_sector_size(size: u64, sector_size: u32) -> Self {
        Self {
            sector_size,
            ..Self::new(size)
        }
    }

    /// A device that reports the given logical sector size and refuses any
    /// read or write that is not whole sectors at a sector boundary.
    ///
    /// This is a real device's behaviour, not a test's caprice: a loop device
    /// hides it with a kernel read-modify-write, a volume that enforces its
    /// logical block answers `EINVAL`. Formatting and checking on one of these
    /// is the test that the formatter and `Filesystem` keep to whole blocks.
    pub fn strict(size: u64, sector_size: u32) -> Self {
        Self {
            strict: true,
            ..Self::with_sector_size(size, sector_size)
        }
    }

    /// Refuse sub-sector or misaligned I/O when this device is strict.
    fn check_aligned(&self, offset: u64, len: usize) -> Result<()> {
        let sector = u64::from(self.sector_size);
        if self.strict && (offset % sector != 0 || len as u64 % sector != 0) {
            return Err(Error::io(
                offset,
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{len} bytes at offset {offset} is not whole {sector}-byte sectors"),
                ),
            ));
        }
        Ok(())
    }

    /// Take a copy of the whole image.
    pub fn to_vec(&self) -> Vec<u8> {
        self.data.lock().expect("mem device poisoned").clone()
    }
}

#[async_trait::async_trait]
impl BlockDevice for MemDevice {
    fn size(&self) -> u64 {
        self.size
    }

    fn logical_sector_size(&self) -> u32 {
        self.sector_size
    }

    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_bounds(offset, buf.len() as u64, self.size)?;
        self.check_aligned(offset, buf.len())?;
        let data = self.data.lock().expect("mem device poisoned");
        let start = offset as usize;
        buf.copy_from_slice(&data[start..start + buf.len()]);
        Ok(())
    }

    async fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        check_bounds(offset, buf.len() as u64, self.size)?;
        self.check_aligned(offset, buf.len())?;
        let mut data = self.data.lock().expect("mem device poisoned");
        let start = offset as usize;
        data[start..start + buf.len()].copy_from_slice(buf);
        Ok(())
    }

    async fn flush(&self) -> Result<()> {
        Ok(())
    }
}

/// The first `size` bytes of another device, as a device of its own.
///
/// What `mke2fs DEVICE BLOCKS` formats: a filesystem smaller than the device
/// it lies on. The formatter plans from [`BlockDevice::size`], so handing it
/// this view is what keeps every block it writes inside the range asked for;
/// a read or write past `size` is [`Error::OutOfBounds`] even where the
/// device beneath would accept it (#46).
pub struct Prefix<D> {
    inner: D,
    size: u64,
}

impl<D: BlockDevice> Prefix<D> {
    /// The first `size` bytes of `inner`. Refused when `inner` is smaller.
    pub fn new(inner: D, size: u64) -> Result<Self> {
        if size > inner.size() {
            return Err(Error::invalid(format!(
                "{size} bytes asked for, but the device holds {}",
                inner.size()
            )));
        }
        Ok(Self { inner, size })
    }

    /// The device beneath.
    pub fn into_inner(self) -> D {
        self.inner
    }
}

#[async_trait::async_trait]
impl<D: BlockDevice> BlockDevice for Prefix<D> {
    fn size(&self) -> u64 {
        self.size
    }

    fn logical_sector_size(&self) -> u32 {
        self.inner.logical_sector_size()
    }

    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_bounds(offset, buf.len() as u64, self.size)?;
        self.inner.read_at(offset, buf).await
    }

    async fn read_uncached(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_bounds(offset, buf.len() as u64, self.size)?;
        self.inner.read_uncached(offset, buf).await
    }

    async fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        check_bounds(offset, buf.len() as u64, self.size)?;
        self.inner.write_at(offset, buf).await
    }

    async fn flush(&self) -> Result<()> {
        self.inner.flush().await
    }

    async fn write_zeroes(&self, offset: u64, len: u64) -> Result<()> {
        check_bounds(offset, len, self.size)?;
        self.inner.write_zeroes(offset, len).await
    }
}

/// Blanket implementation so `&D` is itself a device.
///
/// Lets a caller check or format a device it only borrowed, and run several
/// operations over one device in sequence without giving up ownership.
#[async_trait::async_trait]
impl<D: BlockDevice + ?Sized> BlockDevice for &D {
    fn size(&self) -> u64 {
        (**self).size()
    }

    fn logical_sector_size(&self) -> u32 {
        (**self).logical_sector_size()
    }

    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        (**self).read_at(offset, buf).await
    }

    async fn read_uncached(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        (**self).read_uncached(offset, buf).await
    }

    async fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        (**self).write_at(offset, buf).await
    }

    async fn flush(&self) -> Result<()> {
        (**self).flush().await
    }

    async fn write_zeroes(&self, offset: u64, len: u64) -> Result<()> {
        (**self).write_zeroes(offset, len).await
    }
}

/// Blanket implementation so `Arc<D>` is itself a device — the formatter hands
/// clones to each concurrent task.
#[async_trait::async_trait]
impl<D: BlockDevice + ?Sized> BlockDevice for std::sync::Arc<D> {
    fn size(&self) -> u64 {
        (**self).size()
    }

    fn logical_sector_size(&self) -> u32 {
        (**self).logical_sector_size()
    }

    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        (**self).read_at(offset, buf).await
    }

    async fn read_uncached(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        (**self).read_uncached(offset, buf).await
    }

    async fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        (**self).write_at(offset, buf).await
    }

    async fn flush(&self) -> Result<()> {
        (**self).flush().await
    }

    async fn write_zeroes(&self, offset: u64, len: u64) -> Result<()> {
        (**self).write_zeroes(offset, len).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mem_device_round_trips() {
        let dev = MemDevice::new(4096);
        dev.write_at(100, b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        dev.read_at(100, &mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
    }

    #[tokio::test]
    async fn a_prefix_formats_only_its_own_bytes() {
        // #46 (9bfee0c81803): a filesystem asked to be smaller than its device
        // is planned from the view's size and writes nothing past it.
        const MIB: u64 = 1024 * 1024;
        let dev = MemDevice::new(32 * MIB);
        dev.write_at(0, &vec![0xa5u8; (32 * MIB) as usize]).await.unwrap();
        let view = Prefix::new(&dev, 16 * MIB).unwrap();
        let params = crate::params::Params::new(crate::params::Profile::Ext4);
        let report = crate::format::format(&view, &params).await.unwrap();
        assert_eq!(report.blocks_count * u64::from(report.block_size), 16 * MIB);
        let image = dev.to_vec();
        assert!(image[(16 * MIB) as usize..].iter().all(|&b| b == 0xa5));

        // The view's edge is the device's edge, for every kind of I/O.
        assert!(matches!(
            view.write_at(16 * MIB - 512, &[0u8; 1024]).await,
            Err(Error::OutOfBounds { .. })
        ));
        assert!(matches!(
            view.read_at(16 * MIB, &mut [0u8; 512]).await,
            Err(Error::OutOfBounds { .. })
        ));
        assert!(matches!(
            view.write_zeroes(16 * MIB - 512, 1024).await,
            Err(Error::OutOfBounds { .. })
        ));
        assert!(dev.to_vec()[(16 * MIB) as usize..].iter().all(|&b| b == 0xa5));

        // A view larger than its device is refused outright.
        assert!(Prefix::new(&dev, 32 * MIB + 1).is_err());
        assert_eq!(Prefix::new(&dev, 32 * MIB).unwrap().size(), 32 * MIB);
    }

    #[tokio::test]
    async fn out_of_bounds_is_refused() {
        let dev = MemDevice::new(512);
        let err = dev.write_at(500, &[0u8; 32]).await.unwrap_err();
        assert!(matches!(err, Error::OutOfBounds { .. }));
    }

    #[tokio::test]
    async fn a_strict_device_refuses_what_a_real_one_refuses() {
        let dev = MemDevice::strict(16384, 4096);
        // Whole sectors at a sector boundary: fine.
        dev.write_at(4096, &[1u8; 8192]).await.unwrap();
        let mut back = [0u8; 4096];
        dev.read_at(8192, &mut back).await.unwrap();
        assert_eq!(back, [1u8; 4096]);
        // The 1024-byte superblock at byte 1024, and a lone inode: refused.
        assert!(dev.write_at(1024, &[0u8; 1024]).await.is_err());
        assert!(dev.read_at(1024, &mut [0u8; 1024]).await.is_err());
        assert!(dev.write_at(4096, &[0u8; 256]).await.is_err());
        // And the permissive device accepts them, as a loop device would.
        let loose = MemDevice::with_sector_size(16384, 4096);
        loose.write_at(1024, &[0u8; 1024]).await.unwrap();
    }

    #[tokio::test]
    async fn write_zeroes_clears_a_range() {
        let dev = MemDevice::new(4096);
        dev.write_at(0, &[0xffu8; 4096]).await.unwrap();
        dev.write_zeroes(1024, 2048).await.unwrap();
        let image = dev.to_vec();
        assert!(image[..1024].iter().all(|&b| b == 0xff));
        assert!(image[1024..3072].iter().all(|&b| b == 0));
        assert!(image[3072..].iter().all(|&b| b == 0xff));
    }
}
