//! The HTTP contract between the Pusher/Puller and their clients: routes,
//! response bodies and the substituter's file names.

use serde::{Deserialize, Serialize};

/// Pusher: `POST` a JSON array of store-path hashes, get back the missing ones.
/// Every held path's push grace is refreshed unless the query string carries
/// [`NO_GRACE_REFRESH`].
pub const MISSING_PATHS: &str = "/api/v1/missing-paths";
/// The Negotiation query string for a caller that only asks: held paths keep
/// their push grace as it was.
pub const NO_GRACE_REFRESH: &str = "refresh_grace=false";
/// Pusher: `PUT` one framed preamble plus zstd NAR; answers an [`UploadAck`].
pub const NAR_UPLOAD: &str = "/api/v1/nar/{hash}";
/// Pusher: the anonymous [`Discovery`] document.
pub const DISCOVERY: &str = "/api/v1/discovery";
/// Puller: the Nix binary cache's store description.
pub const NIX_CACHE_INFO: &str = "/nix-cache-info";
/// Puller: a NAR named by [`nar_url`], parsed back by [`nar_file_hash`].
pub const NAR_FILE: &str = "/nar/{file}";

/// A parameterised route with `hash` filled in.
pub fn with_hash(route: &str, hash: &str) -> String {
    route.replace("{hash}", hash)
}

const NARINFO_SUFFIX: &str = ".narinfo";
/// The suffix of a NAR's blob key, and of the narinfo `URL:` that names it.
pub const NAR_SUFFIX: &str = ".nar.zst";

/// `<hash>.narinfo`: the narinfo's file name at the cache root.
pub fn narinfo_file(hash: &str) -> String {
    format!("{hash}{NARINFO_SUFFIX}")
}

/// The hash a [`narinfo_file`] name encodes.
pub fn narinfo_hash(file: &str) -> Option<&str> {
    file.strip_suffix(NARINFO_SUFFIX)
}

/// `nar/<hash>.nar.zst`: the narinfo `URL:`, relative to the cache root.
pub fn nar_url(hash: &str) -> String {
    format!("nar/{hash}{NAR_SUFFIX}")
}

/// The hash in the `{file}` segment of [`NAR_FILE`].
pub fn nar_file_hash(file: &str) -> Option<&str> {
    file.strip_suffix(NAR_SUFFIX)
}

/// The Pusher's answer to a successful upload `PUT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum UploadAck {
    /// This upload created the object.
    Created,
    /// The cache already held the object; the body was not needed.
    Exists,
    /// Another upload of the same path is running; ask again later.
    InProgress,
}

/// The Pusher's anonymous discovery document: everything
/// `garret login` needs to write a whole client config from one URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discovery {
    /// Absent when no issuer sets a `client_id`, in which case the device flow
    /// has nothing to identify itself as.
    pub oidc: Option<Oidc>,
    /// Public halves of the cache's signing keys — plural, because every object
    /// is signed with every configured key and a rotation runs several at once.
    #[serde(default)]
    pub public_keys: Vec<String>,
    /// Absent when the Pusher has no `puller_endpoint` configured.
    pub puller_endpoint: Option<String>,
}

/// The advertised OIDC settings, destined for the client config's `[oidc]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Oidc {
    /// The `aud` claim the Pusher validates tokens against.
    pub audience: String,
    /// The device flow's public client id.
    pub client_id: Option<String>,
    /// Issuer base URL.
    pub issuer: String,
}
