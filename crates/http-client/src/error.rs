// SPDX-License-Identifier: AGPL-3.0-or-later

//! Errors for outbound HTTP execution.

use thiserror::Error;

/// The request-time error of the outbound HTTP client; it is defined once, in the service
/// traits, because the guest-facing trait returns it.
pub use plexspaces_actor::OutboundHttpClientError;

/// Why a client cannot be built from the runtime configuration. Every variant is a startup
/// failure: the node refuses to start rather than send requests the operator believes are
/// authenticated or configured differently.
///
/// Decision: this is its own type, not a variant of [`OutboundHttpClientError`], because that
/// one is the per-request error that maps to the proto `OutboundHttpClientErrorCode`; a
/// configuration failure never reaches a guest. Rejected alternative: new variants on it
/// (a proto enum change for an error no caller of `execute` can see).
#[derive(Debug, Error)]
pub enum OutboundHttpConfigError {
    /// The environment variable that holds a link's credential is unset or empty. Only the
    /// variable name is reported, never a value.
    #[error(
        "service link {link}: environment variable {env_var} (named by {field}) is not set or is empty"
    )]
    MissingCredential {
        /// Link name.
        link: String,
        /// Configuration field that names the variable (`api_key_env_var` or
        /// `bearer_token_env_var`).
        field: &'static str,
        /// Name of the environment variable.
        env_var: String,
    },

    /// A configured header has an invalid name or value (the value is never reported).
    #[error("service link {link}: header {header:?} has an invalid {part}")]
    InvalidHeader {
        /// Link name.
        link: String,
        /// Header name as configured.
        header: String,
        /// Which part is invalid: `name` or `value`.
        part: &'static str,
    },

    /// The underlying HTTP client could not be built for the link.
    #[error("build client for {link}: {detail}")]
    ClientBuild {
        /// Link name.
        link: String,
        /// Failure from the HTTP library.
        detail: String,
    },

    /// HTTP links are declared but none has a usable `base_url`.
    #[error("runtime.service_links lists HTTP or unspecified transport entries but none had a valid base_url")]
    NoUsableLink,
}
