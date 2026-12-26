//! Write-ahead journal. The only commit point is a durable Committed
//! manifest. No per-file progress bit is needed: both images are retained.
use crate::{
    Result,
    SyncError::{self, *},
    bond::bluez_mac,
    files::{self, BluezStore, Bytes, IO, Id, LIMIT, Pair, Snapshot, child, id, meta},
    plan::Plan,
    report,
    service::{self, Controller, State, Systemd},
    warn,
};
use rustix::{
    fs::{self as at, AtFlags, FlockOperation, Mode, OFlags, RenameFlags},
    rand::{GetRandomFlags, getrandom},
};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::File,
    io::Write as _,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    str::FromStr,
};

const MANIFEST: &str = "manifest.json";
const LOCK: SyncError = Write("事务锁不可用，可能已有操作正在运行");
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxnId(String);
impl TxnId {
    pub fn new() -> Result<Self> {
        let mut buf = [0; 16];
        if getrandom(&mut buf, GetRandomFlags::empty()).map_err(|_| IO)? != 16 {
            return Err(IO);
        }
        Ok(Self(buf.iter().map(|b| format!("{b:02x}")).collect()))
    }
}
impl FromStr for TxnId {
    type Err = SyncError;
    fn from_str(s: &str) -> Result<Self> {
        if s.len() != 32
            || !s
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Err(Usage("事务编号无效"));
        }
        Ok(Self(s.into()))
    }
}
impl fmt::Display for TxnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Preparing,
    Prepared,
    Applying,
    Committed,
    RollingBack,
    RolledBack,
    RecoveryRequired,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    pair: Pair,
    adapter: Id,
    device: Option<Id>,
    created: Option<Id>,
    existed: bool,
    mode: u32,
    before: Option<Stamp>,
    after: Option<Stamp>,
}
#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Stamp {
    inode: Id,
    len: u64,
    ctime: (i64, i64),
}
fn stamp(f: &File) -> Result<Stamp> {
    let m = files::checked_file(f)?;
    if m.mode() & 0o777 != 0o600 {
        return Err(Recovery);
    }
    Ok(Stamp {
        inode: id(f)?,
        len: m.len(),
        ctime: (m.ctime(), m.ctime_nsec()),
    })
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    txn: TxnId,
    path: PathBuf,
    base: Id,
    phase: Phase,
    service: State,
    items: Vec<Item>,
}
impl Journal {
    fn pending(&self) -> bool {
        self.service.pending || !matches!(self.phase, Phase::Committed | Phase::RolledBack)
    }
    fn save(&self, dir: &File) -> Result<()> {
        let data = serde_json::to_vec(self).map_err(|_| IO)?;
        if data.len() as u64 > 16 * LIMIT {
            return Err(IO);
        }
        let temp = format!(".manifest-{}", TxnId::new()?);
        write_file(dir, &temp, &data, 0o600)?;
        at::renameat(dir, &temp, dir, MANIFEST).map_err(|_| IO)?;
        dir.sync_all().map_err(|_| Recovery)
    }
    fn pause(&mut self, dir: &File, ctl: &dyn Controller) -> Result<()> {
        let mut state = self.service.clone();
        ctl.pause(&mut state, &mut |s| {
            self.service = s.clone();
            self.save(dir)
        })
    }
    fn finish(&mut self, dir: &File, ctl: &dyn Controller) -> Result<()> {
        if self.service.pending {
            ctl.restore(&self.service)?;
            self.service.pending = false;
            self.save(dir).map_err(|_| Recovery)?;
        }
        Ok(())
    }
}

fn create(dir: &File, name: &str) -> Result<File> {
    let flags = OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let f = File::from(at::openat(dir, name, flags, Mode::from_raw_mode(0o600)).map_err(|_| IO)?);
    at::fchmod(&f, Mode::from_raw_mode(0o600)).map_err(|_| IO)?;
    files::checked_file(&f)?;
    Ok(f)
}
fn write_file(dir: &File, name: &str, bytes: &[u8], mode: u32) -> Result<File> {
    let mut f = create(dir, name)?;
    f.write_all(bytes).map_err(|_| IO)?;
    at::fchmod(&f, Mode::from_raw_mode(mode)).map_err(|_| IO)?;
    if name.starts_with(".bt-bond-sync-") {
        fault("fsync")?;
    }
    f.sync_all().map_err(|_| IO)?;
    files::checked_file(&f)?;
    Ok(f)
}
fn mkdir(dir: &File, name: &str) -> Result<File> {
    at::mkdirat(dir, name, Mode::from_raw_mode(0o700)).map_err(|_| IO)?;
    dir.sync_all().map_err(|_| IO)?;
    private(dir, name)
}
fn private(dir: &File, name: &str) -> Result<File> {
    files::checked_dir(child(dir, name, true)?.ok_or(IO)?, true)
}
fn home(write: bool) -> Result<File> {
    let mut dir = files::open_path(Path::new("/var/lib"), true, true, IO)?;
    crate::source::check_destination(&dir)?;
    for part in ["bt-bond-sync", "transactions"] {
        dir = if write && child(&dir, part, true)?.is_none() {
            mkdir(&dir, part)?
        } else {
            private(&dir, part)?
        }
    }
    Ok(dir)
}
fn lock(home: &File) -> Result<File> {
    let f = match child(home, "lock", false)? {
        Some(f) => f,
        None => create(home, "lock").map_err(|_| LOCK)?,
    };
    if meta(&f)?.mode() & 0o777 != 0o600 {
        return Err(LOCK);
    }
    at::flock(&f, FlockOperation::NonBlockingLockExclusive).map_err(|_| LOCK)?;
    Ok(f)
}
fn load(home: &File, txn: &TxnId) -> Result<(File, Journal)> {
    let dir = private(home, &txn.0).map_err(|_| Recovery)?;
    let mf = child(&dir, MANIFEST, false)?.ok_or(Recovery)?;
    stamp(&mf)?;
    let j: Journal =
        serde_json::from_slice(&files::read(&mf, 16 * LIMIT)?).map_err(|_| Recovery)?;
    if &j.txn != txn
        || !j.path.is_absolute()
        || j.items.is_empty()
        || j.items.iter().any(|i| !matches!(i.mode, 0o600 | 0o400))
    {
        return Err(Recovery);
    }
    Ok((dir, j))
}
fn check_pending(home: &File, except: Option<&TxnId>) -> Result<()> {
    for name in files::names(home)? {
        let Ok(txn) = name.parse::<TxnId>() else {
            continue;
        };
        if Some(&txn) == except {
            continue;
        }
        if !matches!(load(home,&txn),Ok((_,j)) if !j.pending()) {
            warn(format!("未完成事务 {txn}，请先 recover"));
            return Err(Recovery);
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum Current {
    Before,
    After,
}
struct Images {
    before: Option<Bytes>,
    after: Bytes,
}
fn images(dir: &File, i: usize, item: &Item) -> Result<Images> {
    let get = |suffix: &str, expected: &Option<Stamp>| -> Result<Bytes> {
        let f = child(dir, &format!("{i}.{suffix}"), false)?.ok_or(Recovery)?;
        if Some(&stamp(&f)?) != expected.as_ref() {
            return Err(Recovery);
        }
        let b = files::read(&f, LIMIT)?;
        if Some(&stamp(&f)?) != expected.as_ref() {
            return Err(Recovery);
        }
        Ok(b)
    };
    Ok(Images {
        before: item
            .existed
            .then(|| get("before", &item.before))
            .transpose()?,
        after: get("after", &item.after)?,
    })
}
impl Item {
    fn current(&self, s: &Snapshot, content: &Images) -> Result<Current> {
        if self.adapter != s.adapter
            || self.mode != s.mode
            || (s.device != self.device && (s.device.is_none() || s.device != self.created))
        {
            return Err(Recovery);
        }
        if s.data == content.before {
            return Ok(Current::Before);
        }
        if s.data.as_ref() == Some(&content.after) {
            return Ok(Current::After);
        }
        Err(Recovery)
    }
    fn parent(&self, store: &BluezStore) -> Result<(File, Option<File>)> {
        let a = store.adapter(self.pair.0)?;
        if id(&a)? != self.adapter {
            return Err(Recovery);
        }
        let d = child(&a, &bluez_mac(self.pair.1), true)?;
        if let Some(f) = &d {
            if Some(id(f)?) != self.device.or(self.created) {
                return Err(Recovery);
            }
        } else if self.device.is_some() {
            return Err(Recovery);
        }
        Ok((a, d))
    }
}
fn sync(dir: &File) -> Result<()> {
    dir.sync_all().map_err(|_| IO)
}
fn remove(dir: &File, name: &str, flags: AtFlags) -> Result<()> {
    at::unlinkat(dir, name, flags).map_err(|_| IO)?;
    sync(dir)
}
fn temp_name(j: &Journal, i: usize) -> String {
    format!(".bt-bond-sync-{}-{i}", j.txn)
}
fn cleanup_temp(dir: &File, name: &str) -> Result<()> {
    if child(dir, name, false)?.is_some() {
        remove(dir, name, AtFlags::empty())?
    }
    Ok(())
}
fn ensure_dir(j: &mut Journal, dir: &File, store: &BluezStore, i: usize) -> Result<File> {
    let (adapter, dev) = j.items[i].parent(store)?;
    if let Some(d) = dev {
        return Ok(d);
    }
    // Stage the directory first to bind its inode in the durable manifest
    // before the device name becomes visible.
    let tmp = temp_name(j, i);
    let d = mkdir(&adapter, &tmp)?;
    j.items[i].created = Some(id(&d)?);
    j.save(dir)?;
    at::renameat_with(
        &adapter,
        &tmp,
        &adapter,
        bluez_mac(j.items[i].pair.1),
        RenameFlags::NOREPLACE,
    )
    .map_err(|_| IO)?;
    sync(&adapter)?;
    Ok(d)
}
fn replace(
    dev: &File,
    tmp: &str,
    data: &[u8],
    mode: u32,
    new: bool,
    verify: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let f = write_file(dev, tmp, data, mode)?;
    verify()?;
    let staged = child(dev, tmp, false)?.ok_or(Recovery)?;
    if id(&staged)? != id(&f)? || files::read(&staged, LIMIT)?.as_slice() != data {
        return Err(Recovery);
    }
    fault("before_rename")?;
    let flags = if new {
        RenameFlags::NOREPLACE
    } else {
        RenameFlags::empty()
    };
    at::renameat_with(dev, tmp, dev, "info", flags).map_err(|_| IO)?;
    fault("after_rename")?;
    sync(dev)
}
fn verify_all(j: &Journal, dir: &File, store: &BluezStore, expect: Option<Current>) -> Result<()> {
    if id(&store.base)? != j.base {
        return Err(Recovery);
    }
    for (i, item) in j.items.iter().enumerate() {
        let check = (|| {
            let s = store.snapshot(item.pair)?;
            let state = item.current(&s, &images(dir, i, item)?)?;
            if expect.as_ref().is_some_and(|exp| *exp != state) {
                return Err(Recovery);
            }
            Ok(())
        })();
        if check.is_err() {
            warn(format!(
                "事务 {} 目标或备份不一致 {}",
                j.txn,
                store.path_for(item.pair).display()
            ));
            return Err(Recovery);
        }
    }
    Ok(())
}
fn restore_one(
    j: &Journal,
    dir: &File,
    store: &BluezStore,
    i: usize,
    ctl: &dyn Controller,
) -> Result<()> {
    let item = &j.items[i];
    let content = images(dir, i, item)?;
    let snapshot = store.snapshot(item.pair)?;
    let state = item.current(&snapshot, &content)?;
    let (adapter, dev) = item.parent(store)?;
    let temp = temp_name(j, i);
    ctl.stopped()?;
    if let Some(dev) = dev {
        cleanup_temp(&dev, &temp)?;
        if state == Current::After {
            let verify = || {
                ctl.stopped()?;
                if store.snapshot(item.pair)? != snapshot {
                    return Err(Recovery);
                }
                Ok(())
            };
            if let Some(bytes) = content.before {
                replace(&dev, &temp, &bytes, item.mode, false, verify)?;
            } else {
                verify()?;
                remove(&dev, "info", AtFlags::empty())?;
            }
        }
        sync(&dev)?;
        if item.device.is_none() && files::names(&dev)?.is_empty() {
            item.parent(store)?;
            remove(&adapter, &bluez_mac(item.pair.1), AtFlags::REMOVEDIR)?;
        }
    }
    if item.device.is_none()
        && let Some(tmp) = child(&adapter, &temp, true)?
    {
        if Some(id(&tmp)?) != item.created {
            return Err(Recovery);
        }
        remove(&adapter, &temp, AtFlags::REMOVEDIR)?;
    }
    sync(&adapter)
}
fn restore_files(
    j: &mut Journal,
    dir: &File,
    store: &BluezStore,
    ctl: &dyn Controller,
) -> Result<()> {
    verify_all(j, dir, store, None)?;
    j.phase = Phase::RollingBack;
    j.save(dir)?;
    for i in (0..j.items.len()).rev() {
        if restore_one(j, dir, store, i, ctl).is_err() {
            warn(format!(
                "待恢复 {}",
                store.path_for(j.items[i].pair).display()
            ));
            return Err(Recovery);
        }
    }
    verify_all(j, dir, store, Some(Current::Before))?;
    j.phase = Phase::RolledBack;
    j.save(dir)
}
fn apply(
    j: &mut Journal,
    dir: &File,
    store: &BluezStore,
    plan: &Plan,
    ctl: &dyn Controller,
) -> Result<()> {
    j.pause(dir, ctl)?;
    ctl.stopped()?;
    plan.check(store)?;
    for (i, w) in plan.writes.iter().enumerate() {
        fault("backup")?;
        if let Some(data) = &w.before.data {
            j.items[i].before = Some(stamp(&write_file(
                dir,
                &format!("{i}.before"),
                data,
                0o600,
            )?)?);
        }
        j.items[i].after = Some(stamp(&write_file(
            dir,
            &format!("{i}.after"),
            &w.after,
            0o600,
        )?)?);
    }
    sync(dir)?;
    j.phase = Phase::Prepared;
    j.save(dir)?;
    verify_all(j, dir, store, Some(Current::Before))?;
    j.phase = Phase::Applying;
    j.save(dir)?;
    for (i, w) in plan.writes.iter().enumerate() {
        ctl.stopped()?;
        if store.snapshot(w.pair)? != w.before {
            return Err(Recovery);
        }
        let dev = ensure_dir(j, dir, store, i)?;
        replace(
            &dev,
            &temp_name(j, i),
            &w.after,
            w.before.mode,
            w.before.data.is_none(),
            || {
                ctl.stopped()?;
                let mut now = store.snapshot(w.pair)?;
                if now.device != Some(id(&dev)?) {
                    return Err(Recovery);
                }
                if j.items[i].created.is_some() {
                    now.device = None
                }
                if now != w.before {
                    return Err(Recovery);
                }
                Ok(())
            },
        )?;
        fault("replaced")?;
    }
    ctl.stopped()?;
    verify_all(j, dir, store, Some(Current::After))?;
    for (pair, s) in &plan.unchanged {
        if store.snapshot(*pair)? != *s {
            return Err(Recovery);
        }
    }
    j.phase = Phase::Committed;
    j.save(dir)
}
fn abort(
    j: &mut Journal,
    dir: &File,
    store: &BluezStore,
    ctl: &dyn Controller,
    error: SyncError,
) -> Result<()> {
    if j.phase == Phase::Committed && matches!(error, Recovery) {
        // Manifest rename succeeded, but its directory fsync did not.
        // Recovery must first inspect the actual commit point on disk.
        return Err(Recovery);
    }
    if matches!(j.phase, Phase::Applying | Phase::Committed) {
        if restore_files(j, dir, store, ctl).is_err() {
            j.phase = Phase::RecoveryRequired;
            j.save(dir).map_err(|_| Recovery)?;
            return Err(Recovery);
        }
    } else {
        j.phase = Phase::RolledBack;
        j.save(dir).map_err(|_| Recovery)?;
    }
    j.finish(dir, ctl)?;
    Err(if matches!(error, Recovery) {
        Write("已中止并撤销变更")
    } else {
        error
    })
}
fn execute(plan: Plan, store: &BluezStore, home: &File, ctl: &dyn Controller) -> Result<TxnId> {
    let _lock = lock(home)?;
    check_pending(home, None)?;
    plan.check(store)?;
    let txn = TxnId::new()?;
    let mut j = Journal {
        txn: txn.clone(),
        path: store.path.clone(),
        base: id(&store.base)?,
        phase: Phase::Preparing,
        service: ctl.initial()?,
        items: plan
            .writes
            .iter()
            .map(|w| Item {
                pair: w.pair,
                adapter: w.before.adapter,
                device: w.before.device,
                created: None,
                existed: w.before.data.is_some(),
                mode: w.before.mode,
                before: None,
                after: None,
            })
            .collect(),
    };
    let tmp = format!(".init-{txn}");
    let dir = mkdir(home, &tmp)?;
    j.save(&dir)?;
    at::renameat_with(home, &tmp, home, &txn.0, RenameFlags::NOREPLACE).map_err(|_| IO)?;
    warn(format!("transaction={txn}"));
    sync(home).map_err(|_| Recovery)?;
    match apply(&mut j, &dir, store, &plan, ctl) {
        Ok(()) => j.finish(&dir, ctl)?,
        Err(e) => abort(&mut j, &dir, store, ctl, e)?,
    }
    Ok(txn)
}
pub fn commit(plan: Plan, store: &BluezStore) -> Result<Option<TxnId>> {
    files::require_root()?;
    plan.check(store)?;
    if plan.writes.is_empty() {
        return Ok(None);
    }
    service::supported(store.version.as_deref())?;
    crate::source::check_destination(&store.base)?;
    execute(plan, store, &home(true)?, &Systemd).map(Some)
}

fn resume_at(
    home: &File,
    txn: &TxnId,
    recover: bool,
    write: bool,
    ctl: &dyn Controller,
) -> Result<()> {
    let _lock = write.then(|| lock(home)).transpose()?;
    let (dir, mut j) = load(home, txn)?;
    report(format!(
        "transaction={txn} phase={:?} service_pending={} mode={}",
        j.phase,
        j.service.pending,
        if write { "commit" } else { "dry-run" }
    ));
    for item in &j.items {
        report(format!(
            "{}/{}/{}/info",
            j.path.display(),
            item.pair.0,
            item.pair.1
        ));
    }
    if recover && !j.pending() {
        return Ok(());
    }
    if !recover && (j.phase != Phase::Committed || j.service.pending) {
        return Err(if j.pending() {
            Recovery
        } else {
            Reject("只能回滚已提交的事务")
        });
    }
    if write {
        check_pending(home, Some(txn))?
    }
    // Preparing/Prepared cannot have modified a target. A committed journal
    // with pending service work must never cause an automatic file rollback.
    if recover
        && matches!(
            j.phase,
            Phase::Preparing | Phase::Prepared | Phase::Committed | Phase::RolledBack
        )
    {
        if !write {
            return Ok(());
        }
        if matches!(j.phase, Phase::Preparing | Phase::Prepared) {
            j.phase = Phase::RolledBack;
            j.save(&dir).map_err(|_| Recovery)?
        }
        return j.finish(&dir, ctl);
    }
    let store = BluezStore::open(&j.path, None).map_err(|_| Recovery)?;
    crate::source::check_destination(&store.base).map_err(|_| Recovery)?;
    verify_all(&j, &dir, &store, (!recover).then_some(Current::After))?;
    if !write {
        return Ok(());
    }
    if !recover {
        j.service = ctl.initial()?;
        j.save(&dir)?;
    }
    let prepare = j
        .pause(&dir, ctl)
        .and_then(|_| ctl.stopped())
        .and_then(|_| verify_all(&j, &dir, &store, (!recover).then_some(Current::After)));
    if let Err(e) = prepare {
        if recover {
            return Err(Recovery);
        }
        let finish = j.finish(&dir, ctl);
        if matches!(e, Recovery) {
            return Err(Recovery);
        }
        finish?;
        return Err(e);
    }
    if restore_files(&mut j, &dir, &store, ctl).is_err() {
        if j.phase == Phase::RollingBack {
            j.phase = Phase::RecoveryRequired;
            j.save(&dir).map_err(|_| Recovery)?;
        }
        return Err(Recovery);
    }
    j.finish(&dir, ctl)?;
    report(format!("rolled_back {txn}"));
    Ok(())
}
pub fn resume(txn: TxnId, recover: bool, write: bool) -> Result<()> {
    if write {
        files::require_root()?;
        service::supported(service::version().as_deref())?
    }
    warn(format!("transaction={txn}"));
    resume_at(&home(false)?, &txn, recover, write, &Systemd)
}

#[cfg(not(test))]
fn fault(_: &str) -> Result<()> {
    Ok(())
}
#[cfg(test)]
thread_local! {static FAULT:std::cell::Cell<&'static str>=const{std::cell::Cell::new("")};}
#[cfg(test)]
fn fault(name: &str) -> Result<()> {
    FAULT.with(|f| {
        if name == "replaced" && f.get() == "kill" {
            use rustix::process::{Signal, getpid, kill_process};
            kill_process(getpid(), Signal::KILL).unwrap();
        }
        if f.get() == name {
            f.set("");
            Err(IO)
        } else {
            Ok(())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bond::{Transport, parse_mac},
        cli::{ImportPolicy, Policy, Selector},
        hive::read_bonds,
        plan::build_plan,
        source::OpenedHive,
    };
    use std::{
        cell::Cell,
        fs,
        os::unix::{
            fs::{PermissionsExt, symlink},
            process::ExitStatusExt,
        },
        process::Command,
    };

    #[derive(Default)]
    struct Fake {
        paused: Cell<bool>,
        calls: Cell<usize>,
        fail: Cell<&'static str>,
        edit: Option<PathBuf>,
    }
    impl Controller for Fake {
        fn initial(&self) -> Result<State> {
            Ok(State {
                active: true,
                masked: false,
                pending: true,
                owned: None,
                boot: "test".into(),
            })
        }
        fn pause(&self, s: &mut State, save: &mut dyn FnMut(&State) -> Result<()>) -> Result<()> {
            self.calls.set(self.calls.get() + 1);
            save(s)?;
            if self.fail.get() == "stop" {
                return Err(Service("stop"));
            }
            self.paused.set(true);
            if let Some(path) = &self.edit {
                fs::write(path, b"external").unwrap()
            }
            Ok(())
        }
        fn stopped(&self) -> Result<()> {
            if self.paused.get() {
                Ok(())
            } else {
                Err(Service("still active"))
            }
        }
        fn restore(&self, _: &State) -> Result<()> {
            self.calls.set(self.calls.get() + 1);
            if matches!(self.fail.get(), "start" | "cleanup") {
                return Err(Service("start or unmask"));
            }
            self.paused.set(false);
            Ok(())
        }
    }
    const A: &str = "10:20:30:40:50:60";
    const P: &str = "22:33:44:55:66:77";
    const Q: &str = "22:33:44:55:66:88";
    const BEFORE:&[u8]=b"# keep\r\n[General]\r\nAlias=test\r\nSupportedTechnologies=BR/EDR;\r\n[LinkKey]\r\nKey=101112131415161718191A1B1C1D1E1F\r\nType=5\r\nPINLength=0\r\n";
    struct Lab {
        _guard: std::sync::RwLockReadGuard<'static, ()>,
        store: BluezStore,
        home: File,
    }
    fn private_dir(path: &Path) {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    impl Lab {
        fn new(path: &Path) -> Self {
            private_dir(&path.join("transactions"));
            private_dir(&path.join("bluez"));
            let a = path.join("bluez").join(A);
            private_dir(&a);
            for p in [P, Q, "12:34:56:78:90:AB"] {
                private_dir(&a.join(p));
                let f = a.join(p).join("info");
                fs::write(&f, BEFORE).unwrap();
                fs::set_permissions(f, fs::Permissions::from_mode(0o600)).unwrap();
            }
            Self::open(path)
        }
        fn open(path: &Path) -> Self {
            let store = BluezStore::open(&path.join("bluez"), Some("5.85".into())).unwrap();
            let home = File::open(path.join("transactions")).unwrap();
            Self {
                _guard: crate::TEST_SPAWN.read().unwrap(),
                store,
                home,
            }
        }
        fn file(&self, p: &str) -> PathBuf {
            self.store.path.join(A).join(p).join("info")
        }
        fn plan(&self, create: bool) -> Plan {
            let inv = read_bonds(
                &OpenedHive(File::open("tests/fixtures/SYSTEM").unwrap()),
                None,
            )
            .unwrap();
            let a = parse_mac(A).unwrap();
            let mut selector = Selector {
                adapter: Some(a),
                transport: Transport::Classic,
                create,
                ..Default::default()
            };
            let mut policies = ImportPolicy::new();
            for p in if create { vec![P] } else { vec![P, Q] } {
                let mut policy = Policy::default();
                policy.classic_type = Some(5);
                policy.pin_length = Some(0);
                let peer = parse_mac(p).unwrap();
                policies.insert((a, peer), policy);
                selector.device.push(peer);
            }
            build_plan(&inv, &self.store, &selector, &policies).unwrap()
        }
        fn apply(&self, ctl: &Fake) -> Result<TxnId> {
            execute(self.plan(false), &self.store, &self.home, ctl)
        }
        fn txn(&self) -> TxnId {
            files::names(&self.home)
                .unwrap()
                .iter()
                .find_map(|n| n.parse::<TxnId>().ok())
                .unwrap()
        }
        fn original(&self) {
            for p in [P, Q, "12:34:56:78:90:AB"] {
                assert!(fs::read(self.file(p)).unwrap() == BEFORE);
                assert_eq!(
                    fs::read_dir(self.file(p).parent().unwrap())
                        .unwrap()
                        .count(),
                    1
                )
            }
        }
    }

    #[test]
    fn guided_import_updates_verified_le_identity_and_rolls_back() {
        let mut inv = read_bonds(
            &OpenedHive(File::open("tests/fixtures/SYSTEM").unwrap()),
            None,
        )
        .unwrap();
        let peer = parse_mac("d234567890ab").unwrap();
        let le = inv
            .records
            .iter_mut()
            .find(|r| r.peer == peer)
            .unwrap()
            .le
            .as_mut()
            .unwrap();
        le.kind = None;
        let policies = ImportPolicy::new();
        let choices = crate::plan::choices(&inv, &policies).unwrap();
        let selected = &choices[3];
        assert_eq!(selected.pair.1, peer);
        let t = tempfile::tempdir().unwrap();
        let lab = Lab::new(t.path());
        let ctl = Fake::default();
        let file = lab.store.path_for(selected.pair);
        private_dir(file.parent().unwrap());
        let before = b"[General]\nName=existing\nAddressType=static\nSupportedTechnologies=LE;\n\
                       [IdentityResolvingKey]\nKey=0F0E0D0C0B0A09080706050403020100\n\
                       [LongTermKey]\nKey=101112131415161718191A1B1C1D1E1F\n\
                       Authenticated=1\nEncSize=16\nEDiv=4660\nRand=72623859790382856\n";
        fs::write(&file, before).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let plan =
            || crate::plan::desktop_plan(&inv, &lab.store, &policies, selected, false).unwrap();
        let id = execute(plan(), &lab.store, &lab.home, &ctl).unwrap();
        let expected = std::str::from_utf8(before).unwrap().replace(
            "101112131415161718191A1B1C1D1E1F",
            "000102030405060708090A0B0C0D0E0F",
        );
        assert!(fs::read(&file).unwrap() == expected.as_bytes());
        assert!(plan().writes.is_empty());
        resume_at(&lab.home, &id, false, true, &ctl).unwrap();
        assert!(fs::read(&file).unwrap() == before);
    }

    #[test]
    fn guided_import_creates_pairing_with_name_and_explicit_trust() {
        let inv = read_bonds(
            &OpenedHive(File::open("tests/fixtures/SYSTEM").unwrap()),
            None,
        )
        .unwrap();
        let policies = ImportPolicy::new();
        let choices = crate::plan::choices(&inv, &policies).unwrap();
        for (n, trust) in [(0, false), (1, true), (3, false)] {
            let t = tempfile::tempdir().unwrap();
            let lab = Lab::new(t.path());
            let c = Fake::default();
            let choice = &choices[n];
            let file = lab.store.path_for(choice.pair);
            if file.exists() {
                fs::remove_file(&file).unwrap();
                fs::remove_dir(file.parent().unwrap()).unwrap();
            }
            let plan =
                || crate::plan::desktop_plan(&inv, &lab.store, &policies, choice, trust).unwrap();
            let id = execute(plan(), &lab.store, &lab.home, &c).unwrap();
            let info = fs::read_to_string(&file).unwrap();
            assert!(info.contains(&format!("Name={}", choice.name)));
            assert_eq!(info.contains("Trusted=true"), trust);
            assert_eq!(info.contains("[LinkKey]"), n != 3);
            assert_eq!(info.contains("[LongTermKey]"), n != 1);
            if n == 3 {
                assert!(info.contains("AddressType=static"))
            }
            assert!(plan().writes.is_empty());
            resume_at(&lab.home, &id, false, true, &c).unwrap();
            assert!(!file.parent().unwrap().exists());
        }
    }

    #[test]
    fn batch_backups_noop_and_rollback() {
        let t = tempfile::tempdir().unwrap();
        let l = Lab::new(t.path());
        let c = Fake::default();
        let id = l.apply(&c).unwrap();
        let p = l.plan(false);
        p.valid().unwrap();
        assert!(p.writes.is_empty() && p.unchanged.len() == 2);
        assert!(fs::read(l.file("12:34:56:78:90:AB")).unwrap() == BEFORE);
        let (dir, j) = load(&l.home, &id).unwrap();
        assert!(j.phase == Phase::Committed && !j.pending());
        for name in files::names(&dir).unwrap() {
            let f = child(&dir, &name, false).unwrap().unwrap();
            assert_eq!(meta(&f).unwrap().mode() & 0o777, 0o600)
        }
        assert!(
            files::read(&child(&dir, "0.before", false).unwrap().unwrap(), LIMIT)
                .unwrap()
                .as_slice()
                == BEFORE
        );
        resume_at(&l.home, &id, false, false, &c).unwrap();
        assert_eq!(c.calls.get(), 2);
        resume_at(&l.home, &id, false, true, &c).unwrap();
        l.original();
        resume_at(&l.home, &id, true, true, &c).unwrap();
        assert_eq!(c.calls.get(), 4)
    }
    #[test]
    fn new_file_and_directory_rollback() {
        for existing in [false, true] {
            let t = tempfile::tempdir().unwrap();
            let l = Lab::new(t.path());
            let c = Fake::default();
            let file = l.file(P);
            let device = file.parent().unwrap();
            fs::remove_file(&file).unwrap();
            if !existing {
                fs::remove_dir(device).unwrap()
            }
            let id = execute(l.plan(true), &l.store, &l.home, &c).unwrap();
            assert!(file.is_file());
            resume_at(&l.home, &id, false, true, &c).unwrap();
            assert!(!file.exists());
            assert_eq!(device.exists(), existing)
        }
    }
    #[test]
    fn compensation_for_each_boundary() {
        for stage in [
            "backup",
            "fsync",
            "before_rename",
            "after_rename",
            "replaced",
        ] {
            let t = tempfile::tempdir().unwrap();
            let l = Lab::new(t.path());
            let c = Fake::default();
            FAULT.set(stage);
            assert!(matches!(l.apply(&c), Err(Write(_))), "{stage}");
            assert!(!c.paused.get());
            l.original();
            assert!(check_pending(&l.home, None).is_ok())
        }
    }
    #[test]
    fn service_failure_and_pending_gate() {
        for stage in ["stop", "start", "cleanup"] {
            let t = tempfile::tempdir().unwrap();
            let l = Lab::new(t.path());
            let c = Fake::default();
            c.fail.set(stage);
            assert!(matches!(l.apply(&c), Err(Service(_))));
            let id = l.txn();
            if stage == "stop" {
                l.original();
                continue;
            }
            assert!(matches!(l.apply(&c), Err(Recovery)));
            assert!(load(&l.home, &id).unwrap().1.phase == Phase::Committed);
            c.fail.set("");
            resume_at(&l.home, &id, true, true, &c).unwrap();
            assert!(!c.paused.get());
            assert!(l.plan(false).writes.is_empty());
            resume_at(&l.home, &id, false, true, &c).unwrap();
            l.original()
        }
    }
    #[test]
    fn external_write_after_stop_and_lock() {
        let t = tempfile::tempdir().unwrap();
        let l = Lab::new(t.path());
        let guard = lock(&l.home).unwrap();
        assert!(matches!(lock(&l.home), Err(Write(_))));
        drop(guard);
        let c = Fake {
            edit: Some(l.file(Q)),
            ..Default::default()
        };
        assert!(l.apply(&c).is_err());
        assert!(fs::read(l.file(Q)).unwrap() == b"external");
        assert!(fs::read(l.file(P)).unwrap() == BEFORE);
        assert!(!c.paused.get());
    }
    #[test]
    fn rollback_preflight_keeps_external_changes() {
        let t = tempfile::tempdir().unwrap();
        let l = Lab::new(t.path());
        let c = Fake::default();
        let id = l.apply(&c).unwrap();
        let data = fs::read(l.file(Q)).unwrap();
        fs::write(l.file(P), b"Counter=200").unwrap();
        assert!(matches!(
            resume_at(&l.home, &id, false, true, &c),
            Err(Recovery)
        ));
        assert!(fs::read(l.file(P)).unwrap() == b"Counter=200");
        assert!(fs::read(l.file(Q)).unwrap() == data);
        assert_eq!(c.calls.get(), 2)
    }
    #[test]
    fn reject_links_and_exposed_files() {
        let t = tempfile::tempdir().unwrap();
        let l = Lab::new(t.path());
        let f = l.file(P);
        let alias = t.path().join("link");
        fs::hard_link(&f, &alias).unwrap();
        assert!(l.plan(false).valid().is_err());
        fs::remove_file(&f).unwrap();
        symlink(&alias, &f).unwrap();
        assert!(l.plan(false).valid().is_err());
        fs::remove_file(&f).unwrap();
        fs::rename(alias, &f).unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(l.plan(false).valid().is_err());
    }
    #[test]
    fn interrupt_rollback_and_recover() {
        let t = tempfile::tempdir().unwrap();
        let l = Lab::new(t.path());
        let c = Fake::default();
        let id = l.apply(&c).unwrap();
        FAULT.set("after_rename");
        assert!(matches!(
            resume_at(&l.home, &id, false, true, &c),
            Err(Recovery)
        ));
        resume_at(&l.home, &id, true, true, &c).unwrap();
        l.original()
    }
    #[test]
    fn kill_mid_batch() {
        const ENV: &str = "BT_SYNTHETIC_CRASH_LAB";
        if let Some(path) = std::env::var_os(ENV) {
            let l = Lab::new(Path::new(&path));
            FAULT.set("kill");
            l.apply(&Fake::default()).unwrap();
            panic!("expected SIGKILL");
        }
        let t = tempfile::tempdir().unwrap();
        let spawn = crate::TEST_SPAWN.write().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "transaction::tests::kill_mid_batch"])
            .env(ENV, t.path())
            .spawn()
            .unwrap();
        drop(spawn);
        assert_eq!(child.wait().unwrap().signal(), Some(9));
        let l = Lab::open(t.path());
        assert!(fs::read(l.file(P)).unwrap() != BEFORE);
        assert!(fs::read(l.file(Q)).unwrap() == BEFORE);
        let id = l.txn();
        let c = Fake::default();
        resume_at(&l.home, &id, true, false, &c).unwrap();
        assert_eq!(c.calls.get(), 0);
        resume_at(&l.home, &id, true, true, &c).unwrap();
        l.original()
    }
}
