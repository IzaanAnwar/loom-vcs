//! Spike S6: an NFSv3 server on loopback that passes every call through to a backing directory, so a build can run in
//! an NFS-loopback mount and be timed against the same build in a clone copy. It measures the protocol's cost, not a
//! lazy provider's: the backing directory is already a full clone copy.
//!
//!   nfs_passthrough <backing-dir> <port>
//!
//! Then, as the person (no privilege is needed when the mount point is theirs):
//!   mount_nfs -o vers=3,tcp,port=<port>,mountport=<port>,locallocks,rsize=1048576,wsize=1048576 127.0.0.1:/ <dir>

use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use nfsserve::fs_util::{metadata_to_fattr3, path_setattr};
use nfsserve::nfs::{fattr3, fileid3, filename3, nfspath3, nfsstat3, sattr3};
use nfsserve::tcp::{NFSTcp as _, NFSTcpListener};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};

const ROOT: fileid3 = 1;

struct Ids {
    paths: HashMap<fileid3, PathBuf>,
    ids: HashMap<PathBuf, fileid3>,
    next: fileid3,
}

struct Passthrough {
    root: PathBuf,
    ids: Mutex<Ids>,
}

fn err(e: std::io::Error) -> nfsstat3 {
    match e.raw_os_error() {
        Some(libc::ENOENT) => nfsstat3::NFS3ERR_NOENT,
        Some(libc::EEXIST) => nfsstat3::NFS3ERR_EXIST,
        Some(libc::ENOTDIR) => nfsstat3::NFS3ERR_NOTDIR,
        Some(libc::EISDIR) => nfsstat3::NFS3ERR_ISDIR,
        Some(libc::ENOTEMPTY) => nfsstat3::NFS3ERR_NOTEMPTY,
        Some(libc::EACCES) => nfsstat3::NFS3ERR_ACCES,
        Some(libc::EPERM) => nfsstat3::NFS3ERR_PERM,
        Some(libc::ENOSPC) => nfsstat3::NFS3ERR_NOSPC,
        Some(libc::ENAMETOOLONG) => nfsstat3::NFS3ERR_NAMETOOLONG,
        Some(libc::EINVAL) => nfsstat3::NFS3ERR_INVAL,
        _ => nfsstat3::NFS3ERR_IO,
    }
}

impl Passthrough {
    fn new(root: PathBuf) -> Self {
        let mut ids = Ids { paths: HashMap::new(), ids: HashMap::new(), next: ROOT + 1 };
        ids.paths.insert(ROOT, root.clone());
        ids.ids.insert(root.clone(), ROOT);
        Passthrough { root, ids: Mutex::new(ids) }
    }

    fn path(&self, id: fileid3) -> Result<PathBuf, nfsstat3> {
        self.ids.lock().expect("ids").paths.get(&id).cloned().ok_or(nfsstat3::NFS3ERR_STALE)
    }

    fn id_for(&self, path: &Path) -> fileid3 {
        let mut ids = self.ids.lock().expect("ids");
        if let Some(id) = ids.ids.get(path) {
            return *id;
        }
        let id = ids.next;
        ids.next += 1;
        ids.paths.insert(id, path.to_path_buf());
        ids.ids.insert(path.to_path_buf(), id);
        id
    }

    fn child(&self, dir: fileid3, name: &filename3) -> Result<PathBuf, nfsstat3> {
        let name = name.as_ref();
        if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        Ok(self.path(dir)?.join(std::ffi::OsStr::from_bytes(name)))
    }

    fn attr(&self, id: fileid3, path: &Path) -> Result<fattr3, nfsstat3> {
        let meta = std::fs::symlink_metadata(path).map_err(err)?;
        Ok(metadata_to_fattr3(id, &meta))
    }

    fn forget(&self, path: &Path) {
        let mut ids = self.ids.lock().expect("ids");
        if let Some(id) = ids.ids.remove(path) {
            ids.paths.remove(&id);
        }
    }

    /// Moves `from` and, for a directory, every id under it, to `to`, so open handles keep working.
    fn moved(&self, from: &Path, to: &Path) {
        let mut ids = self.ids.lock().expect("ids");
        if let Some(old) = ids.ids.remove(to) {
            ids.paths.remove(&old);
        }
        let affected: Vec<(PathBuf, fileid3)> =
            ids.ids.iter().filter(|(p, _)| p.starts_with(from)).map(|(p, i)| (p.clone(), *i)).collect();
        for (p, i) in affected {
            let rest = p.strip_prefix(from).expect("prefix");
            let new = if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) };
            ids.ids.remove(&p);
            ids.ids.insert(new.clone(), i);
            ids.paths.insert(i, new);
        }
    }
}

#[async_trait]
impl NFSFileSystem for Passthrough {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        ROOT
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = filename.as_ref();
        let dir = self.path(dirid)?;
        if name == b"." {
            return Ok(dirid);
        }
        if name == b".." {
            if dirid == ROOT {
                return Ok(ROOT);
            }
            return Ok(self.id_for(dir.parent().unwrap_or(&self.root)));
        }
        let path = self.child(dirid, filename)?;
        std::fs::symlink_metadata(&path).map_err(err)?;
        Ok(self.id_for(&path))
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        let path = self.path(id)?;
        self.attr(id, &path)
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        let path = self.path(id)?;
        path_setattr(&path, &setattr).await?;
        self.attr(id, &path)
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        let path = self.path(id)?;
        let file = std::fs::File::open(&path).map_err(err)?;
        let len = file.metadata().map_err(err)?.len();
        if offset >= len {
            return Ok((vec![], true));
        }
        let want = (len - offset).min(u64::from(count)) as usize;
        let mut buf = vec![0u8; want];
        let mut got = 0;
        while got < want {
            let n = file.read_at(&mut buf[got..], offset + got as u64).map_err(err)?;
            if n == 0 {
                break;
            }
            got += n;
        }
        buf.truncate(got);
        Ok((buf, offset + got as u64 >= len))
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        let path = self.path(id)?;
        let file = std::fs::OpenOptions::new().write(true).open(&path).map_err(err)?;
        file.write_all_at(data, offset).map_err(err)?;
        self.attr(id, &path)
    }

    async fn create(&self, dirid: fileid3, filename: &filename3, attr: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let path = self.child(dirid, filename)?;
        std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&path).map_err(err)?;
        path_setattr(&path, &attr).await?;
        let id = self.id_for(&path);
        Ok((id, self.attr(id, &path)?))
    }

    async fn create_exclusive(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let path = self.child(dirid, filename)?;
        std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(err)?;
        Ok(self.id_for(&path))
    }

    async fn mkdir(&self, dirid: fileid3, dirname: &filename3) -> Result<(fileid3, fattr3), nfsstat3> {
        let path = self.child(dirid, dirname)?;
        std::fs::create_dir(&path).map_err(err)?;
        let id = self.id_for(&path);
        Ok((id, self.attr(id, &path)?))
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let path = self.child(dirid, filename)?;
        let meta = std::fs::symlink_metadata(&path).map_err(err)?;
        if meta.is_dir() {
            std::fs::remove_dir(&path).map_err(err)?;
        } else {
            std::fs::remove_file(&path).map_err(err)?;
        }
        self.forget(&path);
        Ok(())
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        let from = self.child(from_dirid, from_filename)?;
        let to = self.child(to_dirid, to_filename)?;
        std::fs::rename(&from, &to).map_err(err)?;
        self.moved(&from, &to);
        Ok(())
    }

    async fn readdir(
        &self,
        dirid: fileid3,
        start_after: fileid3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        let dir = self.path(dirid)?;
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .map_err(err)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<Result<_, _>>()
            .map_err(err)?;
        names.sort();
        let mut entries = vec![];
        let mut started = start_after == 0;
        let mut end = true;
        for name in names {
            let path = dir.join(&name);
            let id = self.id_for(&path);
            if !started {
                started = id == start_after;
                continue;
            }
            if entries.len() >= max_entries {
                end = false;
                break;
            }
            let Ok(attr) = self.attr(id, &path) else { continue };
            entries.push(DirEntry { fileid: id, name: name.as_bytes().into(), attr });
        }
        if !started {
            return Err(nfsstat3::NFS3ERR_BAD_COOKIE);
        }
        Ok(ReadDirResult { entries, end })
    }

    async fn symlink(
        &self,
        dirid: fileid3,
        linkname: &filename3,
        symlink: &nfspath3,
        _attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let path = self.child(dirid, linkname)?;
        std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(symlink.as_ref()), &path).map_err(err)?;
        let id = self.id_for(&path);
        Ok((id, self.attr(id, &path)?))
    }

    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> {
        let path = self.path(id)?;
        let target = std::fs::read_link(&path).map_err(err)?;
        Ok(target.as_os_str().as_bytes().into())
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (Some(backing), Some(port)) = (args.get(1), args.get(2)) else {
        eprintln!("usage: nfs_passthrough <backing-dir> <port>");
        std::process::exit(2);
    };
    let root = std::fs::canonicalize(backing).expect("backing directory");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("runtime");
    runtime.block_on(async {
        let listener = NFSTcpListener::bind(&format!("127.0.0.1:{port}"), Passthrough::new(root.clone()))
            .await
            .expect("binding the NFS port");
        println!("serving {} on 127.0.0.1:{}", root.display(), listener.get_listen_port());
        listener.handle_forever().await.expect("serving");
    });
}
