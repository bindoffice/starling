pub mod auth;
pub mod config;
pub mod error;
pub mod http;
pub mod logging;
pub mod runtime;
pub mod script;
pub mod server;
pub mod wasm;

pub const SERVER_SOFTWARE: &str = "nginx/1.31.9";
pub const SERVER_SOFTWARE_BUILD: &str = SERVER_SOFTWARE;
pub const STARLING_VERSION: &str = env!("CARGO_PKG_VERSION");
