/// Canonical lease duration used when an operation omits `lease_seconds`.
pub const DEFAULT_LEASE_SECONDS: f64 = 30.0;

pub mod abi;
pub mod acp;
pub mod approvals;
pub mod barrier;
pub mod blob_table;
pub mod callback_failure;
pub mod canonical_json;
pub mod crypto;
pub mod events;
pub mod fingerprint;
pub mod folder_file;
pub mod guardrails;
pub mod host_error;
pub mod http_wire;
pub mod interceptors;
pub mod mask_budget;
pub mod masking;
pub mod net;
pub mod object_table;
pub mod paths;
pub mod permissions;
pub mod private_fs;
pub mod protocols;
pub mod redact;
pub mod schema;
pub mod sse;
pub mod tool_arguments;
pub mod tool_backend;
pub mod types;

pub(crate) use crate as data_plane;

pub use blob_table::{
    normalize_blob_cache_capacity_bytes, BlobMetadata, BlobTable,
    DEFAULT_BLOB_CACHE_CAPACITY_BYTES, MAX_CROSS_SDK_BLOB_CACHE_CAPACITY_BYTES,
};
pub use guardrails::{
    check_mask_patterns, normalize_policy_callback_result, sanitize_data_plane,
    AsyncDataPlaneAccessControl, DataPlaneAccessControl, NativeDataPlanePolicy,
    PolicyCallbackAction, PolicyCallbackDecision, RegisterAccessRule,
};
pub use masking::{
    ArgumentPath, CanonicalToolId, Principal, SecretMasker, SecretMetadata, SecretRef, SecretValue,
    SecurityPolicyError, SecurityPolicyFailure,
};
pub use object_table::{ObjectTable, ObjectTooLarge, DEFAULT_OBJECT_TABLE_CAPACITY_BYTES};
