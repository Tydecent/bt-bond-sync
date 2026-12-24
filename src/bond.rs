use crate::{Result, SyncError::*};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};
use zeroize::{Zeroize, Zeroizing};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub struct Mac(pub [u8; 6]);
pub fn parse_mac(input: &str) -> Result<Mac> {
    let invalid = Usage("MAC 地址无效");
    if !input.is_ascii()
        || !(input.len() == 12
            || (input.len() == 17
                && input.split(':').count() == 6
                && input.split(':').all(|s| s.len() == 2)))
    {
        return Err(invalid);
    }
    let bytes = input.replace(':', "");
    if bytes.len() != 12 || !bytes.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid);
    }
    let mut out = [0; 6];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&bytes[2 * i..2 * i + 2], 16).map_err(|_| invalid)?;
    }
    if out == [0; 6] || out == [255; 6] {
        return Err(invalid);
    }
    Ok(Mac(out))
}
impl FromStr for Mac {
    type Err = crate::SyncError;
    fn from_str(s: &str) -> Result<Self> {
        parse_mac(s)
    }
}
pub fn windows_mac(mac: Mac) -> String {
    mac.0.iter().map(|x| format!("{x:02x}")).collect()
}
pub fn bluez_mac(mac: Mac) -> String {
    mac.0.map(|b| format!("{b:02X}")).join(":")
}
impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&bluez_mac(*self))
    }
}
#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Identity {
    Public,
    Static,
}
impl Identity {
    pub fn name(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Static => "static",
        }
    }
    pub fn check(self, mac: Mac) -> Result<()> {
        let [a, b, c, d, e, f] = mac.0;
        let suffix = [a & 63, b, c, d, e, f];
        if self == Self::Static
            && (a >> 6 != 3 || suffix == [0; 6] || suffix == [63, 255, 255, 255, 255, 255])
        {
            return Err(Reject("随机地址不是有效的 static 身份，不能用 RPA 建目录"));
        }
        Ok(())
    }
}
#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum IrkOrder {
    Direct,
    Reverse,
}
#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Central,
    Peripheral,
}

#[derive(PartialEq, Eq, Clone)]
pub struct Key16(pub [u8; 16]);
impl Drop for Key16 {
    fn drop(&mut self) {
        self.0.zeroize()
    }
}
impl Key16 {
    pub fn from_hex(hex: &str) -> Result<Self> {
        let bad = Reject("BlueZ 密钥格式错误");
        if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad);
        }
        let mut key = Self([0; 16]);
        for (n, b) in key.0.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hex[2 * n..2 * n + 2], 16).map_err(|_| bad)?
        }
        Ok(key)
    }
    fn reversed(&self) -> Self {
        let mut v = self.clone();
        v.0.reverse();
        v
    }
    pub fn usable_evidence(&self) -> bool {
        self.0 != [0; 16] && self.0 != [0xff; 16]
    }
    pub fn matching_order(&self, existing: &Self) -> Option<IrkOrder> {
        if self == existing {
            Some(IrkOrder::Direct)
        } else if self.reversed() == *existing {
            Some(IrkOrder::Reverse)
        } else {
            None
        }
    }
}
pub struct SecretHex(pub Zeroizing<String>);
pub fn encode_key(key: &Key16) -> SecretHex {
    use std::fmt::Write;
    let mut s = Zeroizing::new(String::with_capacity(32));
    for b in key.0.iter() {
        write!(&mut *s, "{b:02X}").expect("write to string")
    }
    SecretHex(s)
}
pub fn encode_irk(key: &Key16, order: IrkOrder) -> SecretHex {
    match order {
        IrkOrder::Direct => encode_key(key),
        IrkOrder::Reverse => encode_key(&key.reversed()),
    }
}
pub fn resolve_irk_order(
    raw: &Key16,
    existing: Option<&Key16>,
    evidence: Option<IrkOrder>,
) -> Result<IrkOrder> {
    if raw == &raw.reversed() {
        return Ok(IrkOrder::Direct);
    }
    let inferred = existing.and_then(|k| raw.matching_order(k));
    if inferred.is_some() && evidence.is_some() && inferred != evidence {
        return Err(Reject("irk_order 与已有 IRK 证据冲突"));
    }
    inferred
        .or(evidence)
        .ok_or(Reject("缺少独立的 irk_order 证据"))
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum, Default, Debug)]
pub enum Transport {
    #[default]
    Auto,
    Classic,
    Le,
}
impl Transport {
    pub fn includes(self, t: Self) -> bool {
        self == Self::Auto || self == t
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Classic => "classic",
            Self::Le => "le",
        }
    }
}
#[derive(PartialEq, Eq)]
pub struct LeData {
    pub ltk: Key16,
    pub ediv: u16,
    pub rand: u64,
    pub enc_size: u8,
    pub auth: Option<u8>,
    pub auth_req: Option<u32>,
    pub irk: Option<Key16>,
    pub local: Option<Key16>,
    pub remote: Option<Key16>,
}
// Missing identity metadata stays unknown until peer-specific evidence is checked.
pub struct WinLeBond {
    pub subkey: Mac,
    pub address: Option<Mac>,
    pub kind: Option<Identity>,
    pub pnp_verified: bool,
    pub data: LeData,
}
pub struct WinBond {
    pub adapter: Mac,
    pub peer: Mac,
    pub classic: Option<Key16>,
    pub le: Option<WinLeBond>,
}
pub struct RejectedRecord {
    pub adapter: Mac,
    pub peer: Mac,
    pub subkey: Option<Mac>,
    pub transport: Transport,
    pub reason: &'static str,
    pub shadow: bool,
    pub kind: Option<Identity>,
}
#[derive(Default)]
pub struct BondInventory {
    pub set: u16,
    pub adapters: std::collections::BTreeSet<Mac>,
    pub records: Vec<WinBond>,
    pub rejected: Vec<RejectedRecord>,
    pub names: std::collections::BTreeMap<Mac, String>,
    // Unscoped Devices metadata. Only fixed, redacted labels, never evidence.
    pub device_hints: std::collections::BTreeMap<Mac, String>,
}

// Device names and volume labels are untrusted display text. Keep them
// single-line and safe for both terminals and a GKeyFile string.
pub fn display_name(raw: &str) -> Option<String> {
    let name = raw.trim_end_matches('\0').trim();
    if name.is_empty()
        || name.len() > 248
        || name.chars().any(|c| {
            c.is_control()
                || matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{200e}'|'\u{200f}')
        })
    {
        return None;
    }
    if name.chars().filter(char::is_ascii_hexdigit).count() >= 32 {
        return None;
    }
    Some(name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mac_formats_and_static_bits() {
        let a = parse_mac("AA:01:02:03:04:05").unwrap();
        assert_eq!(windows_mac(a), "aa0102030405");
        assert_eq!(bluez_mac(a), "AA:01:02:03:04:05");
        for s in [
            "gg0000000000",
            "000000000000",
            "ff:ff:ff:ff:ff:ff",
            "ff:ff:fff:f:ff:ff",
            "112233445566 ",
            "+10203040506",
            "11-22-33-44-55-66",
            "é0102030405",
        ] {
            assert!(parse_mac(s).is_err())
        }
        for s in [
            "400000000001",
            "c00000000000",
            "000000000001",
            "8123456789ab",
        ] {
            assert!(Identity::Static.check(parse_mac(s).unwrap()).is_err())
        }
        assert!(
            Identity::Static
                .check(parse_mac("c00000000001").unwrap())
                .is_ok()
        );
    }
    #[test]
    fn order_requires_evidence() {
        let k = Key16(std::array::from_fn(|n| n as u8));
        let r = k.reversed();
        assert!(encode_key(&k).0.as_str() == "000102030405060708090A0B0C0D0E0F");
        assert!(encode_irk(&k, IrkOrder::Reverse).0.as_str() == "0F0E0D0C0B0A09080706050403020100");
        assert!(resolve_irk_order(&k, None, None).is_err());
        assert!(resolve_irk_order(&k, Some(&k), None).unwrap() == IrkOrder::Direct);
        assert!(resolve_irk_order(&k, Some(&r), None).unwrap() == IrkOrder::Reverse);
        assert!(resolve_irk_order(&k, Some(&r), Some(IrkOrder::Direct)).is_err());
        assert!(resolve_irk_order(&Key16([7; 16]), None, None).is_ok());
    }
}
