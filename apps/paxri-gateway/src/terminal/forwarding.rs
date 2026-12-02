//! The desktop serves reverse routes. Unix shell hosts allocate the remote endpoints.
pub(crate) mod local;
#[cfg(unix)]
mod host;
#[cfg(unix)]
pub(crate) use host::{Connections, Host};
