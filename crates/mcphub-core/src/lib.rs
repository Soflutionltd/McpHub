//! MCP primitives shared by the daemon, CLI and native client. No
//! dependency on a particular transport, filesystem layout or credentials.
mod description_compressor;
pub mod execution;
pub mod protocol;
pub mod response_cache;
pub mod search;
pub mod untrusted;
pub mod util;
