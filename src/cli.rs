use crate::{
    Result,
    SyncError::*,
    bond::*,
    files::{self, BluezStore, Pair},
    plan, quick, report, service,
    source::{self, SourceSpec},
    transaction::{self, TxnId},
};
use clap::{Args, Parser, Subcommand, error::ErrorKind};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

#[derive(Parser)]
#[command(
    name = "bt-bond-sync",
    version,
    about = "把 Windows 蓝牙设备添加到 Ubuntu",
    after_help = "快速开始（分区名和设备编号以实际输出为准）\n  sudo bt-bond-sync partitions\n  sudo bt-bond-sync devices nvme0n1p3\n  sudo bt-bond-sync add nvme0n1p3 1"
)]
struct Cli {
    #[arg(short,long,global=true,action=clap::ArgAction::Count)]
    verbose: u8,
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// 第一步  查找 Windows 系统分区
    Partitions,
    /// 第二步  列出 Windows 已配对设备及编号，自动临时只读挂载
    Devices {
        #[arg(value_name = "分区名")]
        source: PathBuf,
    },
    /// 第三步  确认后添加设备到 Ubuntu，并尝试连接
    #[command(alias = "import")]
    Add {
        #[arg(value_name = "分区名")]
        source: PathBuf,
        #[arg(value_name="设备编号",value_parser=clap::value_parser!(u32).range(1..))]
        number: u32,
        /// 允许该设备主动连接，仅对自己信任的设备使用
        #[arg(long)]
        trust: bool,
        /// 只预览，不更改 Ubuntu 或尝试连接
        #[arg(long)]
        dry_run: bool,
        #[arg(long, requires = "dry_run", value_name = "DIR")]
        bluez_dir: Option<PathBuf>,
    },
    /// 列出块设备和实际挂载，不挂载分区
    Discover,
    /// 读取脱敏的 Windows 配对清单
    Inspect {
        #[command(flatten)]
        source: SourceArgs,
        #[arg(long, requires = "partition")]
        mount: bool,
        /// 身份字段不全时只读核对本地配对，默认为 /var/lib/bluetooth
        #[arg(long, value_name = "DIR")]
        bluez_dir: Option<PathBuf>,
    },
    /// 只读预览
    Plan(Preview),
    /// 预览或提交，默认预览
    Apply {
        #[command(flatten)]
        preview: Preview,
        #[command(flatten)]
        mode: Mode,
        #[arg(long,requires_all=["partition","commit"])]
        mount: bool,
    },
    /// 恢复已提交事务的原文件
    Rollback(Txn),
    /// 处理未完成写入或服务恢复
    Recover(Txn),
}
#[derive(Args)]
struct Mode {
    #[arg(long, conflicts_with = "commit")]
    dry_run: bool,
    #[arg(long)]
    commit: bool,
}
#[derive(Args)]
struct Txn {
    txn_id: TxnId,
    #[command(flatten)]
    mode: Mode,
}
#[derive(Args, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceArgs {
    #[arg(long,value_name="DIR",conflicts_with_all=["partition","hive"])]
    windows_root: Option<PathBuf>,
    #[arg(long, value_name = "DEV", conflicts_with = "hive")]
    partition: Option<PathBuf>,
    #[arg(long, value_name = "FILE")]
    hive: Option<PathBuf>,
    #[arg(long,value_parser=clap::value_parser!(u16).range(1..=999))]
    control_set: Option<u16>,
}
impl SourceArgs {
    fn spec(&self) -> Result<SourceSpec> {
        if self.control_set.is_some_and(|n| !(1..=999).contains(&n)) {
            return Err(Usage("ControlSet 范围应为 1–999"));
        }
        match (&self.windows_root, &self.partition, &self.hive) {
            (Some(p), None, None) => Ok(SourceSpec::MountPoint(p.clone())),
            (None, Some(p), None) => Ok(SourceSpec::Partition(p.clone())),
            (None, None, Some(p)) => Ok(SourceSpec::Snapshot(p.clone())),
            (None, None, None) => Ok(SourceSpec::Auto),
            _ => Err(Usage("Windows 来源互斥")),
        }
    }
    fn load(&self, cfg: &Config, mount: bool) -> Result<BondInventory> {
        let mut spec = self.spec()?;
        let mut set = self.control_set;
        if matches!(spec, SourceSpec::Auto) {
            spec = cfg.source.spec()?;
            set = set.or(cfg.source.control_set)
        }
        source::load(&spec, mount, set)
    }
}

#[derive(Args)]
struct Preview {
    #[command(flatten)]
    source: SourceArgs,
    #[arg(long, value_name = "DIR")]
    bluez_dir: Option<PathBuf>,
    #[command(flatten)]
    pub selector: Selector,
}
#[derive(Args, Default)]
pub struct Selector {
    #[arg(long)]
    pub adapter: Option<Mac>,
    #[arg(long, required_unless_present = "all", conflicts_with = "all")]
    pub device: Vec<Mac>,
    #[arg(long)]
    pub all: bool,
    #[arg(long,value_enum,default_value_t=Transport::Auto)]
    pub transport: Transport,
    #[arg(long, requires = "adapter", conflicts_with = "all")]
    pub create: bool,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    source: SourceArgs,
    bluez_dir: Option<PathBuf>,
    #[serde(default)]
    device: Vec<DeviceConfig>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceConfig {
    adapter: String,
    peer: String,
    #[serde(flatten)]
    policy: Policy,
}
#[derive(Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub windows_le_subkey: Option<String>,
    pub identity_type: Option<Identity>,
    pub irk_order: Option<IrkOrder>,
    pub le_role: Option<Role>,
    pub le_auth: Option<u8>,
    pub classic_type: Option<u8>,
    pub pin_length: Option<u8>,
    #[serde(default)]
    pub reuse_classic_metadata: bool,
    #[serde(default)]
    pub allow_encryption_only: bool,
    evidence: Option<String>,
}
pub type ImportPolicy = BTreeMap<Pair, Policy>;

fn config(path: Option<PathBuf>) -> Result<(Config, ImportPolicy)> {
    let invalid = Usage("配置无效、重复、冲突或缺少 evidence");
    let mut cfg = if let Some(p) = path {
        let f = files::open_path(&p, false, true, invalid)
            .map_err(|e| if matches!(e, Permission) { e } else { invalid })?;
        if !files::meta(&f)?.is_file() {
            return Err(invalid);
        }
        let data = files::read(&f, files::LIMIT).map_err(|_| invalid)?;
        toml::from_str::<Config>(std::str::from_utf8(&data).map_err(|_| invalid)?)
            .map_err(|_| invalid)?
    } else {
        Config::default()
    };
    cfg.source.spec()?;
    let mut policies = BTreeMap::new();
    let mut aliases = BTreeSet::new();
    for device in cfg.device.drain(..) {
        let pair = (parse_mac(&device.adapter)?, parse_mac(&device.peer)?);
        let p = device.policy;
        if p.classic_type.is_some_and(|t| t > 8 || t == 3)
            || p.pin_length.is_some_and(|n| n > 16)
            || p.le_auth.is_some_and(|n| n > 3)
            || p.classic_type.is_some() != p.pin_length.is_some()
            || p.reuse_classic_metadata && p.classic_type.is_some()
            || p.identity_type.is_some() != p.windows_le_subkey.is_some()
            || (p.irk_order.is_some()
                || p.le_auth.is_some()
                || p.le_role.is_some()
                || p.classic_type.is_some()
                || p.identity_type.is_some()
                || p.reuse_classic_metadata)
                && p.evidence.as_ref().is_none_or(|s| s.trim().is_empty())
        {
            return Err(invalid);
        }
        if let Some(k) = p.identity_type {
            k.check(pair.1).map_err(|_| invalid)?
        }
        if let Some(sub) = &p.windows_le_subkey
            && !aliases.insert((pair.0, parse_mac(sub)?))
        {
            return Err(invalid);
        }
        if policies.insert(pair, p).is_some() {
            return Err(invalid);
        }
    }
    Ok((cfg, policies))
}
fn preview(
    p: Preview,
    cfg: &Config,
    policies: &ImportPolicy,
    mount: bool,
    commit: bool,
) -> Result<()> {
    let s = &p.selector;
    if s.create && s.device.len() != 1
        || s.device.iter().collect::<BTreeSet<_>>().len() != s.device.len()
    {
        return Err(Usage("设备重复或 --create 未指定唯一设备"));
    }
    if commit {
        files::require_root()?
    }
    let inv = p.source.load(cfg, mount)?;
    let path = p
        .bluez_dir
        .as_ref()
        .or(cfg.bluez_dir.as_ref())
        .map_or(std::path::Path::new("/var/lib/bluetooth"), |p| p.as_path());
    let store = BluezStore::open(path, service::version())?;
    let plan = plan::build_plan(&inv, &store, s, policies)?;
    plan.show(&store);
    plan.valid()?;
    if commit {
        match transaction::commit(plan, &store)? {
            Some(id) => report(format!("committed {id}")),
            None => report("无变化，无需维护"),
        }
    }
    Ok(())
}

pub fn run() -> Result<()> {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) => {
            report(e);
            return Ok(());
        }
        Err(e) if e.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            report(e);
            return Err(Usage("请先运行 sudo bt-bond-sync partitions"));
        }
        Err(_) => {
            return Err(Usage(
                "请检查参数，用 --help 查看用法。添加设备示例：sudo bt-bond-sync add nvme0n1p3 1",
            ));
        }
    };
    if cli.verbose > 2 {
        return Err(Usage("-v 最多两级"));
    }
    let (cfg, policies) = config(cli.config)?;
    if cli.verbose > 0 {
        crate::warn(format!(
            "bluetoothd={}，逐设备配置数={}",
            service::version().as_deref().unwrap_or("unknown"),
            policies.len()
        ))
    }
    match cli.command {
        Action::Partitions => source::partitions(),
        Action::Devices { source } => quick::devices(&source, &policies),
        Action::Add {
            source,
            number,
            trust,
            dry_run,
            bluez_dir,
        } => quick::add(
            &source,
            number,
            trust,
            dry_run,
            bluez_dir.as_deref(),
            &policies,
        ),
        Action::Discover => source::discover(),
        Action::Inspect {
            source,
            mount,
            bluez_dir,
        } => plan::inspect(
            &source.load(&cfg, mount)?,
            &policies,
            bluez_dir
                .as_deref()
                .or(cfg.bluez_dir.as_deref())
                .unwrap_or(std::path::Path::new("/var/lib/bluetooth")),
        ),
        Action::Plan(p) => preview(p, &cfg, &policies, false, false),
        Action::Apply {
            preview: p,
            mode,
            mount,
        } => preview(p, &cfg, &policies, mount, mode.commit),
        Action::Rollback(t) => transaction::resume(t.txn_id, false, t.mode.commit),
        Action::Recover(t) => transaction::resume(t.txn_id, true, t.mode.commit),
    }
}
