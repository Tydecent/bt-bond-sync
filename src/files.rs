//! Hold directory descriptors throughout traversal. Children of a store cannot
//! cross a bind mount, even if that mount has the same st_dev.
use crate::{
    Result,
    SyncError::{self, *},
    bond::{Mac, bluez_mac, parse_mac},
};
use rustix::{
    fs::{self as fs, Mode, OFlags, ResolveFlags},
    io::Errno,
    process::geteuid,
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs::{File, Metadata},
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};
use zeroize::Zeroizing;

pub const LIMIT: u64 = 1024 * 1024;
pub const UNSAFE: SyncError = Reject("文件类型、所有者、权限、链接或扩展属性不安全");
pub const IO: SyncError = Write("文件写入或同步失败");
pub const NO_ADAPTER: SyncError = Reject("缺少同 MAC 的 Linux 适配器目录");
pub type Bytes = Zeroizing<Vec<u8>>;
pub fn root() -> bool {
    geteuid().is_root()
}
pub fn require_root() -> Result<()> {
    if root() { Ok(()) } else { Err(Permission) }
}

pub fn absolute(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty()
        || path.components().any(|c| c == Component::ParentDir)
        || path
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .any(|b| b.is_ascii_control())
    {
        return Err(Usage("请使用不含 .. 和控制字符的路径"));
    }
    Ok(if path.is_absolute() {
        path.into()
    } else {
        std::env::current_dir().map_err(|_| Permission)?.join(path)
    })
}
pub fn open_child(
    dir: &File,
    name: &OsStr,
    directory: bool,
    same_mount: bool,
) -> rustix::io::Result<File> {
    let mut resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
    if same_mount {
        resolve |= ResolveFlags::NO_XDEV
    }
    let flags = OFlags::CLOEXEC | OFlags::NOFOLLOW;
    if directory {
        return fs::openat2(
            dir,
            name,
            flags | OFlags::DIRECTORY | OFlags::RDONLY,
            Mode::empty(),
            resolve,
        )
        .map(File::from);
    }
    // Do not open a device, named pipe or symlink even for a type check.
    // Reopening the O_PATH descriptor pins the regular file across a rename.
    let pinned = fs::openat2(dir, name, flags | OFlags::PATH, Mode::empty(), resolve)?;
    let st = fs::fstat(&pinned)?;
    if fs::FileType::from_raw_mode(st.st_mode) != fs::FileType::RegularFile {
        return Err(Errno::INVAL);
    }
    use std::os::fd::AsRawFd;
    fs::open(
        format!("/proc/self/fd/{}", pinned.as_raw_fd()),
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
}
pub fn open_path(path: &Path, directory: bool, secure: bool, err: SyncError) -> Result<File> {
    let path = absolute(path)?;
    let mut fd = File::open("/").map_err(|e| err.io(e))?;
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        if let Component::Normal(name) = part {
            fd = if parts.peek().is_some() {
                File::from(
                    fs::openat(
                        &fd,
                        name,
                        OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::PATH,
                        Mode::empty(),
                    )
                    .map_err(|e| err.io(e))?,
                )
            } else {
                open_child(&fd, name, directory, false).map_err(|e| err.io(e))?
            };
            if secure && root() && !cfg!(test) {
                let m = fd.metadata().map_err(|e| err.io(e))?;
                if m.uid() != 0 || m.mode() & 0o022 != 0 {
                    return Err(UNSAFE);
                }
            }
        }
    }
    Ok(fd)
}
fn trusted(m: &Metadata) -> bool {
    let uid = geteuid().as_raw();
    (m.uid() == 0 && m.gid() == 0 || uid != 0 && m.uid() == uid) && m.mode() & 0o7022 == 0
}
pub fn meta(file: &File) -> Result<Metadata> {
    file.metadata().map_err(|e| UNSAFE.io(e))
}
pub fn checked_dir(file: File, private: bool) -> Result<File> {
    let m = meta(&file)?;
    if !m.is_dir() || !trusted(&m) || (private && m.mode() & 0o777 != 0o700) {
        return Err(UNSAFE);
    }
    Ok(file)
}
pub fn checked_file(file: &File) -> Result<Metadata> {
    let m = meta(file)?;
    if !trusted(&m)
        || !m.is_file()
        || m.nlink() != 1
        || !matches!(m.mode() & 0o777, 0o400 | 0o600)
        || !matches!(fs::flistxattr_query(file), Ok(0) | Err(Errno::NOTSUP))
    {
        return Err(UNSAFE);
    }
    Ok(m)
}
pub fn child(dir: &File, name: &str, directory: bool) -> Result<Option<File>> {
    match open_child(dir, name.as_ref(), directory, true) {
        Ok(f) => Ok(Some(if directory {
            checked_dir(f, false)?
        } else {
            checked_file(&f)?;
            f
        })),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(UNSAFE.io(e)),
    }
}
pub fn names(dir: &File) -> Result<Vec<String>> {
    let mut v = vec![];
    for ent in fs::Dir::read_from(dir).map_err(|e| UNSAFE.io(e))? {
        let ent = ent.map_err(|e| UNSAFE.io(e))?;
        if let Ok(name) = ent.file_name().to_str()
            && !matches!(name, "." | "..")
        {
            v.push(name.to_owned())
        }
    }
    v.sort();
    Ok(v)
}
pub fn read(file: &File, limit: u64) -> Result<Bytes> {
    let m = meta(file)?;
    if m.len() > limit {
        return Err(Reject("文件超出大小限制"));
    }
    let mut buf = Zeroizing::new(Vec::with_capacity(m.len() as usize + 1));
    file.take(limit + 1)
        .read_to_end(&mut buf)
        .map_err(|e| UNSAFE.io(e))?;
    let end = meta(file)?;
    if buf.len() as u64 != m.len() || (end.ctime(), end.ctime_nsec()) != (m.ctime(), m.ctime_nsec())
    {
        return Err(Reject("读取期间文件已被修改"));
    }
    Ok(buf)
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Id(pub u64, pub u64);
pub fn id(file: &File) -> Result<Id> {
    let m = meta(file)?;
    Ok(Id(m.dev(), m.ino()))
}

pub type Pair = (Mac, Mac);
pub struct BluezStore {
    pub path: PathBuf,
    pub base: File,
    pub version: Option<String>,
}
#[derive(PartialEq, Eq)]
pub struct Snapshot {
    pub adapter: Id,
    pub device: Option<Id>,
    pub inode: Option<Id>,
    pub mode: u32,
    pub data: Option<Bytes>,
}
impl BluezStore {
    pub fn open(path: &Path, version: Option<String>) -> Result<Self> {
        let path = absolute(path)?;
        let base = checked_dir(
            open_path(&path, true, true, Reject("无法打开 BlueZ 目录"))?,
            false,
        )?;
        Ok(Self {
            path,
            base,
            version,
        })
    }
    pub fn path_for(&self, (a, p): Pair) -> PathBuf {
        self.path.join(bluez_mac(a)).join(bluez_mac(p)).join("info")
    }
    pub fn adapter(&self, a: Mac) -> Result<File> {
        let now = open_path(&self.path, true, true, UNSAFE)?;
        if id(&now)? != id(&self.base)? {
            return Err(UNSAFE);
        }
        checked_dir(now, false)?;
        child(&self.base, &bluez_mac(a), true)?.ok_or(NO_ADAPTER)
    }
    pub fn snapshot(&self, (a, p): Pair) -> Result<Snapshot> {
        let adapter = self.adapter(a)?;
        let mut s = Snapshot {
            adapter: id(&adapter)?,
            device: None,
            inode: None,
            mode: 0o600,
            data: None,
        };
        if let Some(dev) = child(&adapter, &bluez_mac(p), true)? {
            s.device = Some(id(&dev)?);
            if let Some(info) = child(&dev, "info", false)? {
                s.inode = Some(id(&info)?);
                s.mode = meta(&info)?.mode() & 0o777;
                s.data = Some(read(&info, LIMIT)?)
            }
        }
        Ok(s)
    }
    pub fn linux_pairs(&self, filter: Option<Mac>) -> Result<Vec<Pair>> {
        let mut result = vec![];
        for name in names(&self.base)? {
            let Ok(a) = parse_mac(&name) else { continue };
            if filter.is_some_and(|f| f != a) {
                continue;
            }
            let adapter = self.adapter(a)?;
            for entry in names(&adapter)? {
                if let Ok(p) = parse_mac(&entry) {
                    result.push((a, p))
                }
            }
        }
        Ok(result)
    }
}
