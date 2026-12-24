use crate::{
    Result,
    SyncError::{self, *},
    bond::BondInventory,
    files::{open_child, open_path, require_root},
    hive::read_bonds,
    report, warn,
};
use rustix::{
    fs::{major, minor},
    mount::{self, MountPropagationFlags as Prop},
    thread,
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Read,
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub enum SourceSpec {
    Auto,
    MountPoint(PathBuf),
    Partition(PathBuf),
    Snapshot(PathBuf),
}
pub struct OpenedHive(pub File);
const SYSTEM: &str = "Windows/System32/config/SYSTEM";
const MISSING: SyncError = Source("未找到 SYSTEM 或来源路径不安全");
const RW: SyncError = Source("Windows 卷存在可写挂载，需只读挂载");
const DIRTY: SyncError = Source("卷有未完成写入或休眠，请完整关闭 Windows");
const TABLE: SyncError = Source("无法确认挂载或块设备身份");
const ENCRYPTED: SyncError = Source("BitLocker 尚未解锁，请自行提供已合法解锁的只读源");

pub fn command(exe: &str) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    cmd
}

#[derive(Deserialize)]
struct Blocks {
    blockdevices: Vec<Block>,
}
#[derive(Deserialize)]
struct Block {
    name: PathBuf,
    #[serde(rename = "maj:min")]
    dev: String,
    fstype: Option<String>,
    size: u64,
    label: Option<String>,
}
impl Block {
    fn kind(&self) -> String {
        self.fstype.as_deref().unwrap_or("").to_ascii_lowercase()
    }
    fn eligible(&self) -> Result<()> {
        match self.kind().as_str() {
            "ntfs" | "ntfs3" => Ok(()),
            "bitlocker" => Err(ENCRYPTED),
            _ => Err(Source("分区非 NTFS 或无法确定类型")),
        }
    }
}
fn blocks() -> Result<Vec<Block>> {
    let out = command("/usr/bin/lsblk")
        .args([
            "--json",
            "--paths",
            "--list",
            "--bytes",
            "--output",
            "NAME,MAJ:MIN,FSTYPE,SIZE,LABEL",
        ])
        .output()
        .map_err(|e| TABLE.io(e))?;
    if !out.status.success() {
        return Err(TABLE);
    }
    Ok(serde_json::from_slice::<Blocks>(&out.stdout)
        .map_err(|_| TABLE)?
        .blockdevices)
}

struct Mount {
    id: String,
    dev: String,
    path: PathBuf,
    source: PathBuf,
    kind: String,
    options: String,
    writable: bool,
}
fn unescape(s: &str) -> PathBuf {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
        .into()
}
fn mount_table() -> Result<Vec<Mount>> {
    let data = fs::read_to_string("/proc/self/mountinfo").map_err(|e| TABLE.io(e))?;
    data.lines()
        .map(|line| {
            let (lhs, rhs) = line.split_once(" - ").ok_or(TABLE)?;
            let l: Vec<_> = lhs.split_ascii_whitespace().collect();
            let r: Vec<_> = rhs.split_ascii_whitespace().collect();
            if l.len() < 6 || r.len() < 3 {
                return Err(TABLE);
            }
            let ro = |s: &str| s.split(',').any(|x| x == "ro");
            Ok(Mount {
                id: l[0].into(),
                dev: l[2].into(),
                path: unescape(l[4]),
                source: unescape(r[1]),
                kind: r[0].into(),
                options: l[5].into(),
                writable: !ro(l[5]) || !ro(r[2]),
            })
        })
        .collect()
}
fn block_id(path: &Path) -> Result<String> {
    let m = fs::symlink_metadata(path).map_err(|e| Source("分区不存在或设备节点不可访问").io(e))?;
    if !m.file_type().is_block_device() {
        return Err(Source("需要真实块设备，不能是链接或普通文件"));
    }
    Ok(format!("{}:{}", major(m.rdev()), minor(m.rdev())))
}
impl Mount {
    fn identity(&self) -> String {
        block_id(&self.source).unwrap_or_else(|_| self.dev.clone())
    }
    fn ntfs(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "ntfs" | "ntfs3" | "fuseblk" | "fuse.ntfs-3g"
        )
    }
    fn matches(&self, b: &Block) -> bool {
        self.dev == b.dev || self.source == b.name || self.identity() == b.dev
    }
    fn verify(&self, table: &[Mount]) -> Result<()> {
        let dev = self.identity();
        if table
            .iter()
            .any(|m| m.writable && (m.identity() == dev || m.source == self.source))
        {
            return Err(RW);
        }
        Ok(())
    }
}
fn actual<'a>(file: &File, table: &'a [Mount]) -> Result<&'a Mount> {
    let info =
        fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).map_err(|_| TABLE)?;
    let id = info
        .lines()
        .find_map(|l| l.strip_prefix("mnt_id:"))
        .ok_or(TABLE)?
        .trim();
    table.iter().find(|m| m.id == id).ok_or(TABLE)
}

pub fn check_destination(file: &File) -> Result<()> {
    let table = mount_table()?;
    if actual(file, &table)?.ntfs() {
        return Err(Reject("禁止在 Windows 卷写入目标或事务"));
    }
    Ok(())
}

// Probe unmounted volumes with ntfsls's read-only reader. Never force
// recovery, mount candidate volumes, or print directory contents.
fn windows_status(b: &Block, table: &[Mount]) -> Option<&'static str> {
    if b.kind() == "bitlocker" {
        return Some("BitLocker 已锁定");
    }
    if b.eligible().is_err() {
        return None;
    }
    let mounts: Vec<_> = table.iter().filter(|m| m.matches(b)).collect();
    if mounts.iter().any(|m| m.writable) {
        return Some("可写挂载，请先安全卸载");
    }
    if !mounts.is_empty() {
        return Some(if mounts.iter().any(|m| at_mount(m, table).is_ok()) {
            "已找到 Windows（只读）"
        } else {
            "未确认 Windows，请检查挂载和权限"
        });
    }
    if crate::files::root()
        && block_id(&b.name).is_ok_and(|id| id == b.dev)
        && let Ok(out) = command("/usr/bin/ntfsls")
            .args(["-a", "-s", "-p", "/Windows/System32/config"])
            .arg(&b.name)
            .output()
    {
        if out.status.success() {
            return out
                .stdout
                .split(|&c| c == b'\n')
                .any(|s| s.eq_ignore_ascii_case(b"SYSTEM"))
                .then_some("已找到 Windows");
        }
        if out.status.code() == Some(3) {
            return None;
        }
    }
    Some("NTFS 候选，尚未确认")
}
pub fn partitions() -> Result<()> {
    let table = mount_table()?;
    let mut rows = vec![];
    for b in blocks()? {
        let Some(status) = windows_status(&b, &table) else {
            continue;
        };
        let label = b
            .label
            .as_deref()
            .and_then(crate::bond::display_name)
            .unwrap_or_else(|| "无卷标".into());
        let name = b
            .name
            .strip_prefix("/dev")
            .unwrap_or(&b.name)
            .display()
            .to_string();
        report(format!(
            "{name:<16} {:>7.1} GiB    {label}    {status}",
            b.size as f64 / 1073741824.0
        ));
        rows.push((name, status));
    }
    if rows.is_empty() {
        return Err(Source(
            "没有找到 Windows 系统分区，请确认系统盘已连接并解锁",
        ));
    }
    let confirmed: Vec<_> = rows
        .iter()
        .filter(|(_, s)| s.starts_with("已找到"))
        .collect();
    if !crate::files::root() {
        report("加 sudo 可只读检查未挂载分区里是否有 Windows。")
    }
    let next = if confirmed.len() == 1 {
        &confirmed[0].0
    } else {
        "分区名"
    };
    report(format!(
        "下一步   sudo {} devices {next}",
        crate::quick::invocation()
    ));
    Ok(())
}

pub fn discover() -> Result<()> {
    let table = mount_table()?;
    for b in blocks()? {
        let mut mounts = vec![];
        for m in table.iter().filter(|m| m.matches(&b)) {
            mounts.push(format!(
                "{} ({})",
                m.path.display(),
                if m.writable { "rw" } else { "ro" }
            ))
        }
        report(format!(
            "{} {} {} {}",
            b.name.display(),
            b.dev,
            b.kind(),
            if mounts.is_empty() {
                "未挂载".to_string()
            } else {
                mounts.join(", ")
            }
        ))
    }
    Ok(())
}
fn check_volume(root: &File, dev: &Path) -> Result<()> {
    if Path::new("/usr/bin/ntfs-3g.probe").exists() && block_id(dev).is_ok() {
        let output = command("/usr/bin/ntfs-3g.probe")
            .arg("--readonly")
            .arg(dev)
            .output()
            .map_err(|_| TABLE)?;
        if matches!(output.status.code(), Some(13..=15)) {
            return Err(DIRTY);
        }
    }
    if let Ok(mut f) = open_child(root, "hiberfil.sys".as_ref(), false, true)
        && f.metadata().is_ok_and(|m| m.is_file())
    {
        let mut magic = [0; 4];
        if f.read_exact(&mut magic).is_ok()
            && (magic.eq_ignore_ascii_case(b"hibr") || magic.eq_ignore_ascii_case(b"wake"))
        {
            return Err(DIRTY);
        }
    }
    Ok(())
}
fn at_mount(m: &Mount, table: &[Mount]) -> Result<OpenedHive> {
    let dir = open_path(&m.path, true, false, MISSING)?;
    if actual(&dir, table)?.id != m.id {
        return Err(TABLE);
    }
    let file = open_child(&dir, SYSTEM.as_ref(), false, true).map_err(|e| MISSING.io(e))?;
    if actual(&file, table)?.id != m.id {
        return Err(TABLE);
    }
    m.verify(table)?;
    if m.ntfs() {
        check_volume(&dir, &m.source)?;
    }
    Ok(OpenedHive(file))
}
fn choose<'a>(
    candidates: impl Iterator<Item = &'a Mount>,
    table: &[Mount],
) -> Result<(OpenedHive, PathBuf)> {
    let mut matches = BTreeMap::new();
    let mut failure = None;
    for m in candidates {
        match at_mount(m, table) {
            Ok(file) => {
                matches.insert(m.identity(), (file, m.path.join(SYSTEM)));
            }
            Err(MISSING) => {}
            Err(e) => {
                failure.get_or_insert(e);
            }
        }
    }
    if let Some(e) = failure {
        return Err(e);
    }
    if matches.len() > 1 {
        return Err(Source("存在多个 Windows 安装，请显式选择"));
    }
    matches.pop_first().map(|(_, v)| v).ok_or(MISSING)
}
fn parse(file: OpenedHive, path: &Path, set: Option<u16>, guided: bool) -> Result<BondInventory> {
    if guided {
        warn("无法自动确认 Windows 已完全关机。若 Windows 正在休眠，请先完整关机。")
    } else {
        warn("Windows 关机及卷状态未知，正在校验 SYSTEM 一致性");
    }
    let inv = read_bonds(&file, set)?;
    let table = mount_table()?;
    let m = actual(&file.0, &table)?;
    if m.ntfs() {
        m.verify(&table)?
    }
    if !guided {
        report(format!(
            "source={} ControlSet{:03} ({})",
            path.display(),
            inv.set,
            if set.is_some() {
                "explicit"
            } else {
                "Select\\Current"
            }
        ));
    }
    Ok(inv)
}
fn cleanup<T>(
    result: Result<T>,
    mounted: Result<bool>,
    unmount: impl FnOnce() -> bool,
    remove: impl FnOnce() -> bool,
) -> Result<T> {
    let failure = Service("无法确认临时挂载已清理");
    if (mounted.map_err(|_| failure)? && !unmount()) || !remove() {
        return Err(failure);
    }
    result
}
fn temporary(b: &Block, set: Option<u16>, guided: bool) -> Result<BondInventory> {
    require_root()?;
    b.eligible()?;
    if !Path::new("/usr/sbin/mount.ntfs-3g").is_file() {
        return Err(Source("缺少 ntfs-3g 驱动"));
    }
    // SAFETY: this CLI remains single-threaded and only unshares mount state.
    unsafe { thread::unshare_unsafe(thread::UnshareFlags::NEWNS) }.map_err(|e| TABLE.io(e))?;
    mount::mount_change("/", Prop::PRIVATE | Prop::REC).map_err(|e| TABLE.io(e))?;
    let tmp = tempfile::Builder::new()
        .prefix("bt-bond-sync-")
        .tempdir_in("/run")
        .map_err(|e| TABLE.io(e))?;
    let path = tmp.keep(); // Never allow TempDir::drop to recurse over a mounted volume.
    let result = (|| {
        if mount_table()?.iter().any(|m| m.matches(b) && m.writable) {
            return Err(RW);
        }
        if block_id(&b.name)? != b.dev {
            return Err(TABLE);
        }
        let output = command("/usr/bin/mount")
            .args([
                "-t",
                "ntfs-3g",
                "-o",
                "ro,norecover,nosuid,nodev,noexec",
                "--",
            ])
            .arg(&b.name)
            .arg(&path)
            .output()
            .map_err(|e| TABLE.io(e))?;
        if !output.status.success() {
            let message = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
            if ["hibernat", "dirty", "unclean", "unsafe state"]
                .iter()
                .any(|s| message.contains(s))
            {
                return Err(DIRTY);
            }
            return Err(Source(
                "临时只读挂载失败，请检查 NTFS 驱动并完整关闭 Windows",
            ));
        }
        let table = mount_table()?;
        let m = table.iter().find(|m| m.path == path).ok_or(TABLE)?;
        if !m.matches(b)
            || !m.ntfs()
            || !["nodev", "nosuid", "noexec"]
                .iter()
                .all(|opt| m.options.split(',').any(|o| o == *opt))
        {
            return Err(TABLE);
        }
        parse(at_mount(m, &table)?, &b.name, set, guided)
    })();
    cleanup(
        result,
        mount_table().map(|table| table.iter().any(|m| m.path == path)),
        || mount::unmount(&path, mount::UnmountFlags::NOFOLLOW).is_ok(),
        || fs::remove_dir(&path).is_ok(),
    )
}
pub fn load(spec: &SourceSpec, mount: bool, set: Option<u16>) -> Result<BondInventory> {
    load_inner(spec, mount, set, false)
}
pub fn load_for_desktop(spec: &SourceSpec) -> Result<BondInventory> {
    load_inner(spec, matches!(spec, SourceSpec::Partition(_)), None, true)
}
fn load_inner(
    spec: &SourceSpec,
    mount: bool,
    set: Option<u16>,
    guided: bool,
) -> Result<BondInventory> {
    let table = mount_table()?;
    let (file, path) = match spec {
        SourceSpec::Snapshot(path) => {
            let file = open_path(path, false, false, MISSING)?;
            let m = actual(&file, &table)?;
            if m.ntfs() {
                m.verify(&table)?;
                check_volume(&open_path(&m.path, true, false, MISSING)?, &m.source)?
            }
            (OpenedHive(file), path.clone())
        }
        SourceSpec::MountPoint(path) => {
            let dir = open_path(path, true, false, MISSING)?;
            let m = actual(&dir, &table)?;
            if m.path != crate::files::absolute(path)? {
                return Err(Source("windows-root 必须是实际只读挂载点"));
            }
            m.verify(&table)?;
            (at_mount(m, &table)?, path.join(SYSTEM))
        }
        SourceSpec::Partition(path) => {
            let id = block_id(path)?;
            let b = blocks()?.into_iter().find(|b| b.dev == id).ok_or(TABLE)?;
            b.eligible()?;
            let list: Vec<_> = table.iter().filter(|m| m.matches(&b)).collect();
            if list.iter().any(|m| m.writable) {
                return Err(RW);
            }
            if list.is_empty() {
                if mount {
                    return temporary(&b, set, guided);
                }
                return Err(Source("分区未挂载，请先只读挂载或显式使用 --mount"));
            }
            choose(list.into_iter(), &table)?
        }
        SourceSpec::Auto => {
            let devices = blocks()?;
            if !devices.iter().any(|b| b.eligible().is_ok()) && !table.iter().any(Mount::ntfs) {
                return Err(Source("没有可用的 NTFS 分区"));
            }
            let mut candidates = table
                .iter()
                .filter(|m| {
                    m.ntfs()
                        && !devices
                            .iter()
                            .any(|b| b.kind() == "bitlocker" && m.matches(b))
                })
                .peekable();
            if candidates.peek().is_none() {
                return Err(Source("没有已挂载的 Windows 卷"));
            }
            choose(candidates, &table)?
        }
    };
    parse(file, &path, set, guided)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn locked_bitlocker_and_writable_alias() {
        let b = Block {
            name: "/dev/test-fixture".into(),
            dev: "254:21".into(),
            fstype: Some("BitLocker".into()),
            label: None,
            size: 1000,
        };
        assert_eq!(b.eligible().unwrap_err(), ENCRYPTED);
        let mounts = [false, true].map(|writable| Mount {
            id: String::new(),
            dev: b.dev.clone(),
            path: "/test".into(),
            source: b.name.clone(),
            kind: "ntfs3".into(),
            writable,
            options: String::new(),
        });
        assert_eq!(mounts[0].verify(&mounts).unwrap_err(), RW);
        assert!(mounts[0].verify(&mounts[..1]).is_ok());
        assert_eq!(
            unescape(r"/mount/name\040with\134escapes"),
            Path::new("/mount/name with\\escapes")
        );
    }
    #[test]
    fn cleanup_failure_precedes_parse_failure() {
        let failed = cleanup::<()>(Err(Hive), Ok(true), || false, || panic!("still mounted"));
        assert!(matches!(failed, Err(Service(_))));
        assert!(matches!(
            cleanup(Ok(()), Ok(true), || true, || false),
            Err(Service(_))
        ));
        assert!(matches!(
            cleanup::<()>(Err(Hive), Ok(false), || panic!("not mounted"), || true),
            Err(Hive)
        ));
    }
    #[test]
    fn hibernation_signature_not_file_presence() {
        let temp = tempfile::tempdir().unwrap();
        let dir = File::open(temp.path()).unwrap();
        let path = temp.path().join("hiberfil.sys");
        fs::write(&path, [0; 4]).unwrap();
        assert!(check_volume(&dir, temp.path()).is_ok());
        fs::write(path, b"HIBR").unwrap();
        assert_eq!(check_volume(&dir, temp.path()).unwrap_err(), DIRTY);
    }
}
