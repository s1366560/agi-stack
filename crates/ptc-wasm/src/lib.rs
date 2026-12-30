//! Zero-ambient-authority QuickJS-NG and compiled guest runtimes backed by Wasmtime.

mod host_bridge;
pub mod process;
pub mod ptc;
pub mod wasm_module;

pub use ptc::host_cache::init_host_wasm_cache;
pub use ptc::WasmtimePtcRuntime;
pub use wasm_module::{start_declarative_intervals, WasmModuleHost, WasmModuleLimits};
