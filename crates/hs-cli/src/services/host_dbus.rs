//! Explicit access to the host system bus, attached by the operator in Proxmox.
use serde_json::Value;

pub const VARIABLE: &str = "DBUS_SYSTEM_BUS_ADDRESS";
const ADDRESS: &str = "unix:path=/host-dbus/system_bus_socket";
pub const ATTACH_REQUIRED: &str = "Host D-Bus requires an existing Proxmox bind mount of /run/dbus (or /var/run/dbus) at /host-dbus and DBUS_SYSTEM_BUS_ADDRESS=unix:path=/host-dbus/system_bus_socket. The deploy token cannot attach host paths; configure them in Proxmox before updating an existing container.";

pub fn environment(entry: &Value) -> bool {
    entry.as_array().is_some_and(|pair| {
        pair.len() == 2
            && pair[0] == "lxc.environment"
            && pair[1].as_str() == Some("DBUS_SYSTEM_BUS_ADDRESS=unix:path=/host-dbus/system_bus_socket")
    })
}

pub fn validate(cfg: &Value, ctid: u32) -> Result<(), String> {
    let mounts = super::root_image::persistent_mounts(cfg, ctid)?;
    let buses: Vec<_> = mounts
        .iter()
        .filter_map(|(slot, property)| {
            let mut parts = property.split(',');
            let source = parts.next()?;
            (slot != "mp0" && parts.any(|part| part == "mp=/host-dbus")).then_some(source)
        })
        .collect();
    if !matches!(buses.as_slice(), ["/run/dbus" | "/var/run/dbus"]) {
        return Err(ATTACH_REQUIRED.into());
    }
    let mut values: Vec<String> = hs_deploy::node::parse_env(cfg["env"].as_str().unwrap_or_default())
        .into_iter()
        .filter_map(|(key, value)| (key == VARIABLE).then_some(value))
        .collect();
    if let Some(entries) = cfg["lxc"].as_array() {
        for entry in entries {
            if entry[0] == "lxc.environment"
                && let Some(value) = entry[1]
                    .as_str()
                    .and_then(|value| value.strip_prefix("DBUS_SYSTEM_BUS_ADDRESS="))
            {
                values.push(value.into());
            }
        }
    }
    if values.len() != 1 || values[0] != ADDRESS {
        return Err("Host D-Bus requires exactly one DBUS_SYSTEM_BUS_ADDRESS=unix:path=/host-dbus/system_bus_socket in the existing container environment".into());
    }
    Ok(())
}
