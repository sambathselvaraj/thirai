//! Device registry, subnet routing lookup, mDNS (Cast), and SSDP (DLNA) discovery helpers.

pub mod mdns;
pub mod net;
pub mod registry;
pub mod ssdp;

pub use net::{default_lan_ip, local_ip_for};
pub use registry::DeviceRegistry;
