use crate::{
    Result,
    SyncError::{self, *},
    bluez::{Comparison, Ini, LeEvidence},
    bond::*,
    cli::{ImportPolicy, Policy, Selector},
    files::{BluezStore, Bytes, Pair, Snapshot},
    report, warn,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Default)]
struct Candidates<'a> {
    classic: Vec<&'a Key16>,
    le: Vec<&'a WinLeBond>,
    bad: Vec<&'a RejectedRecord>,
    conflict: bool,
}
type Groups<'a> = BTreeMap<Pair, Candidates<'a>>;
fn group<'a>(
    inv: &'a BondInventory,
    policies: &ImportPolicy,
    transport: Transport,
) -> Result<Groups<'a>> {
    let mut aliases = BTreeMap::new();
    for (&(adapter, peer), p) in policies {
        if let Some(sub) = &p.windows_le_subkey {
            aliases.insert((adapter, parse_mac(sub)?), peer);
        }
    }
    let mut groups = Groups::new();
    for r in &inv.records {
        if let Some(key) = &r.classic
            && transport.includes(Transport::Classic)
        {
            groups
                .entry((r.adapter, r.peer))
                .or_default()
                .classic
                .push(key)
        }
        if let Some(le) = &r.le
            && transport.includes(Transport::Le)
        {
            let peer = aliases
                .get(&(r.adapter, le.subkey))
                .copied()
                .unwrap_or(r.peer);
            if peer != r.peer && le.address.is_some() {
                groups.entry((r.adapter, r.peer)).or_default().conflict = true;
                groups.entry((r.adapter, peer)).or_default().conflict = true;
            }
            groups.entry((r.adapter, peer)).or_default().le.push(le);
        }
    }
    for bad in &inv.rejected {
        if !transport.includes(bad.transport) {
            continue;
        }
        let peer = bad
            .subkey
            .and_then(|s| aliases.get(&(bad.adapter, s)))
            .copied()
            .unwrap_or(bad.peer);
        if peer != bad.peer && !bad.shadow {
            groups
                .entry((bad.adapter, bad.peer))
                .or_default()
                .bad
                .push(bad)
        }
        groups.entry((bad.adapter, peer)).or_default().bad.push(bad)
    }
    Ok(groups)
}
impl Candidates<'_> {
    fn transport(&self) -> &'static str {
        let has = |t| self.bad.iter().any(|r| r.transport == t);
        match (
            !self.classic.is_empty() || has(Transport::Classic),
            !self.le.is_empty() || has(Transport::Le),
        ) {
            (true, true) => "classic+le",
            (true, false) => "classic",
            _ => "le",
        }
    }
    fn validate(&self) -> Result<()> {
        if self.conflict || self.classic.len() > 1 {
            return Err(Reject("重复记录或身份配置冲突"));
        }
        for b in &self.bad {
            if !b.shadow || self.le.is_empty() {
                return Err(Reject(b.reason));
            }
            if b.kind.is_some() && self.le[0].kind != b.kind {
                return Err(Reject("IRK-only 影子身份冲突"));
            }
        }
        if let Some(first) = self.le.first() {
            if self
                .le
                .iter()
                .any(|r| r.data != first.data || r.kind != first.kind)
            {
                return Err(Reject("多个 LTK 别名内容或类型冲突"));
            }
            if first.kind == Some(Identity::Static) && !self.classic.is_empty() {
                return Err(Reject("static 与 Classic 同名，需选择传输"));
            }
        }
        Ok(())
    }
    fn incomplete(&self) -> bool {
        self.le
            .iter()
            .any(|le| le.address.is_none() || le.kind.is_none())
    }
    fn pnp_verified(&self) -> bool {
        self.le.iter().any(|le| le.pnp_verified)
    }
    fn windows_details(&self, inv: &BondInventory) -> Vec<String> {
        let hint = |mac| {
            let fields = inv.device_hints.get(&mac).map_or("无记录", String::as_str);
            format!("Devices[{}]={fields}", windows_mac(mac))
        };
        self.le
            .iter()
            .map(|le| {
                let mut line = format!(
                    "Keys[{}] Address={} AddressType={} peer-IRK={}  {}",
                    windows_mac(le.subkey),
                    le.address
                        .map_or_else(|| "missing".into(), |m| m.to_string()),
                    le.kind.map_or("missing", Identity::name),
                    match &le.data.irk {
                        Some(k) if k.usable_evidence() => "有",
                        Some(_) => "不可用",
                        None => "无",
                    },
                    hint(le.address.unwrap_or(le.subkey)),
                );
                if le.address.is_some_and(|a| a != le.subkey) {
                    line.push_str(&format!("  {}", hint(le.subkey)));
                }
                line.push_str("（Devices 仅供诊断）");
                if le.address.is_none() {
                    line.push_str(" 子键仅供定位");
                }
                if le.pnp_verified {
                    line.push_str("  PnP身份已核验");
                }
                line
            })
            .collect()
    }
    // Both inspect and import check the same fields from the exact target
    // snapshot, before any desktop defaults or new keys can affect the result.
    fn checked_info(&self, pair: Pair, p: &Policy, data: Option<&[u8]>) -> Result<Ini> {
        let mut ini = Ini::parse(data.unwrap_or_default())?;
        let manual = p.windows_le_subkey.as_deref().map(parse_mac).transpose()?;
        if let Some(sub) = manual
            && !self.le.is_empty()
            && !self.le.iter().any(|l| l.subkey == sub)
        {
            return Err(Reject("配置子键与 Windows 记录不匹配"));
        }

        let mut identity = None;
        let mut source = None;
        for le in &self.le {
            let supplied = p.identity_type.filter(|_| manual == Some(le.subkey));
            let kind = if let (Some(_), Some(kind)) = (le.address, le.kind) {
                kind
            } else {
                let old = ini.le_evidence(&le.data, p)?;
                report(format!(
                    "  BlueZ {}/{} info={} AddressType={} LTK及参数={} peer-IRK={} 身份配置={}",
                    pair.0,
                    pair.1,
                    if data.is_some() { "有" } else { "无" },
                    old.kind.map_or("missing", Identity::name),
                    if old.ltk == Comparison::Missing {
                        "无对应角色的配对"
                    } else {
                        old.ltk.label()
                    },
                    old.irk.label(),
                    supplied.map_or("无", Identity::name)
                ));
                source = Some(if supplied.is_some() {
                    "--config"
                } else {
                    "BlueZ"
                });
                complete_identity(le, pair.1, supplied, &old)?
            };
            if [supplied, le.kind, identity]
                .into_iter()
                .flatten()
                .any(|k| k != kind)
            {
                return Err(Reject("身份类型证据冲突"));
            }
            if le.pnp_verified {
                source = Some("Windows PnP");
            }
            kind.check(pair.1)?;
            identity = Some(kind);
        }
        ini.general(!self.classic.is_empty(), identity)?;
        if let (Some(source), Some(kind)) = (source, identity) {
            report(format!(
                "  身份已核验 resolved={} 来源={source}",
                kind.name()
            ));
        }
        Ok(ini)
    }
}

fn complete_identity(
    le: &WinLeBond,
    peer: Mac,
    supplied: Option<Identity>,
    old: &LeEvidence,
) -> Result<Identity> {
    if old.irk == Comparison::Different {
        return Err(Reject(
            "Windows 与 BlueZ 的 peer IRK 冲突或无效，不能补全身份",
        ));
    }
    if le
        .kind
        .or(supplied)
        .zip(old.kind)
        .is_some_and(|(k, old)| k != old)
    {
        return Err(Reject("身份类型与 BlueZ AddressType 冲突"));
    }
    if let Some(kind) = supplied {
        return Ok(kind);
    }
    // Equal 48-bit values with different types can identify different devices.
    // Require an actual stored LE bond and a match independent of the address.
    if let Some(kind) = old.kind
        && (le.address.is_some() || le.kind.is_some())
        && le.address.unwrap_or(le.subkey) == peer
        && old.ltk != Comparison::Missing
        && (old.irk == Comparison::Same || old.ltk == Comparison::Same)
    {
        return Ok(kind);
    }
    Err(Reject(identity_help(le)))
}

fn identity_help(le: &WinLeBond) -> &'static str {
    match (le.address, le.kind) {
        (None, None) => {
            "缺 Address 和 AddressType。仅在 Ubuntu 配对无法补齐，请用 --config 提供独立证据"
        }
        (None, _) => {
            "缺 Address，子键未经确认。Ubuntu 配对仅在地址和类型相同、且设备 IRK 或 LTK 及参数一致时有用。也可用 --config 提供独立证据"
        }
        _ if le.data.irk.as_ref().is_none_or(|k| !k.usable_evidence()) => {
            "缺 AddressType，Windows 无可核对的设备 IRK。Ubuntu 重新配对可能换钥，需同地址配对的明确类型和相同 LTK 及参数，或用 --config 提供独立证据"
        }
        _ => {
            "缺 AddressType。Ubuntu 已有配对须在同适配器、同身份地址下记录明确类型，还需设备 IRK 一致或 LTK 及参数一致。重新配对不能保证解决，也可用 --config 提供独立证据"
        }
    }
}

pub fn inspect(inv: &BondInventory, policies: &ImportPolicy, bluez_dir: &Path) -> Result<()> {
    let store = std::cell::LazyCell::new(|| BluezStore::open(bluez_dir, None));
    for a in &inv.adapters {
        report(format!("adapter={a} windows={}", windows_mac(*a)))
    }
    for (pair @ (a, p), c) in group(inv, policies, Transport::Auto)? {
        let aliases =
            c.le.iter()
                .map(|r| windows_mac(r.subkey))
                .collect::<Vec<_>>()
                .join(",");
        let identity =
            c.le.first()
                .and_then(|l| l.kind)
                .map_or("unknown", Identity::name);
        let valid = c.validate();
        let status = match valid {
            Err(e) => e.to_string(),
            Ok(_) if c.incomplete() => "Windows 身份字段不完整".into(),
            Ok(_) if c.pnp_verified() => "已读取（Windows PnP 核验身份）".into(),
            Ok(_) => "已读取".into(),
        };
        report(format!(
            "adapter={a} device={p} transport={} identity={identity} subkeys={aliases} {status}",
            c.transport()
        ));
        for detail in c.windows_details(inv) {
            report(format!("  {detail}"));
        }
        if valid.is_ok() && c.incomplete() {
            let checked = store
                .as_ref()
                .map_err(|e| *e)
                .and_then(|s| s.snapshot(pair))
                .inspect_err(|_| {
                    for le in &c.le {
                        if le.address.is_none() || le.kind.is_none() {
                            report(format!("  {}", identity_help(le)));
                        }
                    }
                })
                .and_then(|snapshot| {
                    c.checked_info(
                        pair,
                        policies.get(&pair).unwrap_or(&Policy::default()),
                        snapshot.data.as_ref().map(|b| b.as_slice()),
                    )
                });
            if let Err(e) = checked {
                report(format!("  身份未核验  {e}"));
            }
        }
        if c.bad.iter().any(|b| b.shadow) {
            warn(format!("{a}/{p} IRK-only 影子，未用来补字段"))
        }
    }
    Ok(())
}

pub struct Choice {
    pub pair: Pair,
    pub name: String,
    pub transport: &'static str,
    pub problem: Option<SyncError>,
    pub identity_details: Vec<String>,
}
pub fn choices(inv: &BondInventory, policies: &ImportPolicy) -> Result<Vec<Choice>> {
    // Keep numbering independent of adapter power and Linux pairing state.
    // Address, never display name, identifies the selected record.
    Ok(group(inv, policies, Transport::Auto)?
        .into_iter()
        .map(|(pair, c)| {
            let name = inv
                .names
                .get(&pair.1)
                .or_else(|| c.le.iter().find_map(|r| inv.names.get(&r.subkey)))
                .cloned()
                .unwrap_or_else(|| format!("蓝牙设备 {}", pair.1));
            Choice {
                pair,
                name,
                transport: match c.transport() {
                    "classic" => "经典蓝牙",
                    "le" => "低功耗蓝牙",
                    _ => "双模蓝牙",
                },
                problem: c.validate().err(),
                identity_details: if c.incomplete() || c.pnp_verified() {
                    c.windows_details(inv)
                } else {
                    vec![]
                },
            }
        })
        .collect())
}

pub fn desktop_plan(
    inv: &BondInventory,
    store: &BluezStore,
    policies: &ImportPolicy,
    choice: &Choice,
    trust: bool,
) -> Result<Plan> {
    let pair = choice.pair;
    let grouped = group(inv, policies, Transport::Auto)?;
    let candidates = grouped
        .get(&pair)
        .ok_or(Reject("设备已变化，请重新查看列表"))?;
    let (change, fields) = edit(
        pair,
        candidates,
        policies.get(&pair).unwrap_or(&Policy::default()),
        store,
        true,
        Some((&choice.name, trust)),
    )?;
    let mut plan = Plan::default();
    if fields.is_empty() {
        plan.unchanged.push((pair, change.before))
    } else {
        plan.writes.push(change)
    }
    Ok(plan)
}
pub struct Change {
    pub pair: Pair,
    pub before: Snapshot,
    pub after: Bytes,
}
#[derive(Default)]
pub struct Plan {
    pub writes: Vec<Change>,
    pub unchanged: Vec<(Pair, Snapshot)>,
    rows: Vec<String>,
    errors: Vec<SyncError>,
}
impl Plan {
    pub fn valid(&self) -> Result<()> {
        self.errors.first().copied().map_or(Ok(()), Err)
    }
    pub fn show(&self, store: &BluezStore) {
        if crate::service::supported(store.version.as_deref()).is_err() {
            warn("未验证的 BlueZ 版本，只能预览，禁止写入")
        }
        report(format!(
            "BlueZ={}",
            store.version.as_deref().unwrap_or("unknown")
        ));
        for row in &self.rows {
            report(row)
        }
    }
    pub fn check(&self, store: &BluezStore) -> Result<()> {
        self.valid()?;
        for (pair, s) in self
            .writes
            .iter()
            .map(|w| (w.pair, &w.before))
            .chain(self.unchanged.iter().map(|(p, s)| (*p, s)))
        {
            if store.snapshot(pair)? != *s {
                warn(format!("计划目标已改变 {}", store.path_for(pair).display()));
                return Err(Write("目标已改变，请重新预览"));
            }
        }
        Ok(())
    }
    fn reject(&mut self, label: String, error: SyncError) {
        self.rows.push(format!("{label} rejected {error}"));
        self.errors.push(error)
    }
}
fn edit(
    pair: Pair,
    c: &Candidates,
    p: &Policy,
    store: &BluezStore,
    create: bool,
    desktop: Option<(&str, bool)>,
) -> Result<(Change, Vec<String>)> {
    c.validate()?;
    let before = store.snapshot(pair)?;
    if before.data.is_none() && !create {
        return Err(Reject("目标 info 不存在，默认不创建"));
    }
    let mut ini = c.checked_info(pair, p, before.data.as_ref().map(|b| b.as_slice()))?;
    let suggested;
    let p = if let Some((name, trust)) = desktop {
        suggested = ini.desktop_policy(
            p.clone(),
            c.classic.first().copied(),
            c.le.first().map(|l| &l.data),
            name,
            trust,
        )?;
        &suggested
    } else {
        p
    };
    if let Some(key) = c.classic.first() {
        ini.classic(key, p)?
    }
    if let Some(le) = c.le.first() {
        let alias = c.le.iter().any(|r| r.subkey != pair.1);
        ini.le(
            &le.data,
            alias,
            p,
            store.version.as_deref().unwrap_or("unknown"),
        )?;
    }
    if !c.bad.is_empty() && desktop.is_none() {
        ini.warnings.push("排除 IRK-only 影子")
    }
    ini.warnings.dedup();
    for message in &ini.warnings {
        if desktop.is_some() {
            warn(format!("提示  {message}"))
        } else {
            warn(format!("{}/{} {message}", pair.0, pair.1))
        }
    }
    let fields = std::mem::take(&mut ini.changes);
    let after = ini.render()?;
    Ok((
        Change {
            pair,
            before,
            after,
        },
        fields,
    ))
}
pub fn build_plan(
    inv: &BondInventory,
    store: &BluezStore,
    s: &Selector,
    policies: &ImportPolicy,
) -> Result<Plan> {
    let groups = group(inv, policies, s.transport)?;
    let mut plan = Plan::default();
    let mut selected = BTreeSet::new();
    let matches = |a| s.adapter.is_none_or(|x| x == a);
    if s.all {
        let linux = store.linux_pairs(s.adapter)?;
        for &(a, p) in groups.keys() {
            if matches(a) {
                match store.adapter(a) {
                    Ok(_) => {
                        selected.insert((a, p));
                    }
                    Err(crate::files::NO_ADAPTER) => plan
                        .rows
                        .push(format!("adapter={a} device={p} skipped 无同 MAC 适配器")),
                    Err(e) => return Err(e),
                }
            }
        }
        for (a, p) in linux {
            if !selected.contains(&(a, p)) {
                plan.rows
                    .push(format!("adapter={a} device={p} skipped Windows 无所选传输"))
            }
        }
    } else {
        for p in s.device.iter().collect::<BTreeSet<_>>() {
            let hits: Vec<_> = groups
                .keys()
                .copied()
                .filter(|(a, peer)| matches(*a) && peer == p)
                .collect();
            let label = format!("device={p} transport={}", s.transport.name());
            match hits.as_slice() {
                [] => plan.reject(label, Reject("Windows 未配对或无所选传输")),
                [pair] => {
                    selected.insert(*pair);
                }
                _ => plan.reject(label, Reject("多个适配器命中，请指定 --adapter")),
            }
        }
    }
    if selected.is_empty() && plan.errors.is_empty() {
        plan.errors.push(Reject("未匹配任何配对记录"))
    }
    for pair in selected {
        let c = &groups[&pair];
        let label = format!(
            "adapter={} device={} transport={} path={}",
            pair.0,
            pair.1,
            c.transport(),
            store.path_for(pair).display()
        );
        match edit(
            pair,
            c,
            policies.get(&pair).unwrap_or(&Policy::default()),
            store,
            s.create,
            None,
        ) {
            Ok((w, fields)) if fields.is_empty() => {
                plan.rows.push(format!("{label} unchanged"));
                plan.unchanged.push((pair, w.before));
            }
            Ok((w, fields)) => {
                plan.rows.push(format!(
                    "{label} {} {}",
                    if w.before.data.is_none() {
                        "create"
                    } else {
                        "update"
                    },
                    fields.join(", ")
                ));
                plan.writes.push(w)
            }
            Err(e) => plan.reject(label, e),
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hive::read_bonds, source::OpenedHive};
    use std::fs::File;
    fn fixture() -> BondInventory {
        read_bonds(
            &OpenedHive(File::open("tests/fixtures/SYSTEM").unwrap()),
            None,
        )
        .unwrap()
    }
    #[test]
    fn missing_address_requires_correlated_evidence() {
        let inv = fixture();
        let pair = (
            parse_mac("102030405060").unwrap(),
            parse_mac("e234567890ab").unwrap(),
        );
        let mut policy = Policy::default();
        let groups = group(&inv, &ImportPolicy::new(), Transport::Le).unwrap();
        let c = &groups[&pair];
        assert!(c.checked_info(pair, &policy, None).is_err());
        let header = b"[General]\nAddressType=static\n";
        assert!(c.checked_info(pair, &policy, Some(header)).is_err());
        let info = b"[General]\nAddressType=static\n[LongTermKey]\n\
                     Key=000102030405060708090A0B0C0D0E0F\nAuthenticated=1\n\
                     EncSize=16\nEDiv=4660\nRand=72623859790382856\n";
        assert!(c.checked_info(pair, &policy, Some(info)).is_ok());
        policy.windows_le_subkey = Some("e234567890ab".into());
        policy.identity_type = Some(Identity::Static);
        assert!(c.checked_info(pair, &policy, None).is_ok());
        policy.identity_type = Some(Identity::Public);
        assert!(c.checked_info(pair, &policy, None).is_err())
    }
    #[test]
    fn alias_not_a_target_and_config_cannot_override_address() {
        let inv = fixture();
        let a = parse_mac("102030405060").unwrap();
        let alias = parse_mac("400000000004").unwrap();
        let real = parse_mac("d234567890ab").unwrap();
        let claimed = parse_mac("f234567890ab").unwrap();
        let g = group(&inv, &ImportPolicy::new(), Transport::Le).unwrap();
        assert!(!g.contains_key(&(a, alias)) && g.contains_key(&(a, real)));
        let mut policy = Policy::default();
        policy.windows_le_subkey = Some(windows_mac(alias));
        policy.identity_type = Some(Identity::Static);
        let g = group(
            &inv,
            &ImportPolicy::from([((a, claimed), policy)]),
            Transport::Le,
        )
        .unwrap();
        for p in [real, claimed] {
            assert!(g[&(a, p)].validate().is_err())
        }
    }
    #[test]
    fn identical_aliases_merge_and_scalar_conflicts_reject() {
        let inv = fixture();
        let le = inv.records.iter().find_map(|r| r.le.as_ref()).unwrap();
        let mut c = Candidates {
            le: vec![le, le],
            ..Default::default()
        };
        assert!(c.validate().is_ok());
        let mut other = fixture();
        let edited = other
            .records
            .iter_mut()
            .find_map(|r| r.le.as_mut())
            .unwrap();
        edited.data.ediv += 1;
        c.le.push(edited);
        assert!(c.validate().is_err())
    }
}
