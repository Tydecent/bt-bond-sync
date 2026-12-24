use crate::{
    Result,
    SyncError::{self, *},
    bluez::Ini,
    bond::*,
    cli::{ImportPolicy, Policy, Selector},
    files::{BluezStore, Bytes, Pair, Snapshot},
    report, warn,
};
use std::collections::{BTreeMap, BTreeSet};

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
    fn identity(&self, pair: Pair, p: &Policy, ini: &Ini) -> Result<Option<Identity>> {
        let mut identity = None;
        for le in &self.le {
            let manual = p.windows_le_subkey.as_deref().map(parse_mac).transpose()?;
            if let Some(sub) = manual
                && !self.le.iter().any(|l| l.subkey == sub)
            {
                return Err(Reject("配置子键与 Windows 记录不匹配"));
            }
            let supplied = if manual == Some(le.subkey) {
                p.identity_type
            } else {
                None
            };
            let kind = le.kind.or(supplied).ok_or(Reject("缺少身份类型证据"))?;
            if supplied.is_some_and(|t| t != kind) || identity.is_some_and(|t| t != kind) {
                return Err(Reject("身份类型证据冲突"));
            }
            if le.address.is_none()
                && supplied.is_none()
                && (le.subkey != pair.1 || ini.identity()? != Some(kind))
            {
                return Err(Reject("缺 Address，需要已有同类型身份或独立配置证据"));
            }
            kind.check(pair.1)?;
            identity = Some(kind)
        }
        Ok(identity)
    }
}
pub fn inspect(inv: &BondInventory, policies: &ImportPolicy) -> Result<()> {
    for a in &inv.adapters {
        report(format!("adapter={a} windows={}", windows_mac(*a)))
    }
    for ((a, p), c) in group(inv, policies, Transport::Auto)? {
        let aliases =
            c.le.iter()
                .map(|r| windows_mac(r.subkey))
                .collect::<Vec<_>>()
                .join(",");
        let identity =
            c.le.first()
                .and_then(|l| l.kind)
                .map_or("unknown", Identity::name);
        let status = match c.validate() {
            Err(e) => e.to_string(),
            Ok(_) if c.le.iter().any(|r| r.address.is_none() || r.kind.is_none()) => {
                "需要身份核验".into()
            }
            Ok(_) => "已读取".into(),
        };
        report(format!(
            "adapter={a} device={p} transport={} identity={identity} subkeys={aliases} {status}",
            c.transport()
        ));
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
    let mut ini = Ini::parse(before.data.as_ref().map_or(&[], |b| b.as_slice()))?;
    let kind = c.identity(pair, p, &ini)?;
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
    ini.general(!c.classic.is_empty(), kind)?;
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
        let empty = Ini::parse(b"").unwrap();
        assert!(c.identity(pair, &policy, &empty).is_err());
        let info = Ini::parse(b"[General]\nAddressType=static\n").unwrap();
        assert!(c.identity(pair, &policy, &info).unwrap() == Some(Identity::Static));
        policy.windows_le_subkey = Some("e234567890ab".into());
        policy.identity_type = Some(Identity::Static);
        assert!(c.identity(pair, &policy, &empty).is_ok());
        policy.identity_type = Some(Identity::Public);
        assert!(c.identity(pair, &policy, &empty).is_err())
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
