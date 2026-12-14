//! The image seam: where a write's bytes come from, and where a dump's bytes go.
//!
//! It is the other end of every long verb. [`transport`](crate::transport) is the
//! seam facing the device, and this is the seam facing the image. Both are async
//! because the browser's APIs are.
//!
//! A file picked from a browser's chooser is a `Blob`. It yields its bytes through
//! a promise and offers no blocking read. An image seam built on
//! [`std::io::Read`] would leave the web flasher one way through
//! [`verbs::flash`](crate::verbs::flash): buffer the whole image in memory first.
//! That breaks the windowed design's invariant, that no verb holds the image in
//! memory. It also makes a whole-eMMC dump in a tab impossible, not merely slow.
//!
//! [`std::io::Read`] exists on `wasm32`. A core whose image seam used it would
//! therefore pass `cargo clippy --target wasm32-unknown-unknown`, and no browser
//! could use it. That gate proves core compiles for the browser, and cannot prove
//! it works there. This is the one seam where the two differ.
//!
//! # The two implementations
//!
//! Natively, an image is a file. [`SyncReader`] and [`SyncWriter`] wrap anything
//! that implements [`std::io::Read`] or [`std::io::Write`], so the CLI and the
//! native GUI each hand over a `File`. In the browser, the traits are implemented
//! over a `Blob`, sliced a window at a time. A verb sees neither implementation.

use std::future::Future;
use std::io::{Read, Write};
use std::pin::Pin;

use crate::{Error, Result};

/// A boxed future, returned by the image seam's methods.
///
/// A verb takes its image as a `&mut dyn`, so one verb serves a file, a buffer and
/// a `Blob`. A trait with an `async fn` is not `dyn`-compatible, so this seam
/// returns a boxed future instead, with no `async-trait` dependency.
/// [`Transport`](crate::transport::Transport) needs no box. The cost is one
/// allocation per window, and a window is megabytes.
///
/// There is no `Send` bound. A native job drives the verb to completion on one
/// thread, and the browser is single-threaded by construction. Nothing here
/// crosses a thread mid-await.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Where a write's bytes come from.
///
/// Implemented over a file natively and a `Blob` in the browser. A verb sees
/// neither.
pub trait ImageReader {
    /// Fill `buf` entirely, or fail.
    ///
    /// A short read is a failure, not a finding. A plan is made against an image
    /// of a stated length, and a source that runs out contradicts the plan the
    /// write was confirmed against. The failure is [`Error::Io`], because the image
    /// is at fault and the device did nothing.
    fn read_exact<'a>(&'a mut self, buf: &'a mut [u8]) -> BoxFuture<'a, Result<()>>;
}

/// Where a dump's bytes go.
pub trait ImageWriter {
    /// Write the whole of `buf`, or fail.
    fn write_all<'a>(&'a mut self, buf: &'a [u8]) -> BoxFuture<'a, Result<()>>;

    /// Commit everything written so far.
    ///
    /// The method has no default, so every implementation must commit its own
    /// buffered bytes. A default would silently skip the sink that most needs it.
    /// A browser's writable stream holds bytes until it is told to commit them. A
    /// dump that returned before they landed would report a file that is not
    /// there. A buffered file behaves the same way.
    fn flush(&mut self) -> BoxFuture<'_, Result<()>>;
}

/// An image read at any offset, in any order.
///
/// [`ImageReader`] reads forward once, on purpose. A write streams its image and
/// never holds it, and a source that can only go forward is the widest there is.
/// Two readers need more. Recovery's sideload asks for the package's blocks by
/// number, once to verify the package and again to install it. Splitting a sparse
/// image reads its chunk headers before the first download's length is known.
/// Both read through this seam instead.
///
/// Natively it is a file, read with std's positioned reads. In a browser it is a
/// `Blob`, sliced at the offset asked for.
pub trait ReadAt {
    /// The image's length in bytes.
    fn size(&self) -> u64;

    /// Fill `buf` with the bytes at `offset`, or fail.
    ///
    /// A read that runs past the end is [`Error::Io`], as a short forward read is.
    /// The caller asks only for ranges inside [`size`](Self::size).
    fn read_at<'a>(&'a mut self, offset: u64, buf: &'a mut [u8]) -> BoxFuture<'a, Result<()>>;
}

/// The error a read past the end of an image gives.
fn past_end(offset: u64, len: usize, size: u64) -> Error {
    Error::Io(format!(
        "a read of {len} bytes at byte {offset} runs past the end of a {size}-byte image"
    ))
}

/// Bytes in memory are an image read at any offset.
impl ReadAt for Vec<u8> {
    fn size(&self) -> u64 {
        self.len() as u64
    }

    fn read_at<'a>(&'a mut self, offset: u64, buf: &'a mut [u8]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let size = self.len() as u64;
            let start = usize::try_from(offset).map_err(|_| past_end(offset, buf.len(), size))?;
            let source = start
                .checked_add(buf.len())
                .and_then(|end| self.get(start..end))
                .ok_or_else(|| past_end(offset, buf.len(), size))?;
            buf.copy_from_slice(source);
            Ok(())
        })
    }
}

/// A file read at any offset, with std's positioned reads. Native only.
///
/// Its [`size`](ReadAt::size) is the file's length when it is asked, not when the
/// file was opened. A caller that planned against one length asks again when it
/// acts. A file that grew or shrank in between answers with its new length.
#[cfg(not(target_arch = "wasm32"))]
pub struct FileAt {
    file: std::fs::File,
    /// The length at the open, answered when the file cannot be asked again.
    size: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl FileAt {
    /// Read `file` at any offset.
    pub fn new(file: std::fs::File) -> Result<Self> {
        let size = file
            .metadata()
            .map_err(|e| Error::Io(format!("cannot read the image's length: {e}")))?
            .len();
        Ok(Self { file, size })
    }

    /// Open the file at `path` to read at any offset.
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let path = path.as_ref();
        let file = std::fs::File::open(path)
            .map_err(|e| Error::Io(format!("cannot open {}: {e}", path.display())))?;
        Self::new(file)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl ReadAt for FileAt {
    fn size(&self) -> u64 {
        self.file
            .metadata()
            .map(|metadata| metadata.len())
            .unwrap_or(self.size)
    }

    fn read_at<'a>(&'a mut self, offset: u64, buf: &'a mut [u8]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let size = self.size();
            if offset
                .checked_add(buf.len() as u64)
                .is_none_or(|end| end > size)
            {
                return Err(past_end(offset, buf.len(), size));
            }
            read_exact_at(&self.file, buf, offset).map_err(|e| Error::Io(e.to_string()))
        })
    }
}

/// Fill `buf` from `offset` in `file`, with the platform's positioned read.
#[cfg(unix)]
fn read_exact_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

/// Fill `buf` from `offset` in `file`, with the platform's positioned read.
///
/// Windows has no positioned read that fills the buffer, so this loops until it
/// has.
#[cfg(windows)]
fn read_exact_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        match file.seek_read(&mut buf[done..], offset + done as u64)? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => done += n,
        }
    }
    Ok(())
}

/// An [`ImageReader`] over anything that reads synchronously: a `File`, a
/// `Cursor`, a slice.
///
/// The native implementation of the seam. A read blocks the thread that drives it.
/// A file read blocks anyway, and the native USB transport blocks by design, as
/// `transport/usb.rs` explains. Under `pollster`, on a job's own thread, the
/// block costs nothing.
pub struct SyncReader<R: Read> {
    inner: R,
}

impl<R: Read> SyncReader<R> {
    /// Present `reader` to a verb as an image.
    pub fn new(inner: R) -> Self {
        Self { inner }
    }

    /// The reader back.
    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: Read> ImageReader for SyncReader<R> {
    fn read_exact<'a>(&'a mut self, buf: &'a mut [u8]) -> BoxFuture<'a, Result<()>> {
        // The cause, and only the cause. The verb calling this knows the byte it
        // was at and how many it was promised, and it says so; saying it here
        // too would say it twice.
        Box::pin(async move {
            self.inner
                .read_exact(buf)
                .map_err(|e| Error::Io(e.to_string()))
        })
    }
}

/// An [`ImageWriter`] over anything that writes synchronously: a `File`, a
/// `Vec<u8>`.
pub struct SyncWriter<W: Write> {
    inner: W,
}

impl<W: Write> SyncWriter<W> {
    /// Present `writer` to a verb as a place to put an image.
    pub fn new(inner: W) -> Self {
        Self { inner }
    }

    /// The writer back.
    ///
    /// A dump flushes before it returns, so what comes back here holds every byte
    /// the verb wrote.
    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write> ImageWriter for SyncWriter<W> {
    fn write_all<'a>(&'a mut self, buf: &'a [u8]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.inner
                .write_all(buf)
                .map_err(|e| Error::Io(e.to_string()))
        })
    }

    fn flush(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { self.inner.flush().map_err(|e| Error::Io(e.to_string())) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A verb sees only the adapter, so this test uses it as a verb does. It fills
    /// one window, and then another.
    #[test]
    fn a_sync_reader_hands_a_verb_its_windows() {
        let image: Vec<u8> = (0..=255).collect();
        let mut reader = SyncReader::new(image.as_slice());

        let mut window = [0u8; 128];
        pollster::block_on(reader.read_exact(&mut window)).expect("the image has 256 bytes");
        assert_eq!(window[0], 0);
        assert_eq!(window[127], 127);

        pollster::block_on(reader.read_exact(&mut window)).expect("and 128 more");
        assert_eq!(window[0], 128);
        assert_eq!(window[127], 255);
    }

    /// An image that runs out mid-window contradicts the plan the write was
    /// confirmed against. The read fails rather than filling the rest of the window
    /// with whatever the buffer held.
    #[test]
    fn a_sync_reader_that_runs_out_fails_rather_than_filling_the_rest() {
        let image = vec![0xaa; 100];
        let mut reader = SyncReader::new(image.as_slice());

        let mut window = [0u8; 512];
        let error = pollster::block_on(reader.read_exact(&mut window))
            .expect_err("the image is 100 bytes and the window is 512");
        assert!(matches!(error, Error::Io(_)), "{error:?}");
    }

    /// A dump's bytes are not written until they are flushed, and a verb flushes.
    /// A browser's writable stream buffers the way the `BufWriter` here does. That
    /// is why `flush` is required on the trait and has no default.
    #[test]
    fn a_sync_writer_takes_a_verbs_windows_and_flushes_them() {
        let mut sink = SyncWriter::new(std::io::BufWriter::new(Vec::new()));

        pollster::block_on(sink.write_all(&[1, 2, 3])).expect("the sink takes them");
        pollster::block_on(sink.flush()).expect("and commits them");

        let buffered = sink.into_inner();
        assert_eq!(buffered.buffer(), b"", "the flush emptied the buffer");
        assert_eq!(buffered.into_inner().expect("nothing is left"), [1, 2, 3]);
    }

    /// Bytes are read at any offset, in any order, and a read past the end fails.
    #[test]
    fn bytes_in_memory_read_at_any_offset() {
        let mut image: Vec<u8> = (0..=255).collect();
        assert_eq!(image.size(), 256);
        let mut buf = [0u8; 4];
        pollster::block_on(image.read_at(200, &mut buf)).unwrap();
        assert_eq!(buf, [200, 201, 202, 203]);
        pollster::block_on(image.read_at(0, &mut buf)).unwrap();
        assert_eq!(buf, [0, 1, 2, 3]);
        let past = pollster::block_on(image.read_at(254, &mut buf));
        assert!(matches!(past, Err(Error::Io(_))), "{past:?}");
    }

    /// A file is read at any offset, in any order, and a read past the end fails
    /// before the file is asked.
    #[test]
    fn a_file_reads_at_any_offset() {
        let path =
            std::env::temp_dir().join(format!("pyrographer-read-at-{}.bin", std::process::id()));
        std::fs::write(&path, (0..=255).collect::<Vec<u8>>()).unwrap();
        let mut file = FileAt::open(&path).unwrap();
        assert_eq!(file.size(), 256);
        let mut buf = [0u8; 3];
        pollster::block_on(file.read_at(250, &mut buf)).unwrap();
        assert_eq!(buf, [250, 251, 252]);
        pollster::block_on(file.read_at(1, &mut buf)).unwrap();
        assert_eq!(buf, [1, 2, 3]);
        assert!(pollster::block_on(file.read_at(255, &mut buf)).is_err());
        drop(file);
        let _ = std::fs::remove_file(&path);
    }

    /// A file's length is asked when it is wanted, so a caller that planned against
    /// one length and acts later sees a file that grew since.
    #[test]
    fn a_files_length_is_the_length_now() {
        let path =
            std::env::temp_dir().join(format!("pyrographer-grows-{}.bin", std::process::id()));
        std::fs::write(&path, [0u8; 100]).unwrap();
        let file = FileAt::open(&path).unwrap();
        assert_eq!(file.size(), 100);
        std::fs::write(&path, [0u8; 300]).unwrap();
        assert_eq!(file.size(), 300, "the file as it stands");
        drop(file);
        let _ = std::fs::remove_file(&path);
    }
}
