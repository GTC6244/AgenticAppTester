//! Per-device host port allocation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::error::{Result, ToolError, code};

/// Returns true if the host port can be bound (nobody else is using it).
pub type PortProbe = Arc<dyn Fn(u16) -> bool + Send + Sync>;

pub fn os_probe() -> PortProbe {
    Arc::new(|port| std::net::TcpListener::bind(("127.0.0.1", port)).is_ok())
}

/// Hands out one host port per device from an inclusive range. The same
/// device always gets the same port until released; two devices never share
/// one.
pub struct PortAllocator {
    start: u16,
    end: u16,
    probe: PortProbe,
    by_device: Mutex<HashMap<String, u16>>,
}

impl PortAllocator {
    pub fn new(range: [u16; 2], probe: PortProbe) -> Self {
        let (start, end) = (range[0].min(range[1]), range[0].max(range[1]));
        Self {
            start,
            end,
            probe,
            by_device: Mutex::new(HashMap::new()),
        }
    }

    /// Allocates a port for `device`. `preferred` (from the tool call or
    /// config) is used if no other device holds it; it is not probed, since a
    /// forward or helper may legitimately already be listening there.
    pub fn allocate(&self, device: &str, preferred: Option<u16>) -> Result<u16> {
        let mut map = self.by_device.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(p) = preferred {
            if let Some((other, _)) = map.iter().find(|(d, port)| **port == p && *d != device) {
                return Err(ToolError::transport(
                    code::PORT_UNAVAILABLE,
                    format!("host port {p} is already used by device {other}"),
                ));
            }
            map.insert(device.to_string(), p);
            return Ok(p);
        }
        if let Some(p) = map.get(device) {
            return Ok(*p);
        }
        let taken: Vec<u16> = map.values().copied().collect();
        let port = (self.start..=self.end)
            .find(|p| !taken.contains(p) && (self.probe)(*p))
            .ok_or_else(|| {
                ToolError::transport(
                    code::PORT_UNAVAILABLE,
                    format!("no free host port in {}-{}", self.start, self.end),
                )
            })?;
        map.insert(device.to_string(), port);
        Ok(port)
    }

    pub fn release(&self, device: &str) -> Option<u16> {
        self.by_device
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(device)
    }

    pub fn get(&self, device: &str) -> Option<u16> {
        self.by_device
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(device)
            .copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_free() -> PortProbe {
        Arc::new(|_| true)
    }

    #[test]
    fn unique_port_per_device_and_stable() {
        let a = PortAllocator::new([8200, 8299], all_free());
        assert_eq!(a.allocate("d1", None).unwrap(), 8200);
        assert_eq!(a.allocate("d2", None).unwrap(), 8201);
        assert_eq!(a.allocate("d1", None).unwrap(), 8200);
        assert_eq!(a.release("d1"), Some(8200));
        assert_eq!(a.allocate("d3", None).unwrap(), 8200);
        assert_eq!(a.get("d2"), Some(8201));
    }

    #[test]
    fn skips_ports_in_use_on_host() {
        let a = PortAllocator::new([8100, 8199], Arc::new(|p| p != 8100 && p != 8101));
        assert_eq!(a.allocate("u1", None).unwrap(), 8102);
    }

    #[test]
    fn exhaustion_is_a_transport_error() {
        let a = PortAllocator::new([8200, 8201], all_free());
        a.allocate("a", None).unwrap();
        a.allocate("b", None).unwrap();
        let e = a.allocate("c", None).unwrap_err();
        assert!(e.is_transport());
        assert_eq!(e.code, code::PORT_UNAVAILABLE);
    }

    #[test]
    fn preferred_port_conflicts_are_rejected() {
        let a = PortAllocator::new([8200, 8299], Arc::new(|_| false));
        assert_eq!(a.allocate("a", Some(9000)).unwrap(), 9000);
        assert!(a.allocate("b", Some(9000)).is_err());
        assert_eq!(a.allocate("a", Some(9000)).unwrap(), 9000);
        // Probe says nothing is free, so automatic allocation fails.
        assert!(a.allocate("b", None).is_err());
    }
}
