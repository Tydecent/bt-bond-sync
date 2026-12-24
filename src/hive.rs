use crate::{Result, SyncError::*, bond::*, source::OpenedHive, warn};
use notatin::{
    cell_key_node::CellKeyNode as Node, cell_key_value::CellKeyValue as RegistryValue,
    cell_value::CellValue, parser::Parser, parser_builder::ParserBuilder,
};
use std::{
    collections::BTreeMap,
    io::{Read, Seek},
    os::unix::fs::MetadataExt,
};
use zeroize::Zeroizing;

const VALUE: crate::SyncError = Reject("注册表值类型、长度或数值范围错误");
fn content(value: &RegistryValue, ty: u32, len: u32) -> Result<CellValue> {
    if value.detail.data_type_raw() != ty
        || value.detail.data_size_raw() & 0x7fff_ffff != len
        || value.logs.has_logs()
        || value.detail.size() >= 0
    {
        return Err(VALUE);
    }
    let (v, logs) = value.get_content();
    if logs.is_some() {
        return Err(VALUE);
    }
    Ok(v)
}
pub fn decode_key16(value: &RegistryValue) -> Result<Key16> {
    if let CellValue::Binary(bytes) = content(value, 3, 16)? {
        return Ok(Key16(
            Zeroizing::new(bytes)
                .as_slice()
                .try_into()
                .map_err(|_| VALUE)?,
        ));
    }
    Err(VALUE)
}
fn dword(value: &RegistryValue) -> Result<u32> {
    if let CellValue::U32(n) = content(value, 4, 4)? {
        Ok(n)
    } else {
        Err(VALUE)
    }
}
pub fn decode_ediv(value: &RegistryValue) -> Result<u16> {
    dword(value)?.try_into().map_err(|_| VALUE)
}
pub fn decode_erand(value: &RegistryValue) -> Result<u64> {
    if let CellValue::U64(n) = content(value, 11, 8)? {
        Ok(n)
    } else {
        Err(VALUE)
    }
}

fn values(node: &Node) -> Result<BTreeMap<String, RegistryValue>> {
    let mut map = BTreeMap::new();
    for v in node.value_iter() {
        if map
            .insert(v.detail.value_name().to_ascii_lowercase(), v)
            .is_some()
        {
            return Err(Hive);
        }
    }
    if map.len() != node.detail.number_of_key_values() as usize
        || node.logs.has_logs()
        || node.detail.size() >= 0
    {
        return Err(Hive);
    }
    Ok(map)
}
fn children(parser: &mut Parser, node: &mut Node) -> Result<BTreeMap<String, Node>> {
    let mut map = BTreeMap::new();
    for child in node.read_sub_keys(parser) {
        if child.detail.size() >= 0
            || map
                .insert(child.key_name.to_ascii_lowercase(), child)
                .is_some()
        {
            return Err(Hive);
        }
    }
    if node.logs.has_logs()
        || parser.get_parse_logs().has_logs()
        || node.detail.size() >= 0
        || map.len() != node.detail.number_of_sub_keys() as usize
    {
        return Err(Hive);
    }
    Ok(map)
}
fn le_data(vals: &BTreeMap<String, RegistryValue>) -> Result<LeData> {
    let need = |name: &str| vals.get(name).ok_or(Reject("BLE 必填字段缺失"));
    let key = |name: &str| vals.get(name).map(decode_key16).transpose();
    let auth = vals.get("authenticated").map(dword).transpose()?;
    let auth_req = vals.get("authreq").map(dword).transpose()?;
    let enc_size = dword(need("keylength")?)?;
    if !(7..=16).contains(&enc_size) || auth.is_some_and(|a| a > 3) {
        return Err(VALUE);
    }
    let data = LeData {
        ltk: decode_key16(need("ltk")?)?,
        ediv: decode_ediv(need("ediv")?)?,
        rand: decode_erand(need("erand")?)?,
        enc_size: enc_size as u8,
        auth: auth.map(|v| v as u8),
        auth_req,
        irk: key("irk")?,
        local: key("csrk")?,
        remote: key("csrkinbound")?,
    };
    if data.auth.is_some_and(|a| a >= 2) && !data.sc_parameters() {
        return Err(Reject("SC 参数冲突"));
    }
    Ok(data)
}
impl LeData {
    pub fn sc_parameters(&self) -> bool {
        self.ediv == 0 && self.rand == 0 && self.enc_size == 16
    }
}
fn address(v: &RegistryValue) -> Result<Mac> {
    let n = decode_erand(v)?;
    if n >> 48 != 0 {
        return Err(VALUE);
    }
    parse_mac(&format!("{n:012x}")).map_err(|_| VALUE)
}

// Devices has no adapter component and can contain scan results. Show the
// declared layout for a small allowlist, never dump names or arbitrary data.
fn device_hint(mac: Mac, fields: &BTreeMap<String, RegistryValue>) -> String {
    let mut hints = Vec::new();
    for name in ["LEAddressType", "AddressType", "LEAddress", "Address"] {
        let Some(v) = fields.get(&name.to_ascii_lowercase()) else {
            continue;
        };
        let ty = v.detail.data_type_raw();
        let len = v.detail.data_size_raw() & 0x7fff_ffff;
        let label = match ty {
            3 => "REG_BINARY",
            4 => "REG_DWORD",
            11 => "REG_QWORD",
            _ => "other",
        };
        let value = if name.ends_with("Type") {
            match dword(v) {
                Ok(0) => "=0",
                Ok(1) => "=1",
                Ok(_) => "=other",
                Err(_) => "",
            }
        } else {
            match address(v) {
                Ok(a) if a == mac => "=same",
                Ok(_) => "=different",
                Err(_) => "",
            }
        };
        hints.push(format!("{name}:{label}/{len}{value}"));
    }
    if hints.is_empty() {
        "无候选字段".into()
    } else {
        hints.join(",")
    }
}

fn read_le(inv: &mut BondInventory, adapter: Mac, subkey: Mac, node: &Node) -> Result<()> {
    let vals = values(node)?;
    let address = vals
        .get("address")
        .map(address)
        .transpose()
        .map_err(|_| Reject("Keys.Address 无效，需合法 48 位地址的 REG_QWORD"));
    let kind = vals
        .get("addresstype")
        .map(|v| match dword(v)? {
            0 => Ok(Identity::Public),
            1 => Ok(Identity::Static),
            _ => Err(VALUE),
        })
        .transpose()
        .map_err(|_| Reject("Keys.AddressType 无效，需 REG_DWORD 0 或 1"));
    let peer = address.as_ref().ok().copied().flatten().unwrap_or(subkey);
    let shadow = vals.get("irk").is_some_and(|v| decode_key16(v).is_ok())
        && vals
            .keys()
            .all(|name| matches!(name.as_str(), "address" | "addresstype" | "irk"));
    let parsed = (|| {
        let address = address?;
        let kind = kind?;
        if let (Some(_), Some(k)) = (address, kind) {
            k.check(peer)?
        }
        if node.detail.number_of_sub_keys() != 0
            || vals.keys().any(|k| k != "ltk" && k.contains("ltk"))
        {
            return Err(Reject("未验证的嵌套或独立 LTK 布局"));
        }
        Ok(WinLeBond {
            subkey,
            address,
            kind,
            pnp_verified: false,
            data: le_data(&vals)?,
        })
    })();
    match parsed {
        Ok(le) => inv.records.push(WinBond {
            adapter,
            peer,
            le: Some(le),
            classic: None,
        }),
        Err(err) => inv.rejected.push(RejectedRecord {
            adapter,
            peer,
            subkey: Some(subkey),
            transport: Transport::Le,
            kind: kind.ok().flatten(),
            reason: match err {
                Reject(s) => s,
                _ => "无效 BLE 记录",
            },
            shadow: shadow
                && address.is_ok()
                && kind.is_ok()
                && node.detail.number_of_sub_keys() == 0,
        }),
    }
    Ok(())
}
fn friendly_name(v: &RegistryValue) -> Option<String> {
    let len = v.detail.data_size_raw() & 0x7fff_ffff;
    if len == 0 || len > 512 {
        return None;
    }
    match v.detail.data_type_raw() {
        1 => {
            if let CellValue::String(s) = content(v, 1, len).ok()? {
                display_name(&s)
            } else {
                None
            }
        }
        3 => {
            let CellValue::Binary(bytes) = content(v, 3, len).ok()? else {
                return None;
            };
            if let Ok(s) = std::str::from_utf8(&bytes)
                && let Some(name) = display_name(s)
            {
                return Some(name);
            }
            if !bytes.len().is_multiple_of(2) || !bytes.ends_with(&[0, 0]) {
                return None;
            }
            let words: Vec<_> = bytes
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect();
            display_name(&String::from_utf16(&words).ok()?)
        }
        _ => None,
    }
}

// Windows records a LE device's address type as a device property under
// ControlSetNNN\Enum\BTHLE\Dev_<address> (and BTHLEDevice instances). The
// property GUID and propID are documented by Microsoft:
// PKEY_Devices_Aep_Bluetooth_Le_AddressType, byte 0=Public, 1=Random.
// Combine it with the BTHLE UniqueID to bind adapter and address, and only
// accept Random when the address itself is a valid Static Random address.
const PKEY_LE_ADDRESS_TYPE: &str = "{995ef0b0-7eb3-4a8b-b9ce-068bb3f4af69}";

fn le_unique_id(value: &RegistryValue) -> Option<(Mac, Mac)> {
    let len = value.detail.data_size_raw() & 0x7fff_ffff;
    if len == 0 || len > 64 {
        return None;
    }
    let CellValue::String(s) = content(value, 1, len).ok()? else {
        return None;
    };
    let s = s.trim_end_matches('\0');
    if s.len() > 64 || !s.is_ascii() || !s.get(..4)?.eq_ignore_ascii_case("dev_") {
        return None;
    }
    let (adapter, mac) = s[4..].split_once('_')?;
    if mac.contains('_') {
        return None;
    }
    Some((parse_mac(adapter).ok()?, parse_mac(mac).ok()?))
}

fn pnp_address_kind(mac: Mac, value: &RegistryValue) -> Option<Identity> {
    let len = value.detail.data_size_raw() & 0x7fff_ffff;
    if len != 1 || value.logs.has_logs() || value.detail.size() >= 0 {
        return None;
    }
    let (content, logs) = value.get_content();
    if logs.is_some() {
        return None;
    }
    let CellValue::Binary(bytes) = content else {
        return None;
    };
    match bytes.as_slice() {
        [0] => Some(Identity::Public),
        [1] if Identity::Static.check(mac).is_ok() => Some(Identity::Static),
        _ => None,
    }
}

type PnpMap = BTreeMap<(Mac, Mac), Option<Identity>>;

fn record_pnp(map: &mut PnpMap, adapter: Mac, mac: Mac, kind: Option<Identity>) {
    use std::collections::btree_map::Entry;
    match map.entry((adapter, mac)) {
        Entry::Vacant(v) => {
            v.insert(kind);
        }
        Entry::Occupied(mut o) => {
            if *o.get() != kind {
                o.insert(None);
            }
        }
    }
}

fn read_pnp_instance(parser: &mut Parser, mut instance: Node, key_mac: Mac, map: &mut PnpMap) {
    let Ok(mut subkeys) = children(parser, &mut instance) else {
        return;
    };
    let Some(params) = subkeys.remove("device parameters") else {
        return;
    };
    let Ok(param_values) = values(&params) else {
        return;
    };
    let Some((adapter, mac)) = param_values
        .get("bluetooth_uniqueid")
        .and_then(le_unique_id)
    else {
        return;
    };
    if mac != key_mac {
        return;
    }
    let Some(mut props) = subkeys.remove("properties") else {
        return;
    };
    let Ok(mut property_map) = children(parser, &mut props) else {
        return;
    };
    let Some(mut guid) = property_map.remove(PKEY_LE_ADDRESS_TYPE) else {
        return;
    };
    let Ok(mut ids) = children(parser, &mut guid) else {
        return;
    };
    let Some(prop) = ids.remove("0004") else {
        return;
    };
    let Ok(prop_values) = values(&prop) else {
        return;
    };
    let Some(raw) = prop_values.get("") else {
        return;
    };
    record_pnp(map, adapter, mac, pnp_address_kind(mac, raw));
}

fn read_pnp_device(parser: &mut Parser, mut node: Node, top: &str, map: &mut PnpMap) {
    let Ok(devices) = children(parser, &mut node) else {
        return;
    };
    for (name, mut device) in devices {
        let mac = if top == "bthle" {
            let Some(rest) = name.strip_prefix("dev_") else {
                continue;
            };
            if rest.len() != 12 {
                continue;
            }
            match parse_mac(rest) {
                Ok(mac) => mac,
                Err(_) => continue,
            }
        } else {
            let Some((_, tail)) = name.rsplit_once('_') else {
                continue;
            };
            if tail.len() != 12 {
                continue;
            }
            match parse_mac(tail) {
                Ok(mac) => mac,
                Err(_) => continue,
            }
        };
        let Ok(instances) = children(parser, &mut device) else {
            continue;
        };
        for (_, instance) in instances {
            read_pnp_instance(parser, instance, mac, map);
        }
    }
}

fn read_pnp_identities(parser: &mut Parser, mut enum_node: Node) -> PnpMap {
    let mut map = PnpMap::new();
    let Ok(mut tops) = children(parser, &mut enum_node) else {
        return map;
    };
    for top in ["bthle", "bthledevice"] {
        if let Some(node) = tops.remove(top) {
            read_pnp_device(parser, node, top, &mut map);
        }
    }
    map
}

fn apply_pnp_identities(inv: &mut BondInventory, pnp: &PnpMap) {
    for bond in &mut inv.records {
        let Some(le) = bond.le.as_mut() else {
            continue;
        };
        if le.address.is_some() && le.kind.is_some() {
            continue;
        }
        let candidate = le.address.unwrap_or(le.subkey);
        let Some(Some(kind)) = pnp.get(&(bond.adapter, candidate)) else {
            continue;
        };
        if le.kind.is_some_and(|known| known != *kind) {
            continue;
        }
        if le.address.is_none() {
            le.address = Some(le.subkey);
        }
        if le.kind.is_none() {
            le.kind = Some(*kind);
        }
        le.pnp_verified = true;
    }
}

fn parse_tree(parser: &mut Parser, control_set: Option<u16>) -> Result<BondInventory> {
    let mut root = parser.get_root_key().map_err(|_| Hive)?.ok_or(Hive)?;
    let mut top = children(parser, &mut root)?;
    let current = Source("Select\\Current 不存在或无效");
    let set = if let Some(n) = control_set {
        n
    } else {
        let v = values(top.get("select").ok_or(current)?)?;
        u16::try_from(dword(v.get("current").ok_or(current)?).map_err(|_| current)?)
            .map_err(|_| current)?
    };
    if !(1..=999).contains(&set) {
        return Err(current);
    }
    let mut set_node = top
        .remove(&format!("controlset{set:03}"))
        .ok_or(Source("所选 ControlSet 不存在"))?;
    let mut set_children = children(parser, &mut set_node)?;
    let pnp = match set_children.remove("enum") {
        Some(enum_node) => read_pnp_identities(parser, enum_node),
        None => PnpMap::new(),
    };
    let mut node = set_children
        .remove("services")
        .ok_or(Source("所选 ControlSet 无 BTHPORT 配对树"))?;
    for name in ["bthport", "parameters"] {
        node = children(parser, &mut node)?
            .remove(name)
            .ok_or(Source("所选 ControlSet 无 BTHPORT 配对树"))?
    }
    let mut inv = BondInventory {
        set,
        ..Default::default()
    };
    let mut parameters = children(parser, &mut node)?;
    node = parameters.remove("keys").ok_or(Source(
        "Windows 中没有蓝牙配对记录，请先在 Windows 配对设备",
    ))?;
    // Use this tree only for presentation and diagnostics of Keys records.
    if let Some(mut devices) = parameters.remove("devices") {
        for (name, device) in children(parser, &mut devices)? {
            let Ok(mac) = parse_mac(&name) else { continue };
            let Ok(fields) = values(&device) else {
                inv.device_hints.insert(mac, "无法解析".into());
                continue;
            };
            inv.device_hints.insert(mac, device_hint(mac, &fields));
            if let Some(label) = ["name", "lename"]
                .into_iter()
                .find_map(|k| fields.get(k).and_then(friendly_name))
            {
                inv.names.insert(mac, label);
            }
        }
    }
    for (name, mut node) in children(parser, &mut node)? {
        let Ok(adapter) = parse_mac(&name) else {
            warn("跳过未验证的适配器布局");
            continue;
        };
        if !inv.adapters.insert(adapter) {
            return Err(Source("重复的适配器地址"));
        }
        for (name, v) in values(&node)? {
            let Ok(peer) = parse_mac(&name) else {
                if !matches!(name.as_str(), "centralirk" | "masterirk" | "localirk") {
                    warn("跳过未验证的适配器值")
                }
                continue;
            };
            match decode_key16(&v) {
                Ok(key) => inv.records.push(WinBond {
                    adapter,
                    peer,
                    classic: Some(key),
                    le: None,
                }),
                Err(_) => inv.rejected.push(RejectedRecord {
                    adapter,
                    peer,
                    subkey: None,
                    transport: Transport::Classic,
                    reason: "Classic 值非 16 字节 REG_BINARY",
                    shadow: false,
                    kind: None,
                }),
            }
        }
        for (name, child) in children(parser, &mut node)? {
            let Ok(subkey) = parse_mac(&name) else {
                warn("跳过未验证的设备子键布局");
                continue;
            };
            read_le(&mut inv, adapter, subkey, &child)?
        }
    }
    apply_pnp_identities(&mut inv, &pnp);
    if parser.get_parse_logs().has_logs() {
        return Err(Hive);
    }
    Ok(inv)
}

// notatin buffers the input. Enforce the checked length even if another
// process starts appending to a snapshot after fstat.
struct HiveReader {
    file: std::fs::File,
    length: u64,
    offset: u64,
}
impl Read for HiveReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let max = out
            .len()
            .min(self.length.saturating_sub(self.offset) as usize);
        let got = self.file.read(&mut out[..max])?;
        self.offset += got as u64;
        Ok(got)
    }
}
impl Seek for HiveReader {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.offset = self.file.seek(pos)?;
        Ok(self.offset)
    }
}
pub fn read_bonds(source: &OpenedHive, control_set: Option<u16>) -> Result<BondInventory> {
    let mut file = source.0.try_clone().map_err(|e| Hive.io(e))?;
    let meta = file.metadata().map_err(|e| Hive.io(e))?;
    if !meta.is_file() || !(4096..=512 * 1024 * 1024).contains(&meta.len()) {
        return Err(Hive);
    }
    let mut base = [0; 4096];
    file.rewind()
        .and_then(|_| file.read_exact(&mut base))
        .map_err(|e| Hive.io(e))?;
    let word = |i: usize| u32::from_le_bytes(base[i..i + 4].try_into().unwrap());
    let sum = match (0..508).step_by(4).fold(0, |x, i| x ^ word(i)) {
        0 => 1,
        u32::MAX => u32::MAX - 1,
        x => x,
    };
    let bins = word(40);
    if &base[..4] != b"regf"
        || word(4) != word(8)
        || word(28) != 0
        || word(508) != sum
        || word(20) != 1
        || word(32) != 1
        || bins % 4096 != 0
        || word(36) >= bins
        || u64::from(bins) + 4096 > meta.len()
    {
        return Err(Hive);
    }
    file.rewind().map_err(|_| Hive)?;
    let inv = std::panic::catch_unwind(|| {
        let mut builder = ParserBuilder::from_file(HiveReader {
            file,
            length: meta.len(),
            offset: 0,
        });
        builder.recover_deleted(false);
        // from_file defaults to no console updates and no log replay.
        let mut parser = builder.build().map_err(|_| Hive)?;
        parse_tree(&mut parser, control_set)
    })
    .map_err(|_| Hive)??;
    let end = source.0.metadata().map_err(|_| Hive)?;
    if (meta.len(), meta.ctime(), meta.ctime_nsec()) != (end.len(), end.ctime(), end.ctime_nsec()) {
        return Err(Hive);
    }
    Ok(inv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/SYSTEM");
    fn parse(bytes: &[u8]) -> Result<BondInventory> {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(bytes).unwrap();
        read_bonds(&OpenedHive(f), None)
    }
    fn field(bytes: &[u8], name: &[u8]) -> usize {
        bytes.windows(name.len()).position(|w| w == name).unwrap() - 20
    }
    #[test]
    fn selects_current_and_decodes_all_keys() {
        let inv = parse(FIXTURE).unwrap();
        assert_eq!(inv.set, 2);
        assert_eq!(inv.adapters.len(), 2);
        assert_eq!(inv.rejected.iter().filter(|r| r.shadow).count(), 1);
        let le = &inv.records.iter().find_map(|r| r.le.as_ref()).unwrap().data;
        let bytes = Key16(std::array::from_fn(|n| n as u8));
        assert!(
            le.ltk == bytes
                && le.local.as_ref() == Some(&bytes)
                && le.remote.as_ref() == Some(&bytes)
        );
        assert!(
            inv.records
                .iter()
                .any(|r| r.classic.as_ref() == Some(&bytes))
        );
        assert_eq!(le.ediv, 4660);
        assert_eq!(le.rand, 72623859790382856);
    }
    #[test]
    fn malformed_identity_is_not_missing_metadata() {
        for (name, offset, value) in [
            ("Address", 12, 3u32),
            ("Address", 4, 7),
            ("AddressType", 8, 2),
            ("AddressType", 12, 3),
        ] {
            let mut bytes = FIXTURE.to_vec();
            let p = field(&bytes, name.as_bytes()) + offset;
            bytes[p..p + 4].copy_from_slice(&value.to_le_bytes());
            let inv = parse(&bytes).unwrap();
            let reason = format!("Keys.{name} 无效");
            assert!(
                inv.rejected
                    .iter()
                    .any(|r| !r.shadow && r.reason.starts_with(&reason))
            );
        }
    }
    #[test]
    fn rejects_wrong_vks_including_library_truncation() {
        for (name, offset, n) in [
            ("EDIV", 4, 5u32),
            ("EDIV", 8, 65536),
            ("EDIV", 12, 3),
            ("ERand", 4, 9),
            ("ERand", 12, 3),
            ("lTk", 4, 15),
            ("lTk", 12, 0x1003),
            ("Authenticated", 8, 4),
            ("KeyLength", 8, 6),
        ] {
            let mut buf = FIXTURE.to_vec();
            let p = field(&buf, name.as_bytes()) + offset;
            buf[p..p + 4].copy_from_slice(&n.to_le_bytes());
            assert!(
                parse(&buf).unwrap().rejected.iter().any(|r| !r.shadow),
                "{name} at {offset}"
            );
        }
        let mut buf = FIXTURE.to_vec();
        let p = field(&buf, b"CURRENT");
        buf[p + 8..p + 12].fill(0);
        assert!(matches!(parse(&buf), Err(Source(_))));
    }
    #[test]
    fn damaged_base_and_truncation() {
        for n in [0, 4, 28, 508, 4096] {
            let mut b = FIXTURE.to_vec();
            b[n] ^= 1;
            if n == 4 || n == 28 {
                b[508] ^= 1
            }
            assert!(matches!(parse(&b), Err(Hive)))
        }
        for len in [0, 4095, 4096, FIXTURE.len() - 1] {
            assert!(matches!(parse(&FIXTURE[..len]), Err(Hive)))
        }
    }
}
