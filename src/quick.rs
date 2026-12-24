//! The three-command path is deliberately single device. No saved selection
//! or secret file is passed between invocations.
use crate::{
    Result,
    SyncError::*,
    bond::*,
    cli::ImportPolicy,
    files::{self, BluezStore, Pair},
    plan::{self, Choice},
    report, service,
    source::{self, SourceSpec},
    transaction, warn,
};
use std::{
    io::{self, BufRead, Write},
    path::Path,
    time::Duration,
};
const STORE: &str = "/var/lib/bluetooth";
const MISSING: &str =
    "请在 Ubuntu 设置中打开蓝牙，并使用在 Windows 配对时的同一块蓝牙适配器，然后重试。";
pub fn invocation() -> String {
    std::env::args_os()
        .next()
        .and_then(|s| s.into_string().ok())
        .filter(|s| {
            !s.starts_with('-')
                && s.ends_with("/bt-bond-sync")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
        })
        .unwrap_or_else(|| "bt-bond-sync".into())
}
fn load(input: &Path) -> Result<BondInventory> {
    // A short block name is equivalent to /dev/NAME. A hive copy must
    // have an explicit path to avoid accidental lookup in the current dir.
    let spec = if input.starts_with("/dev") {
        SourceSpec::Partition(input.to_owned())
    } else if input.components().count() == 1 && input.file_name().is_some() {
        SourceSpec::Partition(Path::new("/dev").join(input))
    } else if input.is_dir() {
        SourceSpec::MountPoint(input.to_owned())
    } else {
        SourceSpec::Snapshot(input.to_owned())
    };
    source::load_for_desktop(&spec)
}
fn explain(error: crate::SyncError) -> &'static str {
    match error {
        Reject("多个 LTK 别名内容或类型冲突" | "IRK-only 影子身份冲突") => {
            "Windows 有多份互相冲突的配对，请先在 Windows 中重新配对"
        }
        Reject("缺 Address，需要已有同类型身份或独立配置证据" | "缺少身份类型证据") => {
            "无法确认设备身份，请先在 Ubuntu 配对一次，再回 Windows 配对并完整关机"
        }
        Reject("缺少已核实的 le_auth，MITM 请求不能证明认证") => {
            "无法确认新配对的安全级别，已保留 Ubuntu 原配对"
        }
        Reject("签名键冲突或换钥时签名键未确认，保留计数") => {
            "两边的签名信息不一致，已保留原配对"
        }
        Reject("缺少独立的 irk_order 证据" | "irk_order 与已有 IRK 证据冲突") => {
            "两边的隐私地址记录不一致，无法安全确认身份"
        }
        Reject("BLE 必填字段缺失") => "Windows 配对记录不完整，请在 Windows 重新配对",
        Reject(s) => s,
        _ => "配对信息不可用",
    }
}
fn label(n: usize, c: &Choice, multiple: bool) -> String {
    let mut text = format!("{n}.  {}    {}", c.name, c.transport);
    if !c.name.contains(&c.pair.1.to_string()) {
        text.push_str(&format!("    {}", c.pair.1))
    }
    if multiple {
        text.push_str(&format!("    适配器 {}", c.pair.0))
    }
    text
}
pub fn devices(input: &Path, policies: &ImportPolicy) -> Result<()> {
    let inv = load(input)?;
    let choices = plan::choices(&inv, policies)?;
    if choices.is_empty() {
        report("未找到配对设备。请先在 Windows 中配对并完整关机。");
        return Ok(());
    }
    let store = BluezStore::open(Path::new(STORE), None).ok();
    report(format!("Windows 已配对设备（{} 台）", choices.len()));
    let mut first = None;
    for (index, c) in choices.iter().enumerate() {
        let n = index + 1;
        let status = if let Some(e) = c.problem {
            format!("暂不可添加（{}）", explain(e))
        } else if store
            .as_ref()
            .is_some_and(|s| matches!(s.adapter(c.pair.0), Err(files::NO_ADAPTER)))
        {
            "Ubuntu 中未找到对应适配器".into()
        } else {
            first.get_or_insert(n);
            String::new()
        };
        report(format!("{}  {status}", label(n, c, inv.adapters.len() > 1)).trim_end());
    }
    if let Some(n) = first {
        let src = input.to_string_lossy();
        if src
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
            && !src.starts_with('-')
        {
            report(format!(
                "例如添加第 {n} 台    sudo {} add {src} {n}",
                invocation()
            ));
        } else {
            report("下一步   sudo bt-bond-sync add 分区名 设备编号")
        }
    } else {
        warn("没有可直接添加的设备，请检查上面的提示。")
    }
    Ok(())
}

fn confirmed(reader: impl io::BufRead) -> bool {
    let mut answer = String::new();
    io::Read::take(reader, 32)
        .read_line(&mut answer)
        .is_ok_and(|len| {
            len > 0
                && len < 32
                && matches!(
                    answer.trim().to_ascii_lowercase().as_str(),
                    "y" | "yes" | "是"
                )
        })
}

pub fn add(
    input: &Path,
    number: u32,
    trust: bool,
    dry_run: bool,
    bluez_dir: Option<&Path>,
    policies: &ImportPolicy,
) -> Result<()> {
    if !dry_run {
        files::require_root()?;
        if bluez_dir.is_some() {
            return Err(Usage("添加到 Ubuntu 时不能指定其他存储目录"));
        }
    }
    let inv = load(input)?;
    let choices = plan::choices(&inv, policies)?;
    let n = number as usize;
    let choice = n
        .checked_sub(1)
        .and_then(|i| choices.get(i))
        .ok_or(Usage("没有这个编号，请用 devices 重新查看设备列表"))?;
    report(format!(
        "已选择  {}",
        label(n, choice, inv.adapters.len() > 1)
    ));
    if let Some(e) = choice.problem {
        return Err(Reject(explain(e)));
    }
    let store = BluezStore::open(bluez_dir.unwrap_or(Path::new(STORE)), service::version())
        .inspect_err(|_| warn(MISSING))?;
    let plan = plan::desktop_plan(&inv, &store, policies, choice, trust).map_err(|e| match e {
        files::NO_ADAPTER => Reject(MISSING),
        Reject(_) => Reject(explain(e)),
        other => other,
    })?;
    let action = match plan.writes.first() {
        Some(w) if w.before.data.is_none() => "在 Ubuntu 中新增配对",
        Some(_) => "更新 Ubuntu 中的配对",
        None => "配对信息已一致，无需写入",
    };
    report(action);
    if trust {
        report("将信任此设备，允许它主动连接。")
    }
    if dry_run {
        report("仅预览，未修改 Ubuntu 或发起连接。");
        return Ok(());
    }
    if !plan.writes.is_empty() {
        service::supported(store.version.as_deref())?;
        report("将自动备份。蓝牙会短暂断开，请准备备用输入设备。");
    }
    let mut output = io::stderr().lock();
    write!(output, "确认以上设置并尝试连接？[y/N] ")
        .and_then(|_| output.flush())
        .map_err(|_| Usage("无法显示确认提示"))?;
    drop(output);
    if !confirmed(io::stdin().lock()) {
        report("已取消，未做更改。");
        return Ok(());
    }
    if let Some(id) = transaction::commit(plan, &store)? {
        report(format!(
            "配对已保存。需要撤销时运行 sudo {} rollback {id} --commit",
            invocation()
        ));
    }
    report("正在检查 Ubuntu 蓝牙服务并尝试连接…");
    match connect(choice.pair, &BluezBus)? {
        Connection::Online => report(format!(
            "已连接 {}。可以在 Ubuntu「设置 → 蓝牙」中管理此设备。",
            choice.name
        )),
        Connection::Offline => report(format!(
            "Ubuntu 已识别配对 {}，当前未连接。请唤醒设备，在「设置 → 蓝牙」中选择它并点“连接”。",
            choice.name
        )),
    }
    Ok(())
}

// Verify the actual adapter and Device1 published by bluetoothd, even on a
// multi-controller host. Never call Pair, RemoveDevice or change radio power.
trait Bus {
    fn run(&self, args: &[&str]) -> Option<String>;
    fn wait(&self) {
        std::thread::sleep(Duration::from_millis(400))
    }
}
struct BluezBus;
impl Bus for BluezBus {
    fn run(&self, args: &[&str]) -> Option<String> {
        let out = source::command("/usr/bin/busctl")
            .args([
                "--system",
                "--no-pager",
                "--auto-start=no",
                "--allow-interactive-authorization=no",
                "--timeout=10s",
            ])
            .args(args)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8(out.stdout).ok()?.trim().into())
    }
}
fn adapter(bus: &impl Bus, mac: Mac) -> Option<String> {
    let tree = bus.run(&["--list", "tree", "org.bluez"])?;
    for path in tree.lines() {
        let Some(num) = path.strip_prefix("/org/bluez/hci") else {
            continue;
        };
        if num.is_empty() || !num.bytes().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let value = bus.run(&[
            "get-property",
            "org.bluez",
            path,
            "org.bluez.Adapter1",
            "Address",
        ]);
        if value.is_some_and(|s| s.eq_ignore_ascii_case(&format!("s \"{mac}\""))) {
            return Some(path.into());
        }
    }
    None
}
fn property(bus: &impl Bus, path: &str, prop: &str) -> Option<bool> {
    match bus
        .run(&["get-property", "org.bluez", path, "org.bluez.Device1", prop])?
        .as_str()
    {
        "b true" => Some(true),
        "b false" => Some(false),
        _ => None,
    }
}
#[derive(PartialEq, Eq, Debug)]
enum Connection {
    Online,
    Offline,
}
fn connect((controller, peer): Pair, bus: &impl Bus) -> Result<Connection> {
    for i in 0..8 {
        if i > 0 {
            bus.wait()
        }
        let Some(hci) = adapter(bus, controller) else {
            continue;
        };
        let device = format!("{hci}/dev_{}", bluez_mac(peer).replace(':', "_"));
        if property(bus, &device, "Paired") != Some(true)
            || property(bus, &device, "Bonded") == Some(false)
        {
            continue;
        }
        if property(bus, &device, "Blocked") == Some(true) {
            return Err(Service("设备被阻止，请先在 Ubuntu 蓝牙设置中解除阻止"));
        }
        if property(bus, &device, "Connected") != Some(true) {
            bus.run(&["call", "org.bluez", &device, "org.bluez.Device1", "Connect"]);
        }
        return match property(bus, &device, "Connected") {
            Some(true) => Ok(Connection::Online),
            Some(false) => Ok(Connection::Offline),
            None => Err(Service(
                "Ubuntu 已识别配对，但无法确认当前连接状态，请查看「设置 → 蓝牙」",
            )),
        };
    }
    Err(Service(
        "配对文件已就绪，但未确认 Ubuntu 已加载设备。请打开「设置 → 蓝牙」，检查蓝牙开关和适配器。",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn require_explicit_confirmation() {
        for answer in [
            "",
            "n\n",
            "\n",
            "no",
            "y no",
            "sure",
            "yes                              ",
        ] {
            assert!(!confirmed(answer.as_bytes()))
        }
        for answer in ["Y\n", "是\n", "yes\n"] {
            assert!(confirmed(answer.as_bytes()))
        }
    }

    #[derive(Default)]
    struct Mock {
        absent: bool,
        blocked: bool,
        unpaired: bool,
        offline: bool,
        connected: Cell<bool>,
        calls: Cell<usize>,
    }
    impl Bus for Mock {
        fn wait(&self) {}
        fn run(&self, args: &[&str]) -> Option<String> {
            const DEVICE: &str = "/org/bluez/hci2/dev_22_33_44_55_66_77";
            let response = match args {
                ["--list", "tree", "org.bluez"] => {
                    "/org/bluez/hci0\n/org/bluez/hci0/dev_22_33_44_55_66_77\n/org/bluez/hci2"
                }
                [
                    "get-property",
                    "org.bluez",
                    "/org/bluez/hci0",
                    "org.bluez.Adapter1",
                    "Address",
                ] => "s \"10:20:30:40:50:61\"",
                [
                    "get-property",
                    "org.bluez",
                    "/org/bluez/hci2",
                    "org.bluez.Adapter1",
                    "Address",
                ] => "s \"10:20:30:40:50:60\"",
                [
                    "get-property",
                    "org.bluez",
                    DEVICE,
                    "org.bluez.Device1",
                    prop,
                ] => {
                    if self.absent {
                        return None;
                    }
                    let value = match *prop {
                        "Paired" => !self.unpaired,
                        "Bonded" => true,
                        "Connected" => self.connected.get(),
                        "Blocked" => self.blocked,
                        _ => panic!("unexpected property"),
                    };
                    if value { "b true" } else { "b false" }
                }
                ["call", "org.bluez", DEVICE, "org.bluez.Device1", "Connect"] => {
                    self.calls.set(self.calls.get() + 1);
                    if self.offline {
                        return None;
                    }
                    self.connected.set(true);
                    ""
                }
                _ => panic!("unexpected bus action"),
            };
            Some(response.into())
        }
    }
    fn pair() -> Pair {
        (
            parse_mac("102030405060").unwrap(),
            parse_mac("223344556677").unwrap(),
        )
    }
    #[test]
    fn connect_uses_matched_adapter_and_checks_actual_state() {
        let bus = Mock::default();
        assert_eq!(connect(pair(), &bus), Ok(Connection::Online));
        assert_eq!(connect(pair(), &bus), Ok(Connection::Online));
        assert_eq!(bus.calls.get(), 1);
        let offline = Mock {
            offline: true,
            ..Default::default()
        };
        assert_eq!(connect(pair(), &offline), Ok(Connection::Offline));
    }
    #[test]
    fn never_connect_unloaded_unpaired_or_blocked_device() {
        for bus in [
            Mock {
                absent: true,
                ..Default::default()
            },
            Mock {
                unpaired: true,
                ..Default::default()
            },
            Mock {
                blocked: true,
                ..Default::default()
            },
        ] {
            assert!(matches!(connect(pair(), &bus), Err(Service(_))));
            assert_eq!(bus.calls.get(), 0)
        }
    }
}
