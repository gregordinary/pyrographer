//! A file the host writes, landed whole or not at all.
//!
//! A dump, a backup, a console capture and a received file all land the same way.
//! The bytes go to `<file>.partial` beside the file, hashed as they pass. Once the
//! whole of it has arrived, it is forced to the disk and renamed over `<file>`. A
//! run that fails or is stopped leaves `<file>` as it was, and keeps what it read
//! under the `.partial` name.
//!
//! `<file>.partial` is created by the first byte and not before. A command that
//! waits for a board and is stopped while it waits leaves nothing behind for the
//! next run to refuse.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use pyrographer_core::codec::sha256::{self, Sha256};
use pyrographer_core::{Error, Result};

use crate::CliError;

/// One file on its way to `<path>`.
pub struct Landing {
    path: String,
    partial: String,
    /// The partial file, once a byte has been written to it.
    file: Option<BufWriter<File>>,
    hasher: Sha256,
}

impl Landing {
    /// A landing at `path` that has written nothing.
    pub fn at(path: &str) -> Self {
        Self {
            path: path.to_string(),
            partial: partial_of(path),
            file: None,
            hasher: Sha256::new(),
        }
    }

    /// A landing that goes on from `file`, which already holds bytes `hasher` has
    /// taken.
    pub fn continuing(path: &str, file: File, hasher: Sha256) -> Self {
        Self {
            file: Some(BufWriter::new(file)),
            hasher,
            ..Self::at(path)
        }
    }

    /// The partial file's name.
    pub fn partial(&self) -> &str {
        &self.partial
    }

    /// The partial file, where one was written, for the warning a failed run
    /// prints.
    pub fn kept(&self) -> Option<&str> {
        self.file.as_ref().map(|_| self.partial.as_str())
    }

    /// The SHA-256 of what has been written so far, for a file that has to agree with
    /// a checksum before it takes its name.
    pub fn digest(&self) -> [u8; sha256::DIGEST_LEN] {
        self.hasher.clone().finish()
    }

    /// Force the file to the disk, rename it over its own name, and return the
    /// SHA-256 of every byte in it.
    ///
    /// The bytes reach the disk before the name does. Renamed first, a power cut
    /// could leave `<file>` naming bytes that never landed. A backup is the copy a
    /// write is about to destroy the original of, so it has to be there.
    pub fn land(mut self) -> Result<[u8; sha256::DIGEST_LEN]> {
        // A file of no bytes is written by nothing, and lands all the same.
        self.create().map_err(|e| self.cannot("create", &e))?;
        let file = match self.file.take() {
            Some(buffered) => buffered
                .into_inner()
                .map_err(|e| self.cannot("write", e.error()))?,
            None => unreachable!("created above"),
        };
        file.sync_all().map_err(|e| self.cannot("write", &e))?;
        drop(file);
        std::fs::rename(&self.partial, &self.path).map_err(|e| {
            Error::Io(format!(
                "cannot rename {} to {}: {e}",
                self.partial, self.path
            ))
        })?;
        // The rename is a change to the directory, which has a cache of its own.
        // Windows has no handle to flush one through.
        #[cfg(unix)]
        if let Ok(directory) = File::open(parent_of(&self.path)) {
            let _ = directory.sync_all();
        }
        Ok(self.hasher.finish())
    }

    fn create(&mut self) -> io::Result<()> {
        if self.file.is_none() {
            self.file = Some(BufWriter::new(File::create(&self.partial)?));
        }
        Ok(())
    }

    fn cannot(&self, what: &str, error: &io::Error) -> Error {
        Error::Io(format!("cannot {what} {}: {error}", self.partial))
    }
}

impl Write for Landing {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.create().map_err(|e| {
            io::Error::new(e.kind(), format!("cannot create {}: {e}", self.partial))
        })?;
        let Some(file) = &mut self.file else {
            unreachable!("created above");
        };
        let written = file.write(buf)?;
        self.hasher.update(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.file {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

/// The name the bytes are kept under until the file is whole.
pub fn partial_of(path: &str) -> String {
    format!("{path}.partial")
}

/// Refuse a file that exists, or a partial one, unless `force`. And refuse a
/// directory that is not there.
///
/// It is asked before a device is opened. Opening one can mean powering a board on
/// and waiting for it, and a path that could never be written is known before that.
pub fn check(path: &str, force: bool) -> std::result::Result<(), CliError> {
    for existing in [path.to_string(), partial_of(path)] {
        if !force && Path::new(&existing).exists() {
            return Err(CliError::Usage(format!(
                "{existing} already exists. Pass --force to overwrite it"
            )));
        }
    }
    check_directory(path)
}

/// Refuse a path whose directory is not there.
pub fn check_directory(path: &str) -> std::result::Result<(), CliError> {
    let parent = parent_of(path);
    if parent.is_dir() {
        Ok(())
    } else {
        Err(CliError::Usage(format!(
            "there is no directory {} to write {path} into",
            parent.display()
        )))
    }
}

/// The directory a path is in, which is the current one for a bare name.
fn parent_of(path: &str) -> &Path {
    match Path::new(path).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> String {
        let dir = std::env::temp_dir().join(format!("pyrographer-landing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let path = dir.join(name).to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(partial_of(&path));
        path
    }

    /// Nothing is created until a byte is written, and the name is taken only once
    /// the file is whole.
    #[test]
    fn a_file_lands_under_its_own_name_only_once_whole() {
        let path = scratch("whole.img");
        let mut landing = Landing::at(&path);
        assert!(landing.kept().is_none());
        assert!(!Path::new(landing.partial()).exists(), "no byte, no file");

        landing.write_all(b"abc").expect("writes");
        landing.flush().expect("flushes");
        assert_eq!(landing.kept(), Some(landing.partial()));
        assert!(!Path::new(&path).exists(), "not whole yet");

        let digest = landing.land().expect("lands");
        assert_eq!(std::fs::read(&path).expect("the file"), b"abc");
        assert!(!Path::new(&partial_of(&path)).exists());
        assert_eq!(
            digest,
            sha256::sha256(b"abc"),
            "the digest is of the bytes that landed"
        );
    }

    /// A landing dropped partway leaves the name alone and keeps what it has.
    #[test]
    fn a_file_stopped_partway_leaves_the_old_one_alone() {
        let path = scratch("old.img");
        std::fs::write(&path, b"yesterday").expect("the old file");
        let mut landing = Landing::at(&path);
        landing.write_all(b"today").expect("writes");
        drop(landing);
        assert_eq!(std::fs::read(&path).expect("the old file"), b"yesterday");
        assert_eq!(std::fs::read(partial_of(&path)).expect("kept"), b"today");
        assert!(check(&path, false).is_err(), "and both are refused unasked");
        assert!(check(&path, true).is_ok());
    }

    /// A path into a directory that is not there is refused, and a bare name is in
    /// the current one.
    #[test]
    fn a_directory_that_is_not_there_is_refused_first() {
        let missing = scratch("no-such-dir/out.img").replace("no-such-dir", "gone-dir");
        assert!(check_directory(&missing).is_err());
        assert!(check_directory("out.img").is_ok());
    }
}
