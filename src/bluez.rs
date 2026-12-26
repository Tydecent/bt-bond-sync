//! Lossless editing of the subset of GKeyFile used by BlueZ. Indices point
//! into original lines. Unknown keys are never decoded or reserialized.
use crate::{
    Result,
    SyncError::{self, *},
    bond::*,
    cli::Policy,
    files::{Bytes, LIMIT},
};
use std::collections::{BTreeMap, BTreeSet};
use zeroize::Zeroizing;

const BAD: SyncError = Reject("BlueZ info 格式、组或字段无效");
const CENTRAL: &str = "LongTermKey";
const PERIPHERAL: &str = "PeripheralLongTermKey";
const SLAVE: &str = "SlaveLongTermKey";
const IRK: &str = "IdentityResolvingKey";
const LOCAL: &str = "LocalSignatureKey";
const REMOTE: &str = "RemoteSignatureKey";
const GROUPS: &[&str] = &[
    "General", "LinkKey", CENTRAL, PERIPHERAL, SLAVE, IRK, LOCAL, REMOTE,
];
const KEYS: &[&str] = &[
    "Key",
    "Type",
    "PINLength",
    "AddressType",
    "SupportedTechnologies",
    "Authenticated",
    "EncSize",
    "EDiv",
    "Rand",
    "Counter",
];
fn variant(s: &str, list: &[&str]) -> bool {
    list.iter().any(|v| s.eq_ignore_ascii_case(v) && s != *v)
}
fn trim(s: &str) -> &str {
    s.trim_matches([' ', '\t'])
}
fn valid_key(key: &str) -> bool {
    let (name, locale) = match key.split_once('[') {
        Some((name, rest)) => (name, Some(rest)),
        None => (key, None),
    };
    !name.is_empty()
        && !name.contains(']')
        && !name.chars().any(char::is_control)
        && locale.is_none_or(|s| {
            s.strip_suffix(']').is_some_and(|tag| {
                !tag.is_empty()
                    && tag
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
            })
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    Missing,
    Different,
    Same,
}
impl Comparison {
    pub fn label(self) -> &'static str {
        match self {
            Self::Missing => "无法对照",
            Self::Different => "不一致",
            Self::Same => "一致",
        }
    }
}

// Only comparisons leave the parser. A General section can also exist for
// devices with no stored LE bond.
pub struct LeEvidence {
    pub kind: Option<Identity>,
    pub ltk: Comparison,
    pub irk: Comparison,
}

pub struct Ini {
    lines: Zeroizing<Vec<String>>,
    eol: &'static str,
    groups: BTreeMap<String, usize>,
    fields: BTreeMap<(String, String), usize>,
    updates: BTreeMap<usize, Zeroizing<String>>,
    additions: BTreeMap<String, Zeroizing<Vec<String>>>,
    pub changes: Vec<String>,
    pub warnings: Vec<&'static str>,
}
impl Ini {
    pub fn parse(data: &[u8]) -> Result<Self> {
        let text = std::str::from_utf8(data).map_err(|_| BAD)?;
        if text.contains('\0') || data.len() > LIMIT as usize {
            return Err(BAD);
        }
        let mut ini = Self {
            lines: Zeroizing::new(vec![]),
            eol: if text.contains("\r\n") { "\r\n" } else { "\n" },
            groups: BTreeMap::new(),
            fields: BTreeMap::new(),
            updates: BTreeMap::new(),
            additions: BTreeMap::new(),
            changes: vec![],
            warnings: vec![],
        };
        let mut group = "";
        for (i, line) in text.split_inclusive('\n').enumerate() {
            let body = line
                .strip_suffix("\r\n")
                .or_else(|| line.strip_suffix('\n'))
                .unwrap_or(line);
            if body.contains('\r') {
                return Err(BAD);
            }
            ini.lines.push(line.into());
            let s = trim(body);
            if s.is_empty() || s.starts_with('#') {
                continue;
            }
            if s.starts_with('[') {
                group = s
                    .strip_prefix('[')
                    .and_then(|v| v.strip_suffix(']'))
                    .ok_or(BAD)?;
                if group.is_empty()
                    || group != trim(group)
                    || group.contains(['[', ']'])
                    || group.chars().any(char::is_control)
                    || variant(group, GROUPS)
                    || ini.groups.insert(group.into(), i).is_some()
                {
                    return Err(BAD);
                }
            } else {
                let key = trim(s.split_once('=').ok_or(BAD)?.0);
                if group.is_empty()
                    || !valid_key(key)
                    || (GROUPS.contains(&group) && variant(key, KEYS))
                    || ini.fields.insert((group.into(), key.into()), i).is_some()
                {
                    return Err(BAD);
                }
            }
        }
        Ok(ini)
    }
    fn has(&self, g: &str) -> bool {
        self.groups.contains_key(g)
    }
    fn index(&self, g: &str, k: &str) -> Option<usize> {
        self.fields.get(&(g.into(), k.into())).copied()
    }
    fn get(&self, g: &str, k: &str) -> Option<&str> {
        let s = self.lines[self.index(g, k)?].split_once('=')?.1;
        Some(trim(s.trim_end_matches(['\n', '\r'])))
    }
    fn required(&self, g: &str, k: &str) -> Result<&str> {
        self.get(g, k).ok_or(BAD)
    }
    fn number<T: std::str::FromStr>(&self, g: &str, k: &str) -> Result<T> {
        let s = self.required(g, k)?;
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(BAD);
        }
        s.parse().map_err(|_| BAD)
    }
    fn key(&self, g: &str) -> Result<Key16> {
        Key16::from_hex(self.required(g, "Key")?)
    }
    fn put(&mut self, g: &str, k: &str, value: &str) {
        if self.get(g, k) == Some(value) {
            return;
        }
        self.changes.push(format!("{g}.{k}"));
        if let Some(i) = self.index(g, k) {
            let line = &self.lines[i];
            let (left, right) = line.split_once('=').unwrap();
            let start = right.len() - right.trim_start_matches([' ', '\t']).len();
            let end = right
                .trim_end_matches([' ', '\t', '\n', '\r'])
                .len()
                .max(start);
            self.updates.insert(
                i,
                Zeroizing::new(format!(
                    "{left}={}{value}{}",
                    &right[..start],
                    &right[end..]
                )),
            );
        } else {
            self.additions
                .entry(g.into())
                .or_default()
                .push(format!("{k}={value}{}", self.eol))
        }
    }
    pub fn render(mut self) -> Result<Bytes> {
        let mut out = Zeroizing::new(String::with_capacity(
            self.lines.iter().map(String::len).sum::<usize>() + 2048,
        ));
        let mut ends = BTreeMap::new();
        for group in self.additions.keys() {
            if let Some(start) = self.groups.get(group) {
                let end = self
                    .groups
                    .values()
                    .copied()
                    .filter(|n| n > start)
                    .min()
                    .unwrap_or(self.lines.len());
                ends.insert(end, group.clone());
            }
        }
        for i in 0..=self.lines.len() {
            if let Some(group) = ends.get(&i) {
                if !out.ends_with('\n') {
                    out.push_str(self.eol)
                }
                for s in self.additions.remove(group).unwrap().iter() {
                    out.push_str(s)
                }
            }
            if i < self.lines.len() {
                out.push_str(self.updates.get(&i).map_or(&self.lines[i], |s| s.as_str()))
            }
        }
        for (group, lines) in &self.additions {
            if !out.is_empty() {
                if !out.ends_with('\n') {
                    out.push_str(self.eol)
                }
                out.push_str(self.eol)
            }
            out.push_str(&format!("[{group}]{}", self.eol));
            for line in lines.iter() {
                out.push_str(line)
            }
        }
        if out.len() > LIMIT as usize {
            return Err(BAD);
        }
        Ok(Zeroizing::new(std::mem::take(&mut *out).into_bytes()))
    }
    fn identity(&self) -> Result<Option<Identity>> {
        match self.get("General", "AddressType") {
            Some("static") => Ok(Some(Identity::Static)),
            Some("public") => Ok(Some(Identity::Public)),
            None => Ok(None),
            _ => Err(Reject(
                "BlueZ General.AddressType 无效，需 public 或 static",
            )),
        }
    }

    pub fn le_evidence(&self, data: &LeData, policy: &Policy) -> Result<LeEvidence> {
        let kind = self.identity()?;
        let (central, peripheral) = self.old_ltks()?;
        let old = match policy.le_role {
            Some(Role::Peripheral) => peripheral,
            _ => central,
        };
        let ltk = match old {
            None => Comparison::Missing,
            Some(k) if !k.key.usable_evidence() => return Err(Reject("BlueZ LTK 无效")),
            Some(k) if k.matches(data) => Comparison::Same,
            Some(_) => Comparison::Different,
        };
        if ltk != Comparison::Missing
            && self
                .get("General", "SupportedTechnologies")
                .is_some_and(|s| !s.split(';').any(|t| t == "LE"))
        {
            return Err(Reject("BlueZ 配对与 SupportedTechnologies 冲突"));
        }
        let existing = self.has(IRK).then(|| self.key(IRK)).transpose()?;
        let irk = match (data.irk.as_ref(), existing) {
            (Some(raw), Some(old))
                if raw.usable_evidence() && raw.matching_order(&old).is_some() =>
            {
                resolve_irk_order(raw, Some(&old), policy.irk_order)?;
                Comparison::Same
            }
            (Some(_), Some(_)) => Comparison::Different,
            _ => Comparison::Missing,
        };
        Ok(LeEvidence { kind, ltk, irk })
    }

    // Only used for the explicitly confirmed, single-device desktop command.
    // The strict plan/apply policy is unchanged. Never raise a security level
    // from missing Windows metadata or replace conflicting identity evidence.
    pub fn desktop_policy(
        &mut self,
        mut p: Policy,
        classic: Option<&Key16>,
        le: Option<&LeData>,
        name: &str,
        trust: bool,
    ) -> Result<Policy> {
        if matches!(self.get("General", "Blocked"), Some("true" | "1")) {
            return Err(Reject("Ubuntu 已阻止这台设备，请先在蓝牙设置中解除阻止"));
        }
        if self.get("General", "Name").is_none_or(str::is_empty) {
            self.put("General", "Name", &name.replace('\\', "\\\\"));
        }
        if trust && !matches!(self.get("General", "Trusted"), Some("true" | "1")) {
            self.put("General", "Trusted", "true");
        }
        if let Some(key) = classic
            && p.classic_type.is_none()
        {
            if self.has("LinkKey") {
                if self.key("LinkKey")? != *key && !p.reuse_classic_metadata {
                    self.warnings
                        .push("将沿用 Ubuntu 原来的配对方式。只有两边使用相同方式配对时才继续。");
                    p.reuse_classic_metadata = true;
                }
            } else if !p.reuse_classic_metadata {
                // Windows' classic named value has no assurance metadata.
                // Use the unauthenticated SSP profile only on explicit opt-in.
                self.warnings.push("Windows 未提供经典蓝牙的配对方式。按无需 PIN、未验证身份的模式添加。配对时输入过 PIN 或核对过数字请取消。");
                p.classic_type = Some(4);
                p.pin_length = Some(0);
            }
        }
        if let Some(d) = le {
            if p.le_role.is_none()
                && !self.has(CENTRAL)
                && !self.has(SLAVE)
                && !self.has(PERIPHERAL)
            {
                p.le_role = Some(Role::Central);
            }
            if d.auth.is_none()
                && p.le_auth.is_none()
                && !self.has(CENTRAL)
                && !self.has(SLAVE)
                && !self.has(PERIPHERAL)
            {
                self.warnings.push("Windows 未记录低功耗蓝牙的认证结果。仅按加密、未验证身份的模式添加，要求更高认证的设备可能无法连接。");
                p.le_auth = Some(
                    if d.auth_req.unwrap_or_default() & 8 != 0 && d.ediv == 0 && d.rand == 0 {
                        2
                    } else {
                        0
                    },
                );
            }
            if let Some(raw) = &d.irk
                && !self.has(IRK)
                && p.irk_order.is_none()
                && resolve_irk_order(raw, None, None).is_err()
            {
                self.warnings.push("没有可对照的隐私地址记录。将按 Windows 逆序格式导入，使用其他格式的设备可能无法重连。");
                p.irk_order = Some(IrkOrder::Reverse);
            }
            // Existing signing material is still checked by signature().
            p.allow_encryption_only = true;
        }
        Ok(p)
    }
    pub fn general(&mut self, classic: bool, le: Option<Identity>) -> Result<()> {
        let old = self.identity()?;
        let mut br = classic || self.has("LinkKey");
        let mut ble = le.is_some() || [CENTRAL, SLAVE, PERIPHERAL].iter().any(|g| self.has(g));
        let tech = self.get("General", "SupportedTechnologies");
        let mut known = BTreeSet::new();
        if let Some(t) = tech {
            for part in t.strip_suffix(';').unwrap_or(t).split(';') {
                if !known.insert(part) {
                    return Err(BAD);
                }
                match part {
                    "BR/EDR" => br = true,
                    "LE" => ble = true,
                    _ => return Err(BAD),
                }
            }
        }
        if (br && le.or(old) == Some(Identity::Static))
            || (old.is_some() && le.is_some() && old != le)
        {
            return Err(Reject("Classic 与 BLE 身份类型或已有 AddressType 冲突"));
        }
        if br && !known.contains("BR/EDR") || ble && !known.contains("LE") {
            self.put(
                "General",
                "SupportedTechnologies",
                match (br, ble) {
                    (true, true) => "BR/EDR;LE;",
                    (true, false) => "BR/EDR;",
                    _ => "LE;",
                },
            )
        }
        if let Some(kind) = le {
            self.put("General", "AddressType", kind.name())
        }
        Ok(())
    }
    pub fn classic(&mut self, key: &Key16, p: &Policy) -> Result<()> {
        let given = p.classic_type.zip(p.pin_length);
        let missing = Reject("Classic 需要核实的 classic_type 和 pin_length 或确认复用元数据");
        if self.has("LinkKey") {
            let old = self.key("LinkKey")?;
            let ty = self.number::<u8>("LinkKey", "Type")?;
            let pin = self.number::<u8>("LinkKey", "PINLength")?;
            if ty > 8 || ty == 3 || pin > 16 || given.is_some_and(|pair| pair != (ty, pin)) {
                return Err(Reject("Classic 元数据冲突或不安全"));
            }
            if &old != key && given.is_none() && !p.reuse_classic_metadata {
                return Err(missing);
            }
        } else {
            let (ty, pin) = given.ok_or(missing)?;
            self.put("LinkKey", "Type", &ty.to_string());
            self.put("LinkKey", "PINLength", &pin.to_string());
        }
        self.put("LinkKey", "Key", &encode_key(key).0);
        Ok(())
    }
    fn old_ltk(&self, g: &str) -> Result<Option<StoredLe>> {
        if !self.has(g) {
            return Ok(None);
        }
        let rand = if let Some(s) = self.required(g, "Rand")?.strip_prefix("0x") {
            if s.len() != 16 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(BAD);
            }
            let mut b = [0; 8];
            for (i, v) in b.iter_mut().enumerate() {
                *v = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| BAD)?
            }
            u64::from_le_bytes(b)
        } else {
            self.number(g, "Rand")?
        };
        let old = StoredLe {
            key: self.key(g)?,
            auth: self.number(g, "Authenticated")?,
            size: self.number(g, "EncSize")?,
            ediv: self.number(g, "EDiv")?,
            rand,
        };
        if old.auth > 3
            || !(7..=16).contains(&old.size)
            || old.auth >= 2 && (old.size != 16 || old.ediv != 0 || old.rand != 0)
        {
            return Err(BAD);
        }
        Ok(Some(old))
    }
    fn write_ltk(&mut self, g: &str, data: &LeData, auth: u8) {
        self.put(g, "Key", &encode_key(&data.ltk).0);
        self.put(g, "Authenticated", &auth.to_string());
        self.put(g, "EncSize", &data.enc_size.to_string());
        self.put(g, "EDiv", &data.ediv.to_string());
        self.put(g, "Rand", &data.rand.to_string())
    }
    fn signature(&mut self, g: &str, win: Option<&Key16>, changed: bool, p: &Policy) -> Result<()> {
        if self.has(g) {
            let old = self.key(g)?;
            self.number::<u32>(g, "Counter")?;
            if !matches!(
                self.required(g, "Authenticated")?,
                "true" | "false" | "0" | "1"
            ) {
                return Err(BAD);
            }
            if win.is_some_and(|k| *k != old) || changed && win.is_none() {
                return Err(Reject("签名键冲突或换钥时签名键未确认，保留计数"));
            }
        } else if win.is_some() {
            if !p.allow_encryption_only {
                return Err(Reject("Windows 独有签名键，需要 allow_encryption_only"));
            }
            self.warnings.push("仅导入加密记录，不写入新的签名段");
        }
        Ok(())
    }
    fn old_ltks(&self) -> Result<(Option<StoredLe>, Option<StoredLe>)> {
        let central = self.old_ltk(CENTRAL)?;
        let peripheral = self.old_ltk(PERIPHERAL)?;
        let slave = self.old_ltk(SLAVE)?;
        if peripheral.is_some() && slave.is_some() && peripheral != slave {
            return Err(Reject("两个 peripheral 别名冲突"));
        }
        Ok((central, peripheral.or(slave)))
    }
    pub fn le(&mut self, d: &LeData, alias: bool, p: &Policy, version: &str) -> Result<()> {
        let (central, peripheral) = self.old_ltks()?;
        let old = if p.le_role == Some(Role::Peripheral) {
            peripheral.as_ref()
        } else {
            central.as_ref()
        };
        let auth = authentication(d, old, p.le_auth)?;
        let sc = auth >= 2;
        if sc && p.le_role == Some(Role::Peripheral) {
            return Err(Reject("SC 仅允许 central 角色"));
        }
        if !sc && p.le_role.is_none() && central.is_none() {
            return Err(Reject("缺少 legacy le_role 证据"));
        }
        if !sc && peripheral.is_some() && central.is_none() && p.le_role != Some(Role::Peripheral) {
            return Err(Reject("已有 peripheral，需要显式 le_role=peripheral"));
        }
        if sc
            && peripheral.is_some()
            && (peripheral.as_ref().is_some_and(|k| k.auth < 2)
                || central.as_ref().is_some_and(|k| k.auth < 2))
        {
            return Err(Reject("存在独立 legacy 键"));
        }
        let write_central = sc || p.le_role != Some(Role::Peripheral);
        let write_peripheral = !write_central || (sc && peripheral.is_some());
        let mut changed = false;
        for (target, prev) in [
            (write_central, central.as_ref()),
            (write_peripheral, peripheral.as_ref()),
        ] {
            if !target {
                continue;
            }
            if let Some(k) = prev
                && ((k.auth & !auth) != 0 || k.size > d.enc_size)
            {
                return Err(Reject("禁止认证、SC 或密钥长度降级"));
            }
            changed |= prev.is_none_or(|k| k.key != d.ltk);
        }
        self.signature(LOCAL, d.local.as_ref(), changed, p)?;
        self.signature(REMOTE, d.remote.as_ref(), changed, p)?;
        let irk = self.has(IRK).then(|| self.key(IRK)).transpose()?;
        match &d.irk {
            Some(raw) => {
                let order = resolve_irk_order(raw, irk.as_ref(), p.irk_order)?;
                self.put(IRK, "Key", &encode_irk(raw, order).0);
            }
            None if alias => return Err(Reject("别名缺少可确认的 peer IRK")),
            None if irk.is_some() => self.warnings.push("Windows 无 IRK，保留已有 peer IRK"),
            None => {}
        }
        if write_central {
            self.write_ltk(CENTRAL, d, auth)
        }
        if write_peripheral {
            if version != "5.55" || self.has(PERIPHERAL) {
                self.write_ltk(PERIPHERAL, d, auth)
            }
            self.write_ltk(SLAVE, d, auth);
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
struct StoredLe {
    key: Key16,
    auth: u8,
    size: u8,
    ediv: u16,
    rand: u64,
}
impl StoredLe {
    fn matches(&self, d: &LeData) -> bool {
        self.key == d.ltk && self.ediv == d.ediv && self.rand == d.rand && self.size == d.enc_size
    }
}
fn authentication(d: &LeData, old: Option<&StoredLe>, evidence: Option<u8>) -> Result<u8> {
    let sc = d.auth.is_some_and(|v| v >= 2)
        || (d.auth_req.unwrap_or_default() & 8 != 0 && d.ediv == 0 && d.rand == 0);
    let known = d.auth.map(|v| v | if sc { 2 } else { 0 });
    let retained = old.filter(|k| k.matches(d)).map(|k| k.auth);
    let auth = known
        .or(evidence)
        .or(retained)
        .ok_or(Reject("缺少已核实的 le_auth，MITM 请求不能证明认证"))?;
    if evidence.is_some_and(|n| n != auth)
        || sc && auth < 2
        || auth > 3
        || auth >= 2 && !d.sc_parameters()
    {
        return Err(Reject("LE 安全类型或 SC 参数冲突"));
    }
    Ok(auth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    const KEY: &str = "000102030405060708090A0B0C0D0E0F";
    const OTHER: &str = "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF";
    fn le() -> LeData {
        LeData {
            ltk: Key16::from_hex(KEY).unwrap(),
            ediv: 4660,
            rand: 72623859790382856,
            enc_size: 16,
            auth: Some(1),
            auth_req: Some(4),
            irk: None,
            local: None,
            remote: None,
        }
    }
    fn group(g: &str) -> String {
        format!(
            "[{g}]\nKey={KEY}\nAuthenticated=1\nEncSize=16\nEDiv=4660\nRand=0x0807060504030201\n"
        )
    }
    #[test]
    fn lossless_glib_roundtrip() {
        let mut d = le();
        d.local = Some(d.ltk.clone());
        d.remote = Some(d.ltk.clone());
        let text=format!("# test\n[General]\nAlias=keep\nTrusted=false\nAddressType=public\nSupportedTechnologies=BR/EDR;LE;\n\n[SetIdentityResolvingKey#1]\nKey=untouched\n[LinkKey]\nKey = {OTHER}\nType=5\nPINLength=0\n{}[LocalSignatureKey]\nKey={KEY}\nCounter=1234\nAuthenticated=true\n[RemoteSignatureKey]\nKey={KEY}\nCounter=5678\nAuthenticated=false\n[DeviceID]\nVendor=123",group(CENTRAL)).replace('\n',"\r\n");
        let mut ini = Ini::parse(text.as_bytes()).unwrap();
        let mut p = Policy::default();
        assert!(ini.classic(&d.ltk, &p).is_err());
        p.reuse_classic_metadata = true;
        ini.general(true, Some(Identity::Public)).unwrap();
        ini.classic(&d.ltk, &p).unwrap();
        ini.le(&d, false, &p, "5.85").unwrap();
        let bytes = ini.render().unwrap();
        assert!(
            bytes.as_slice()
                == text
                    .replace(OTHER, KEY)
                    .replace("0x0807060504030201", "72623859790382856")
                    .as_bytes()
        );
        let spawn = crate::TEST_SPAWN.write().unwrap();
        let mut child = Command::new("python3")
            .arg("tests/glib_check.py")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        drop(spawn);
        child.stdin.take().unwrap().write_all(&bytes).unwrap();
        assert!(child.wait().unwrap().success());
    }
    #[test]
    fn evidence_requires_real_peer_keys_and_the_selected_role() {
        let mut d = le();
        let mut p = Policy::default();
        for byte in [0, 0xff, 7] {
            // A palindromic IRK has unambiguous byte order even without a
            // match. That is not evidence that the peer is the same.
            d.irk = Some(Key16([byte; 16]));
            let other = if byte == 7 { 8 } else { byte };
            let text = format!(
                "{}[IdentityResolvingKey]\nKey={}\n",
                group(SLAVE),
                encode_key(&Key16([other; 16])).0.as_str()
            );
            let ini = Ini::parse(text.as_bytes()).unwrap();
            let evidence = ini.le_evidence(&d, &p).unwrap();
            assert!(evidence.ltk == Comparison::Missing && evidence.irk == Comparison::Different);
        }
        p.le_role = Some(Role::Peripheral);
        let ini = Ini::parse(group(SLAVE).as_bytes()).unwrap();
        assert!(ini.le_evidence(&d, &p).unwrap().ltk == Comparison::Same);
    }
    #[test]
    fn authentication_requires_proof_and_rejects_downgrades() {
        let mut d = le();
        d.auth = None;
        assert!(authentication(&d, None, None).is_err());
        let mut ini = Ini::parse(group(CENTRAL).as_bytes()).unwrap();
        ini.le(&d, false, &Policy::default(), "5.85").unwrap();
        d.auth = Some(0);
        assert!(ini.le(&d, false, &Policy::default(), "5.85").is_err());
        d.auth = Some(3);
        assert!(authentication(&d, None, None).is_err());
        d.auth = Some(0);
        d.ediv = 0;
        d.rand = 0;
        assert_eq!(authentication(&d, None, None).unwrap(), 0);
        d.auth_req = Some(12);
        assert_eq!(authentication(&d, None, None).unwrap(), 2);
        assert!(authentication(&d, None, Some(3)).is_err());
        d.enc_size = 15;
        assert!(authentication(&d, None, None).is_err());
        d.auth_req = None;
        d.auth = Some(1);
        assert!(ini.le(&d, false, &Policy::default(), "5.85").is_err());
    }
    #[test]
    fn aliases_role_and_sc() {
        let mut p = Policy::default();
        let mut d = le();
        let mut ini = Ini::parse(group(SLAVE).as_bytes()).unwrap();
        assert!(ini.le(&d, false, &p, "5.85").is_err());
        p.le_role = Some(Role::Peripheral);
        ini.le(&d, false, &p, "5.85").unwrap();
        let after = ini.render().unwrap();
        let both = Ini::parse(&after).unwrap();
        assert!(both.has(PERIPHERAL) && both.has(SLAVE) && !both.has(CENTRAL));
        let mut old = Ini::parse(b"").unwrap();
        old.le(&d, false, &p, "5.55").unwrap();
        assert!(!Ini::parse(&old.render().unwrap()).unwrap().has(PERIPHERAL));
        let bad = group(SLAVE) + &group(PERIPHERAL).replace(KEY, OTHER);
        assert!(
            Ini::parse(bad.as_bytes())
                .unwrap()
                .le(&d, false, &p, "5.85")
                .is_err()
        );
        d.ediv = 0;
        d.rand = 0;
        d.auth = Some(3);
        p.le_role = None;
        assert!(
            Ini::parse(group(SLAVE).as_bytes())
                .unwrap()
                .le(&d, false, &p, "5.85")
                .is_err()
        );
        let sc = format!(
            "[SlaveLongTermKey]\nKey={OTHER}\nAuthenticated=2\nEncSize=16\nRand=0\nEDiv=0\n"
        );
        let mut ini = Ini::parse(sc.as_bytes()).unwrap();
        ini.le(&d, false, &p, "5.85").unwrap();
        let result = Ini::parse(&ini.render().unwrap()).unwrap();
        for g in [CENTRAL, SLAVE, PERIPHERAL] {
            assert!(result.key(g).unwrap() == d.ltk)
        }
    }
    #[test]
    fn damaged_ini_and_signatures() {
        for s in [
            "[linkkey]\n",
            "[LinkKey]\nkey=X",
            "[a]\n[a]",
            "[a]\nx=1\nx=2",
            "[a]\nnope",
            "[a]\n\0",
            "[a]\rkey=x",
            "no=group",
        ] {
            assert!(Ini::parse(s.as_bytes()).is_err())
        }
        assert!(Ini::parse(&[255]).is_err());
        let mut p = Policy::default();
        p.le_role = Some(Role::Central);
        let mut d = le();
        let text = format!("[LocalSignatureKey]\nKey={OTHER}\nCounter=999\nAuthenticated=true\n");
        let mut ini = Ini::parse(text.as_bytes()).unwrap();
        assert!(ini.le(&d, false, &p, "5.85").is_err());
        d.local = Some(d.ltk.clone());
        assert!(ini.le(&d, false, &p, "5.85").is_err());
        assert!(Ini::parse(b"").unwrap().le(&d, false, &p, "5.85").is_err());
        p.allow_encryption_only = true;
        let mut ok = Ini::parse(b"").unwrap();
        ok.le(&d, false, &p, "5.85").unwrap();
        assert!(!Ini::parse(&ok.render().unwrap()).unwrap().has(LOCAL));
        assert!(Ini::parse(b"").unwrap().le(&d, true, &p, "5.85").is_err());
    }
}
