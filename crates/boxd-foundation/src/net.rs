//! Deterministic MAC/TAP naming and IP allocation helpers for L2 MicroVMs.

use anyhow::{Result, bail};

/// Derives a unique Linux TAP interface name (<= 15 chars, IFNAMSIZ safe) from a VM id.
pub fn tap_name_for_vm(vm_id: &str) -> Result<String> {
    let clean: String = vm_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if clean.is_empty() {
        bail!("invalid empty vm_id for tap interface");
    }
    let suffix = if clean.len() > 10 {
        &clean[clean.len() - 10..]
    } else {
        &clean
    };
    Ok(format!("tap{suffix}"))
}

/// Allocates a deterministic locally administered MAC address from a slot index (1..=250).
pub fn guest_mac_for_slot(slot: u8) -> Result<String> {
    if slot == 0 || slot > 250 {
        bail!("slot out of range (1..=250): {slot}");
    }
    Ok(format!("06:00:ac:10:00:{slot:02x}"))
}

/// Allocates the matching guest IPv4 address on L1's private L2 bridge (`172.16.0.0/24`).
pub fn guest_ip_for_slot(slot: u8) -> Result<String> {
    if slot < 2 || slot > 250 {
        bail!("guest IP slot out of range (2..=250): {slot}");
    }
    Ok(format!("172.16.0.{slot}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_safe_tap_mac_and_ip() {
        let tap = tap_name_for_vm("vm-01j9xabcdef123").unwrap();
        assert!(tap.len() <= 15);
        assert!(tap.starts_with("tap"));
        assert_eq!(guest_mac_for_slot(2).unwrap(), "06:00:ac:10:00:02");
        assert_eq!(guest_ip_for_slot(2).unwrap(), "172.16.0.2");
        assert!(guest_ip_for_slot(1).is_err());
    }
}
