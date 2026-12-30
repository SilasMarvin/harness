//! The journal's file, read and written at explicit offsets through the one handle that holds its
//! lock. Nothing here goes by path again, so a changed working directory, a renamed file or a
//! replaced link cannot redirect a read or a write.

use std::fs::File;
use std::io;
use std::path::Path;

pub(crate) struct Storage {
    file: File,
    #[cfg(test)]
    pub(crate) faults: std::sync::Mutex<Faults>,
}

/// Failures to inject, in the order the calls that hit them are made.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Faults {
    /// The next write stores this many bytes, then fails.
    pub(crate) short_write: Option<usize>,
    /// This many syncs fail.
    pub(crate) syncs: usize,
    /// This many truncations fail.
    pub(crate) truncations: usize,
}

#[cfg(test)]
thread_local! {
    /// The directories this thread has synced.
    pub(crate) static SYNCED_DIRS: std::cell::RefCell<Vec<std::path::PathBuf>> = const {
        std::cell::RefCell::new(Vec::new())
    };
}

impl Storage {
    /// Opens the file at `path`, creating it and its parent directories if needed, and locks it.
    /// `None` when another handle holds the lock. The file is empty or as it was: opening changes
    /// nothing in it.
    pub(crate) fn open(path: &Path) -> io::Result<Option<Self>> {
        let parent = path.parent().filter(|dir| !dir.as_os_str().is_empty());
        let mut created_dirs = 0;
        if let Some(parent) = parent {
            created_dirs = parent.ancestors().take_while(|dir| !dir.exists()).count();
            std::fs::create_dir_all(parent)?;
        }
        let file =
            File::options().read(true).write(true).create(true).truncate(false).open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
        // Syncing a file does not make its name durable, nor the names of the directories it is
        // in. An open that stopped before this left an empty file, in directories it may have
        // created, so every directory above an empty file is synced; one above those created here
        // that this process may not open is one it cannot have finished. A file with content had
        // its names synced when it was empty.
        if metadata.len() == 0 {
            let path = std::fs::canonicalize(path)?;
            for (i, dir) in path.ancestors().skip(1).enumerate() {
                match sync_dir(dir) {
                    Err(e) if i > created_dirs && e.kind() == io::ErrorKind::PermissionDenied => {}
                    synced => synced?,
                }
            }
        }
        Ok(Some(Self {
            file,
            #[cfg(test)]
            faults: Default::default(),
        }))
    }

    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    /// Releases the lock, even while a process spawned a moment ago still shares the handle.
    pub(crate) fn unlock(&self) {
        let _ = self.file.unlock();
    }

    pub(crate) fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    /// Whether the file has been deleted, so that nothing written to it can be opened again.
    /// Always false where the platform does not say.
    pub(crate) fn is_deleted(&self) -> io::Result<bool> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(self.file.metadata()?.nlink() == 0)
        }
        #[cfg(not(unix))]
        Ok(false)
    }

    pub(crate) fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_exact_at(&self.file, buf, offset)
        }
        #[cfg(windows)]
        {
            let mut done = 0;
            while done < buf.len() {
                let at = offset + done as u64;
                match std::os::windows::fs::FileExt::seek_read(&self.file, &mut buf[done..], at) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(n) => done += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
    }

    pub(crate) fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        #[cfg(test)]
        if let Some(stored) = self.faults.lock().unwrap().short_write.take() {
            std::os::unix::fs::FileExt::write_all_at(&self.file, &buf[..stored], offset)?;
            return Err(io::ErrorKind::StorageFull.into());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::write_all_at(&self.file, buf, offset)
        }
        #[cfg(windows)]
        {
            let mut done = 0;
            while done < buf.len() {
                let at = offset + done as u64;
                match std::os::windows::fs::FileExt::seek_write(&self.file, &buf[done..], at) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => done += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
    }

    pub(crate) fn sync(&self) -> io::Result<()> {
        #[cfg(test)]
        {
            let mut faults = self.faults.lock().unwrap();
            if faults.syncs > 0 {
                faults.syncs -= 1;
                return Err(io::Error::other("injected sync failure"));
            }
        }
        self.file.sync_data()
    }

    /// Cuts the file to `len` bytes, durably.
    pub(crate) fn truncate(&self, len: u64) -> io::Result<()> {
        #[cfg(test)]
        {
            let mut faults = self.faults.lock().unwrap();
            if faults.truncations > 0 {
                faults.truncations -= 1;
                return Err(io::Error::other("injected truncation failure"));
            }
        }
        self.file.set_len(len)?;
        self.sync()
    }
}

/// Makes the names in `dir` durable, where the platform and file system can.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    SYNCED_DIRS.with_borrow_mut(|dirs| dirs.push(dir.to_path_buf()));
    #[cfg(unix)]
    match File::open(dir)?.sync_all() {
        Err(e) if !matches!(e.kind(), io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported) => {
            return Err(e);
        }
        _ => {}
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
