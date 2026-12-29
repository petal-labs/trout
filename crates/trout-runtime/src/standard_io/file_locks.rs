use super::{FileLocation, FileTable, Op, OpenFile};
use std::io::{self, ErrorKind};

impl FileTable {
    pub(super) fn file_lock(&mut self, op: i64, id: i64, exclusive: bool) -> io::Result<bool> {
        if cfg!(target_family = "wasm") {
            return Err(ErrorKind::Unsupported.into());
        }
        let file = &self.files.get(&id).ok_or(ErrorKind::NotFound)?.1;
        let unlock = op == Op::FileUnlock as i64;
        let blocking = op == Op::FileLock as i64;
        match file {
            #[cfg(any(unix, windows))]
            OpenFile::Host(f) => {
                if unlock {
                    f.unlock()?;
                } else if blocking {
                    if exclusive {
                        f.lock()?
                    } else {
                        f.lock_shared()?
                    }
                } else {
                    let result = if exclusive {
                        f.try_lock()
                    } else {
                        f.try_lock_shared()
                    };
                    match result {
                        Ok(()) => (),
                        Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
                        Err(std::fs::TryLockError::Error(e)) => return Err(e),
                    }
                }
            }
            #[cfg(not(any(unix, windows)))]
            OpenFile::Host(_) => return Err(ErrorKind::Unsupported.into()),
            OpenFile::Virtual { location, .. } => {
                if unlock {
                    self.virtual_locks.remove(&id);
                    return Ok(true);
                }
                let fs = self.virtual_fs.as_ref().ok_or(ErrorKind::NotFound)?;
                for (&other, &writer) in &self.virtual_locks {
                    if other == id || (!exclusive && !writer) {
                        continue;
                    }
                    let Some((_, OpenFile::Virtual { location: peer, .. })) =
                        self.files.get(&other)
                    else {
                        continue;
                    };
                    let same = location == peer
                        || matches!((location, peer),
                        (FileLocation::Linked(a), FileLocation::Linked(b))
                        if fs.inodes.get(a).is_some_and(|inode| fs.inodes.get(b) == Some(inode)));
                    if same {
                        return if blocking {
                            Err(ErrorKind::WouldBlock.into())
                        } else {
                            Ok(false)
                        };
                    }
                }
                self.virtual_locks.insert(id, exclusive);
            }
        }
        Ok(true)
    }
}
