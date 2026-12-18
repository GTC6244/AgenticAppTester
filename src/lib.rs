//! agentic-app-tester: an MCP server that exposes native on-device UI
//! automation (Android: the UiA2 helper; iOS: WebDriverAgent) as tools, plus
//! a unified lock-screen PIN unlock (adb on Android, ESP32 BT keyboard on iOS).

pub mod config;
pub mod driver;
pub mod engine;
pub mod error;
pub mod flutter;
pub mod helper;
pub mod idle;
pub mod lease;
pub mod mcp;
pub mod runner;
pub mod transport;
pub mod uitree;
pub mod unlock;
pub mod wda;
