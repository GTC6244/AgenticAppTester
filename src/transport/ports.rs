//! Per-device host port allocation, coordinated across server processes
//! through port leases (see [`crate::lease`]).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::driver::Platform;
use crate::error::{Result, ToolError, code};
use crate::lease::{Leases, PortLease, ProcId};

/// Returns true if the host port can be bound (nobody else is using it).
pub type PortProbe = Arc<dyn Fn(u16) -> bool + Send + Sync>;

pub fn os_probe() -> PortProbe {
    Arc::new(|port| std::net::TcpListener::bind(("127.0.0.1", port)).is_ok())
}

/// Hands out one host port per device from an inclusive range. The same
/// device always gets the same port until released. A port is only handed
/// out once its cross-process lease is held, so two devices (in this or any
/// other server process) never share one.
pub struct PortAllocator {
    start: u16,
    end: u16,
    probe: PortProbe,
    platform: Platform,
    leases: Arc<Leases>,
    by_device: Mutex<HashMap<String, PortLease>>,
}

impl PortAllocator {
    pub fn new(range: [u16; 2], probe: PortProbe, platform: Platform, leases: Arc<Leases>) -> Self {
        let (start, end) = (range[0].min(range[1]), range[0].max(range[1]));
        Self {
            start,
            end,
            probe,
            platform,
            leases,
            by_device: Mutex::new(HashMap::new()),
        }
    }

    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, PortLease>> {
        self.by_device.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Allocates a port for `device`. `preferred` (from the tool call or
    /// config) is used if no other device holds its lease; it is not probed,
    /// since a forward or helper may legitimately already be listening there.
    /// Other ports must be leasable *and* bindable.
    pub async fn allocate(&self, device: &str, preferred: Option<u16>) -> Result<u16> {
        {
            let mut map = self.map();
            match (map.get(device).map(PortLease::port), preferred) {
                (Some(p), None) => return Ok(p),
                (Some(p), Some(q)) if p == q => return Ok(p),
                (Some(_), Some(_)) => {
                    map.remove(device);
                }
                (None, _) => {}
            }
        }
        if let Some(p) = preferred {
            let lease = self
                .leases
                .lease_port(p, device, self.platform)
                .await?
                .ok_or_else(|| self.taken(p))?;
            self.map().insert(device.to_string(), lease);
            return Ok(p);
        }
        for p in self.start..=self.end {
            if let Some(lease) = self.leases.lease_port(p, device, self.platform).await?
                && (self.probe)(p)
            {
                self.map().insert(device.to_string(), lease);
                return Ok(p);
            }
        }
        Err(ToolError::transport(
            code::PORT_UNAVAILABLE,
            format!("no free host port in {}-{}", self.start, self.end),
        ))
    }

    fn taken(&self, port: u16) -> ToolError {
        let who = match self.leases.port_holder(port) {
            Some(r) if r.pid == std::process::id() => format!("device {}", r.device),
            Some(r) => format!("device {} (server pid {})", r.device, r.pid),
            None => "another server process".into(),
        };
        ToolError::transport(
            code::PORT_UNAVAILABLE,
            format!("host port {port} is already used by {who}"),
        )
        .with_hint("Omit `port` to get a free one from the configured range.")
    }

    /// Records the forwarder process on the device's port lease, so a later
    /// process can stop it if this one dies.
    pub fn set_forwarder(&self, device: &str, p: Option<ProcId>) {
        if let Some(l) = self.map().get_mut(device)
            && let Err(e) = l.set_forwarder(p)
        {
            tracing::warn!(error = %e, "recording forwarder failed");
        }
    }

    /// Releases the device's port lease. Call after its forward is gone.
    pub fn release(&self, device: &str) -> Option<u16> {
        self.map().remove(device).map(|l| l.port())
    }

    pub fn get(&self, device: &str) -> Option<u16> {
        self.map().get(device).map(PortLease::port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lease::tests::temp_dir;
    use crate::runner::fake::FakeRunner;
    use std::time::Duration;

    fn leases() -> Arc<Leases> {
        Arc::new(Leases::new(
            temp_dir(),
            Arc::new(FakeRunner::default()),
            "adb",
            Duration::ZERO,
        ))
    }

    fn alloc(range: [u16; 2], probe: PortProbe, l: &Arc<Leases>) -> PortAllocator {
        PortAllocator::new(range, probe, Platform::Android, l.clone())
    }

    fn all_free() -> PortProbe {
        Arc::new(|_| true)
    }

    #[tokio::test]
    async fn unique_port_per_device_and_stable() {
        let a = alloc([8200, 8299], all_free(), &leases());
        assert_eq!(a.allocate("d1", None).await.unwrap(), 8200);
        assert_eq!(a.allocate("d2", None).await.unwrap(), 8201);
        assert_eq!(a.allocate("d1", None).await.unwrap(), 8200);
        assert_eq!(a.release("d1"), Some(8200));
        assert_eq!(a.allocate("d3", None).await.unwrap(), 8200);
        assert_eq!(a.get("d2"), Some(8201));
    }

    #[tokio::test]
    async fn skips_ports_in_use_on_host() {
        let a = alloc(
            [8100, 8199],
            Arc::new(|p| p != 8100 && p != 8101),
            &leases(),
        );
        assert_eq!(a.allocate("u1", None).await.unwrap(), 8102);
    }

    #[tokio::test]
    async fn exhaustion_is_a_transport_error() {
        let a = alloc([8200, 8201], all_free(), &leases());
        a.allocate("a", None).await.unwrap();
        a.allocate("b", None).await.unwrap();
        let e = a.allocate("c", None).await.unwrap_err();
        assert!(e.is_transport());
        assert_eq!(e.code, code::PORT_UNAVAILABLE);
    }

    #[tokio::test]
    async fn preferred_port_conflicts_are_rejected() {
        let a = alloc([8200, 8299], Arc::new(|_| false), &leases());
        assert_eq!(a.allocate("a", Some(9000)).await.unwrap(), 9000);
        let e = a.allocate("b", Some(9000)).await.unwrap_err();
        assert!(e.message.contains("device a"), "{}", e.message);
        assert_eq!(a.allocate("a", Some(9000)).await.unwrap(), 9000);
        // Probe says nothing is free, so automatic allocation fails.
        assert!(a.allocate("b", None).await.is_err());
    }

    #[tokio::test]
    async fn allocators_sharing_a_state_dir_never_collide() {
        // Two allocators = two server processes (flock is per open file).
        let l = leases();
        let a = alloc([8200, 8202], all_free(), &l);
        let b = alloc([8200, 8202], all_free(), &l);
        assert_eq!(a.allocate("d1", None).await.unwrap(), 8200);
        assert_eq!(b.allocate("d2", None).await.unwrap(), 8201);
        assert_eq!(a.allocate("d3", None).await.unwrap(), 8202);
        assert!(b.allocate("d4", None).await.is_err());
        let e = b.allocate("d4", Some(8200)).await.unwrap_err();
        assert!(e.message.contains("device d1"), "{}", e.message);
        a.release("d1");
        assert_eq!(b.allocate("d4", None).await.unwrap(), 8200);
    }
}
