use super::*;
use std::io;

pub(super) struct Publication {
    dir: PathBuf,
    live: [PathBuf; 3],
}

impl Publication {
    pub(super) fn new(engine: &Engine) -> Self {
        Self {
            dir: engine.data_dir.join("publication-v1"),
            live: [
                engine.out.join("site"),
                engine.data_dir.join("build.jsonl"),
                engine.out.join("report.html"),
            ],
        }
    }

    fn pending(&self) -> PathBuf {
        self.dir.join("pending")
    }
    fn backup(&self, n: usize) -> PathBuf {
        self.dir.join(format!("old-{n}"))
    }
    pub(super) fn next(&self, n: usize) -> PathBuf {
        self.dir.join(format!("new-{n}"))
    }

    // Before the marker is removed, an interruption always means rollback.
    // Moving the new object back first makes recovery itself restartable.
    fn rollback(&self) -> io::Result<()> {
        if !long_path(&self.pending()).try_exists()? {
            return Ok(());
        }
        for (n, live) in self.live.iter().enumerate().rev() {
            let next = long_path(&self.next(n));
            let old = long_path(&self.backup(n));
            let dest = long_path(live);
            if !next.try_exists()? {
                fs::rename(&dest, &next)?;
            }
            if old.try_exists()? {
                fs::rename(&old, &dest)?;
            }
        }
        fs::remove_file(long_path(&self.pending()))
    }

    pub(super) fn recover(&self) -> io::Result<()> {
        if !long_path(&self.dir).try_exists()? {
            return Ok(());
        }
        if !long_path(&self.dir.join("owned")).is_file() {
            return Err(io::Error::other("unrecognized publication directory"));
        }
        self.rollback()?;
        self.clear()
    }

    fn clear(&self) -> io::Result<()> {
        for n in 0..self.live.len() {
            for path in [self.next(n), self.backup(n)] {
                let p = long_path(&path);
                if p.try_exists()? {
                    if n == 0 {
                        fs::remove_dir_all(p)?;
                    } else {
                        fs::remove_file(p)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn prepare(&self, engine: &Engine) -> Result<(), String> {
        let io = |e| explain_io_error(&e);
        fs::create_dir_all(long_path(&self.dir)).map_err(io)?;
        fs::write(long_path(&self.dir.join("owned")), b"1").map_err(io)?;
        let next = self.next(0);
        fs::create_dir(long_path(&next)).map_err(io)?;
        if !engine.load_journal().is_empty() && long_path(&self.live[0]).is_dir() {
            let (files, unreadable) = walk_files_detailed(&self.live[0]);
            if let Some((_, reason)) = unreadable.first() {
                return Err(reason.clone());
            }
            for file in files {
                engine.ensure_not_cancelled()?;
                let rel = file
                    .strip_prefix(&self.live[0])
                    .map_err(|e| e.to_string())?;
                let dst = next.join(rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(long_path(parent)).map_err(io)?;
                }
                fs::copy(long_path(&file), long_path(&dst)).map_err(io)?;
            }
        }
        Ok(())
    }

    pub(super) fn commit(&self) -> io::Result<()> {
        for (i, dest) in self.live.iter().enumerate() {
            let p = long_path(dest);
            if !long_path(&self.next(i)).try_exists()?
                || (p.try_exists()? && p.is_dir() != (i == 0))
            {
                return Err(io::Error::other(format!(
                    "cannot publish {}",
                    dest.display()
                )));
            }
        }
        fs::File::create(long_path(&self.pending()))?.sync_all()?;
        let swap = || -> io::Result<()> {
            for (i, dest) in self.live.iter().enumerate() {
                let p = long_path(dest);
                if p.try_exists()? {
                    fs::rename(&p, long_path(&self.backup(i)))?;
                }
                fs::rename(long_path(&self.next(i)), p)?;
            }
            fs::remove_file(long_path(&self.pending()))
        };
        if let Err(e) = swap() {
            self.rollback()?;
            return Err(e);
        }
        // Committed. A locked backup can be collected on the next run.
        let _ = self.clear();
        Ok(())
    }
}
