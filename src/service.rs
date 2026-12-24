use crate::{
    Result,
    SyncError::{self, *},
    files::{self, Id},
    source::command,
    warn,
};
use rustix::fs::{self as at, AtFlags, RenameFlags};
use serde::{Deserialize, Serialize};
use std::{fs, os::unix::fs::MetadataExt, path::Path};

const UNIT: &str = "bluetooth.service";
const FAILED: SyncError = Service("无法确认 bluetooth.service 状态或运行时屏蔽归属");
pub fn version() -> Option<String> {
    for path in [
        "/usr/libexec/bluetooth/bluetoothd",
        "/usr/lib/bluetooth/bluetoothd",
        "/usr/sbin/bluetoothd",
    ] {
        if !Path::new(path).is_file() {
            continue;
        }
        let out = command(path).arg("--version").output().ok()?;
        let v = std::str::from_utf8(&out.stdout).ok()?.trim();
        if out.status.success()
            && v.len() <= 16
            && v.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        {
            return Some(v.to_owned());
        }
    }
    None
}
pub fn supported(v: Option<&str>) -> Result<()> {
    if !matches!(v, Some("5.55" | "5.64" | "5.72" | "5.83" | "5.85" | "5.88")) {
        return Err(Reject("未验证的 bluetoothd 版本"));
    }
    Ok(())
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub active: bool,
    pub masked: bool,
    pub pending: bool,
    pub owned: Option<Id>,
    pub boot: String,
}
pub trait Controller {
    fn initial(&self) -> Result<State>;
    fn pause(&self, state: &mut State, save: &mut dyn FnMut(&State) -> Result<()>) -> Result<()>;
    fn stopped(&self) -> Result<()>;
    fn restore(&self, state: &State) -> Result<()>;
}
pub struct Systemd;
fn ctl(args: &[&str]) -> Result<String> {
    let out = command("/usr/bin/systemctl")
        .arg("--no-ask-password")
        .args(args)
        .output()
        .map_err(|_| FAILED)?;
    if !out.status.success() {
        return Err(FAILED);
    }
    Ok(String::from_utf8(out.stdout)
        .map_err(|_| FAILED)?
        .trim()
        .into())
}
fn status() -> Result<(bool, bool)> {
    unit_status(false)
}
fn unit_status(restarting: bool) -> Result<(bool, bool)> {
    let text = ctl(&["show", "-p", "ActiveState", "-p", "LoadState", UNIT])?;
    let mut active = None;
    let mut masked = None;
    for s in text.lines() {
        match s {
            "ActiveState=active" => active = Some(true),
            "ActiveState=inactive" => active = Some(false),
            "ActiveState=failed" if restarting => active = Some(false),
            "LoadState=loaded" => masked = Some(false),
            "LoadState=masked" => masked = Some(true),
            _ => return Err(FAILED),
        }
    }
    Ok((active.ok_or(FAILED)?, masked.ok_or(FAILED)?))
}
fn boot() -> Result<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id").map_err(|_| FAILED)
}
const RUNTIME: &str = "/run/systemd/system";
fn mask_id(name: &str) -> Result<Option<Id>> {
    let path = Path::new(RUNTIME).join(name);
    match fs::symlink_metadata(&path) {
        Ok(m)
            if m.uid() == 0
                && m.file_type().is_symlink()
                && fs::read_link(path).map_err(|_| FAILED)? == Path::new("/dev/null") =>
        {
            Ok(Some(Id(m.dev(), m.ino())))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(FAILED),
    }
}
impl Controller for Systemd {
    fn initial(&self) -> Result<State> {
        let (active, masked) = status()?;
        if active && masked {
            return Err(Service("服务已被屏蔽且仍在运行，无法安全恢复"));
        }
        Ok(State {
            active,
            masked,
            pending: true,
            owned: None,
            boot: boot()?,
        })
    }
    fn pause(&self, s: &mut State, save: &mut dyn FnMut(&State) -> Result<()>) -> Result<()> {
        let boot = boot()?;
        if s.boot != boot {
            s.owned = None;
            s.boot = boot;
        }
        let (_, masked) = status()?;
        if !masked {
            if s.masked {
                return Err(FAILED);
            }
            let dir = files::open_path(Path::new(RUNTIME), true, true, FAILED)?;
            if mask_id(UNIT)?.is_none() {
                // Publish the runtime /dev/null mask only after its inode is
                // durable in the journal. Never unmask another administrator's unit.
                let temp = format!(".bt-bond-sync-{}", crate::transaction::TxnId::new()?);
                at::symlinkat("/dev/null", &dir, &temp).map_err(|_| FAILED)?;
                let publish = (|| {
                    s.owned = Some(mask_id(&temp)?.ok_or(FAILED)?);
                    save(s)?;
                    at::renameat_with(&dir, &temp, &dir, UNIT, RenameFlags::NOREPLACE)
                        .map_err(|_| FAILED)
                })();
                if publish.is_err() {
                    at::unlinkat(&dir, &temp, AtFlags::empty()).map_err(|_| FAILED)?
                }
                publish?;
            } else if mask_id(UNIT)? != s.owned {
                return Err(FAILED);
            }
            ctl(&["daemon-reload"])?;
        }
        let (active, masked) = status()?;
        if !masked {
            return Err(FAILED);
        }
        if active {
            ctl(&["stop", UNIT])?;
        }
        self.stopped()
    }
    fn stopped(&self) -> Result<()> {
        if status()? != (false, true) {
            return Err(FAILED);
        }
        // A manually started daemon is outside systemd's unit state.
        for entry in fs::read_dir("/proc").map_err(|_| FAILED)? {
            let entry = entry.map_err(|_| FAILED)?;
            if entry
                .file_name()
                .as_encoded_bytes()
                .iter()
                .all(u8::is_ascii_digit)
            {
                match fs::read(entry.path().join("comm")) {
                    Ok(name) if name == b"bluetoothd\n" => {
                        return Err(Service("另有 bluetoothd 进程正在运行"));
                    }
                    Err(e)
                        if e.kind() != std::io::ErrorKind::NotFound
                            && e.raw_os_error() != Some(rustix::io::Errno::SRCH.raw_os_error()) =>
                    {
                        return Err(FAILED);
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
    fn restore(&self, s: &State) -> Result<()> {
        if let Some(owned) = s.owned
            && s.boot == boot()?
        {
            let dir = files::open_path(Path::new(RUNTIME), true, true, FAILED)?;
            if let Some(now) = mask_id(UNIT)? {
                if now != owned {
                    return Err(FAILED);
                }
                at::unlinkat(&dir, UNIT, AtFlags::empty()).map_err(|_| FAILED)?;
            }
            ctl(&["daemon-reload"])?;
        }
        let (active, masked) = unit_status(s.active)?;
        if masked != s.masked {
            return Err(FAILED);
        }
        if s.active && !active {
            ctl(&["start", UNIT])?;
        }
        if !s.active {
            warn("原服务 inactive，后续启动 bluetooth.service 后加载")
        }
        if status()? != (s.active, s.masked) {
            return Err(FAILED);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_allowlist() {
        for s in ["5.55", "5.64", "5.72", "5.83", "5.85", "5.88"] {
            assert!(supported(Some(s)).is_ok())
        }
        for v in [None, Some("5.89"), Some("5.85-custom")] {
            assert!(supported(v).is_err())
        }
    }
}
