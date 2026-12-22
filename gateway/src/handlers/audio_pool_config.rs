use serde::Deserialize;
use std::collections::{HashMap, HashSet};

const MAX_SUPPLIERS: usize = 4;

#[derive(Debug, thiserror::Error)]
#[error("per_supplier_limit must be 1 while receivers support one session per gateway")]
pub(super) struct UnsupportedSupplierLimit;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SupplierPin {
    pub supplier_id: String,
    pub supplier_public_hex: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PinSettings {
    pub pin_id: String,
    pub requesters: Vec<Requester>,
    #[serde(default)]
    pub qwen_mandarin_requesters: Vec<QwenRequester>,
    /// The Qwen Macs every requester's automatic note asks first, in order.
    #[serde(default)]
    pub qwen_suppliers: Vec<SupplierPin>,
    #[serde(default = "one")]
    pub per_supplier_limit: usize,
    /// Distinct hosts across the primary, the fallbacks and `qwen_suppliers`.
    #[serde(skip)]
    pub automatic_hosts: usize,
}

fn one() -> usize {
    1
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Requester {
    pub device_id: String,
    pub grant_sha256: String,
    #[serde(default)]
    pub fallback_suppliers: Vec<SupplierPin>,
}

/// A separate bearer and complete, ordered list of locally approved PIN suppliers.
/// The pilot primary and the requester's Whisper backups are never inherited.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct QwenRequester {
    pub device_id: String,
    pub grant_sha256: String,
    pub suppliers: Vec<SupplierPin>,
}

pub(super) fn decode(value: &str) -> anyhow::Result<[u8; 32]> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes)
        .map_err(|_| anyhow::anyhow!("invalid audio configuration"))?;
    anyhow::ensure!(bytes != [0; 32], "empty audio configuration field");
    Ok(bytes)
}

impl PinSettings {
    pub fn parse(raw: &[u8], pilot: [u8; 32], primary: &SupplierPin) -> anyhow::Result<Self> {
        anyhow::ensure!(
            raw.len() <= 128 * 1024,
            "private audio configuration too large"
        );
        let mut config: Self = serde_json::from_slice(raw)
            .map_err(|_| anyhow::anyhow!("invalid private audio configuration"))?;
        anyhow::ensure!(uuid::Uuid::parse_str(&config.pin_id)?.to_string() == config.pin_id);
        anyhow::ensure!(
            (1..=64).contains(&(config.requesters.len() + config.qwen_mandarin_requesters.len()))
        );
        anyhow::ensure!(config.per_supplier_limit == 1, UnsupportedSupplierLimit);
        let primary_id = decode(&primary.supplier_id)?;
        let mut hosts = HashMap::from([(primary_id, decode(&primary.supplier_public_hex)?)]);
        let mut grants = HashSet::from([pilot]);
        let mut policies = HashSet::new();
        let whisper = config
            .requesters
            .iter()
            .map(|r| (false, &r.device_id, &r.grant_sha256, &r.fallback_suppliers));
        let qwen = config
            .qwen_mandarin_requesters
            .iter()
            .map(|r| (true, &r.device_id, &r.grant_sha256, &r.suppliers));
        let mut automatic = HashSet::from([primary_id]);
        let mut pin = |route: &mut HashSet<[u8; 32]>, backup: &SupplierPin| {
            let id = decode(&backup.supplier_id)?;
            let key = decode(&backup.supplier_public_hex)?;
            anyhow::ensure!(backup.supplier_id == hex::encode(id) && route.insert(id));
            anyhow::ensure!(backup.supplier_public_hex == hex::encode(key));
            anyhow::ensure!(hosts.insert(id, key).is_none_or(|old| old == key));
            anyhow::ensure!(hosts.len() <= MAX_SUPPLIERS);
            Ok(id)
        };
        for (explicit, device_id, grant_sha256, suppliers) in whisper.chain(qwen) {
            let device = decode(device_id)?;
            anyhow::ensure!(
                hex::encode(device) == *device_id && policies.insert((explicit, device))
            );
            anyhow::ensure!(grants.insert(decode(grant_sha256)?));
            let mut route = if explicit {
                anyhow::ensure!((1..=MAX_SUPPLIERS).contains(&suppliers.len()));
                HashSet::new()
            } else {
                anyhow::ensure!(suppliers.len() < MAX_SUPPLIERS);
                HashSet::from([primary_id])
            };
            for backup in suppliers {
                let id = pin(&mut route, backup)?;
                if !explicit {
                    automatic.insert(id);
                }
            }
        }
        // Not a requester's route: a primary or fallback may stand here too.
        anyhow::ensure!(config.qwen_suppliers.len() <= MAX_SUPPLIERS);
        let mut shared = HashSet::new();
        for supplier in &config.qwen_suppliers {
            automatic.insert(pin(&mut shared, supplier)?);
        }
        anyhow::ensure!(policies
            .iter()
            .all(|(_, device)| !hosts.contains_key(device)));
        anyhow::ensure!(hosts.values().collect::<HashSet<_>>().len() == hosts.len());
        config.automatic_hosts = automatic.len();
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn primary() -> SupplierPin {
        SupplierPin {
            supplier_id: "11".repeat(32),
            supplier_public_hex: "22".repeat(32),
        }
    }

    fn backup(id: u8, key: u8) -> Value {
        json!({"supplier_id": hex::encode([id; 32]), "supplier_public_hex": hex::encode([key; 32])})
    }

    fn settings() -> Value {
        json!({"pin_id": "00000000-0000-4000-8000-000000000001",
        "requesters": [
            {"device_id":"33".repeat(32), "grant_sha256":"44".repeat(32),
             "fallback_suppliers":[backup(0x55,0x66),backup(0x77,0x88)]},
            {"device_id":"99".repeat(32), "grant_sha256":"aa".repeat(32)}
        ]})
    }

    fn parse(value: &Value) -> anyhow::Result<PinSettings> {
        PinSettings::parse(&serde_json::to_vec(value)?, [0xcc; 32], &primary())
    }

    #[test]
    fn ordered_backups_are_explicit_per_requester() {
        let config = parse(&settings()).unwrap();
        assert_eq!(config.per_supplier_limit, 1);
        let ordered: Vec<_> = config.requesters[0]
            .fallback_suppliers
            .iter()
            .map(|s| s.supplier_id.clone())
            .collect();
        assert_eq!(ordered, ["55".repeat(32), "77".repeat(32)]);
        assert!(config.requesters[1].fallback_suppliers.is_empty());
        let mut valid = settings();
        valid["requesters"][1]["fallback_suppliers"] = json!([backup(0x77, 0x88)]);
        assert!(parse(&valid).is_ok());
    }

    #[test]
    fn qwen_routes_require_distinct_grants_and_explicit_suppliers() {
        let mut valid = settings();
        let qwen = json!({"device_id":"33".repeat(32), "grant_sha256":"dd".repeat(32), "suppliers":[backup(0x77,0x88)]});
        valid["qwen_mandarin_requesters"] = json!([qwen]);
        assert!(parse(&valid).is_ok());
        for (field, bad) in [
            ("grant_sha256", json!("44".repeat(32))),
            ("grant_sha256", json!("cc".repeat(32))),
            ("device_id", json!("77".repeat(32))),
            ("suppliers", json!([])),
            ("suppliers", json!([backup(0x77, 0x87)])),
            ("suppliers", json!([backup(0x77, 0x88), backup(0x77, 0x88)])),
        ] {
            let mut invalid = valid.clone();
            invalid["qwen_mandarin_requesters"][0][field] = bad;
            assert!(parse(&invalid).is_err(), "{field}");
        }
        valid["requesters"] = json!([]);
        assert!(parse(&valid).is_ok());
    }

    #[test]
    fn receiver_limit_applies_to_every_route() {
        for backups in [true, false] {
            let mut config = settings();
            if !backups {
                config["requesters"][0]["fallback_suppliers"] = json!([]);
            }
            for limit in [2, 3] {
                config["per_supplier_limit"] = json!(limit);
                assert!(parse(&config)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("per_supplier_limit must be 1"));
            }
        }
    }

    #[test]
    fn invalid_pools_fail_closed() {
        for bad in [
            json!([backup(0x11, 0x90)]),
            json!([backup(0x55, 0x22)]),
            json!([backup(0x55, 0x66), backup(0x55, 0x66)]),
            json!([backup(0x99, 0x66)]),
            json!([backup(0x55, 0)]),
            json!([{"supplier_id":"*","supplier_public_hex":"88".repeat(32)}]),
            json!([{"supplier_id":"55".repeat(32),"supplier_public_hex":"88".repeat(32),"public":true}]),
            json!([backup(1, 2), backup(3, 4), backup(5, 6), backup(7, 8)]),
            Value::Null,
        ] {
            let mut config = settings();
            config["requesters"][0]["fallback_suppliers"] = bad;
            assert!(parse(&config).is_err());
        }
        for limit in [json!(0), json!(3), json!(-1), json!("unlimited")] {
            let mut config = settings();
            config["per_supplier_limit"] = limit;
            assert!(parse(&config).is_err());
        }
        let mut config = settings();
        for conflicting in [
            json!([backup(0x55, 0x23)]),
            json!([backup(0x12, 0x66)]),
            json!([backup(1, 2), backup(3, 4)]),
        ] {
            config["requesters"][1]["fallback_suppliers"] = conflicting;
            assert!(parse(&config).is_err());
        }
        assert!(PinSettings::parse(&vec![b' '; 128 * 1024 + 1], [0xcc; 32], &primary()).is_err());
    }

    fn ids(pins: &[SupplierPin]) -> Vec<String> {
        pins.iter().map(|s| s.supplier_id.clone()).collect()
    }

    #[test]
    fn the_shared_qwen_list_parses_in_order_and_joins_the_whole_file_rules() {
        // Today's file: no field, or an empty list, parse alike.
        let mut empty = settings();
        empty["qwen_suppliers"] = json!([]);
        for config in [parse(&settings()).unwrap(), parse(&empty).unwrap()] {
            assert!(config.qwen_suppliers.is_empty());
            assert_eq!(config.per_supplier_limit, 1);
            assert_eq!(config.pin_id, "00000000-0000-4000-8000-000000000001");
            let requesters: Vec<_> = config
                .requesters
                .iter()
                .map(|r| r.device_id.clone())
                .collect();
            assert_eq!(requesters, ["33".repeat(32), "99".repeat(32)]);
            assert_eq!(
                ids(&config.requesters[0].fallback_suppliers),
                ["55".repeat(32), "77".repeat(32)]
            );
            assert!(config.qwen_mandarin_requesters.is_empty());
            // The primary and the two fallbacks.
            assert_eq!(config.automatic_hosts, 3);
        }
        // Hosts so far: 0x11 (primary), 0x55, 0x77.
        let mut valid = settings();
        valid["qwen_suppliers"] = json!([backup(0xab, 0xcd)]);
        let config = parse(&valid).unwrap();
        assert_eq!(ids(&config.qwen_suppliers), ["ab".repeat(32)]);
        assert_eq!(config.automatic_hosts, 4);
        // The primary and a fallback may stand in the list, with the same key.
        valid["qwen_suppliers"] =
            json!([backup(0x77, 0x88), backup(0x11, 0x22), backup(0x55, 0x66)]);
        let config = parse(&valid).unwrap();
        assert_eq!(
            ids(&config.qwen_suppliers),
            ["77".repeat(32), "11".repeat(32), "55".repeat(32)]
        );
        assert_eq!(config.automatic_hosts, 3);
        valid["qwen_suppliers"] = json!([
            backup(0x11, 0x22),
            backup(0x55, 0x66),
            backup(0x77, 0x88),
            backup(0xab, 0xcd)
        ]);
        assert!(parse(&valid).is_ok());
        for bad in [
            // Five entries.
            json!([
                backup(0x11, 0x22),
                backup(0x55, 0x66),
                backup(0x77, 0x88),
                backup(0xab, 0xcd),
                backup(0x11, 0x22)
            ]),
            // A duplicate.
            json!([backup(0xab, 0xcd), backup(0xab, 0xcd)]),
            // A second key for a known id.
            json!([backup(0x55, 0x67)]),
            json!([backup(0x11, 0x23)]),
            // A key of another host.
            json!([backup(0xab, 0x66)]),
            // A fifth distinct host.
            json!([backup(0xab, 0xcd), backup(0xbc, 0xde)]),
            // A requester device.
            json!([backup(0x33, 0x34)]),
            json!([backup(0x99, 0x9a)]),
            // Malformed entries and lists.
            json!([backup(0xab, 0)]),
            json!([{"supplier_id":"AB".repeat(32),"supplier_public_hex":"cd".repeat(32)}]),
            json!([{"supplier_id":"ab".repeat(32),"supplier_public_hex":"CD".repeat(32)}]),
            json!([{"supplier_id":"ab".repeat(32)}]),
            json!([{"supplier_id":"ab".repeat(32),"supplier_public_hex":"cd".repeat(32),"languages":["auto"]}]),
            json!({"supplier_id":"ab".repeat(32),"supplier_public_hex":"cd".repeat(32)}),
            Value::Null,
        ] {
            let mut config = settings();
            config["qwen_suppliers"] = bad.clone();
            assert!(parse(&config).is_err(), "{bad}");
        }
        // An explicit route's host counts toward the four, as for every list.
        let mut config = settings();
        config["qwen_mandarin_requesters"] = json!([{"device_id":"33".repeat(32), "grant_sha256":"dd".repeat(32), "suppliers":[backup(0xbc, 0xde)]}]);
        config["qwen_suppliers"] = json!([backup(0xbc, 0xde)]);
        assert!(parse(&config).is_ok());
        config["qwen_suppliers"] = json!([backup(0xab, 0xcd)]);
        assert!(parse(&config).is_err());
    }

    #[test]
    fn the_shared_list_is_no_requester_and_does_not_count_toward_sixty_four() {
        let requesters: Vec<_> = (0..64u8)
            .map(|i| {
                json!({"device_id": hex::encode([[i; 16], [0x01; 16]].concat()),
                    "grant_sha256": hex::encode([[i; 16], [0x02; 16]].concat())})
            })
            .collect();
        let mut config =
            json!({"pin_id": "00000000-0000-4000-8000-000000000001", "requesters": requesters});
        config["qwen_suppliers"] = json!([
            backup(0x55, 0x66),
            backup(0x77, 0x88),
            backup(0xab, 0xcd),
            backup(0x11, 0x22)
        ]);
        assert_eq!(parse(&config).unwrap().requesters.len(), 64);
        config["qwen_suppliers"] = json!([]);
        config["requesters"] = json!([]);
        assert!(parse(&config).is_err());
    }
}
