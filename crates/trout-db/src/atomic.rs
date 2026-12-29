//! Publish complete cache files with a same-directory replacement on Unix and Windows.
use std::{
    fs,
    io::{self, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

/// Atomically replace a cache entry without following the destination symlink.
pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut tmp_name = name.to_owned();
        tmp_name.push(format!(".{}.{}.tmp", std::process::id(), id));
        let tmp = path.with_file_name(tmp_name);
        let mut file = match fs::File::create_new(&tmp) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            other => other?,
        };
        let written = file.write_all(bytes);
        drop(file);
        let result = written.and_then(|()| fs::rename(&tmp, path));
        if result.is_err() {
            fs::remove_file(tmp)?;
        }
        return result;
    }
}

#[cfg(test)]
mod tests {
    use super::replace;
    use std::{fs, sync::Barrier, thread};

    #[test]
    fn concurrent_replacements_publish_whole_files_and_clean_up() {
        let dir = std::env::temp_dir().join(format!("trout-replace-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("record");
        replace(&path, &[0; 8192]).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _reader = fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&path)
                .unwrap();
            assert!(replace(&path, b"blocked").is_err());
            assert_eq!(fs::read(&path).unwrap(), [0; 8192]);
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        }
        let barrier = Barrier::new(5);
        thread::scope(|s| {
            for byte in 1..=4 {
                let (p, b) = (&path, &barrier);
                s.spawn(move || {
                    b.wait();
                    for _ in 0..8 {
                        replace(p, &[byte; 8192]).unwrap();
                    }
                });
            }
            barrier.wait();
            for _ in 0..32 {
                let bytes = fs::read(&path).unwrap();
                assert_eq!(bytes, vec![bytes[0]; 8192]);
            }
        });
        assert!(replace(&dir, b"cannot replace a directory").is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }
}
