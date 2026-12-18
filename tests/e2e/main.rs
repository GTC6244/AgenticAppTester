//! End-to-end tests: drive the real `agentic-app-tester` binary over MCP stdio
//! against an Android emulator/device or an iOS simulator.
//!
//! Compiled only with `--features e2e`, and skipped unless `AAT_E2E=1`.
//! Run one platform at a time (`AAT_E2E_PLATFORM=android|ios`). See the
//! README section "End-to-end tests".

mod android;
mod harness;
mod ios;
