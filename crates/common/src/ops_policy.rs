//! Versioned, canonical ops policy artifact shared by the ops service and the
//! coordinator.
//!
//! The policy is the single source of truth for which ops commands are
//! permitted. Two independent sides load the same artifact and MUST derive the
//! same digest with [`OpsPolicy::from_bytes`]:
//!
//! 1. the ops service, before it mints a permit, and
//! 2. the coordinator, before it accepts a permit.
//!
//! A permit carries the digest under `policy_digest`. The coordinator rejects
//! the permit if its own locally-loaded digest differs, so a caller cannot
//! smuggle in an expanded allowlist.
//!
//! Canonicalization removes any dependence on JSON whitespace or key order:
//! the document is parsed into a strict schema, its allowlist is sorted and
//! deduplicated, and the SHA-256 is taken over a fixed-field-order encoding.
//! Reformatting the file therefore does not change the digest, while any
//! semantic change does.
//!
//! Safety invariants:
//! - unknown schema versions are rejected (fail closed);
//! - unknown policy fields are rejected (no silent smuggling);
//! - permanently forbidden commands are rejected even if listed;
//! - only commands the coordinator actually implements can be allowed.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Current policy document schema version.
pub const POLICY_SCHEMA_VERSION: u32 = 1;

/// Default autonomy level. Level 1 is observe/diagnose/recommend/plan only;
/// every mutation still requires a human-approved permit.
pub const DEFAULT_AUTONOMY_LEVEL: &str = "level1_observe_recommend";

/// Autonomy levels understood by this build.
pub const KNOWN_AUTONOMY_LEVELS: &[&str] = &[
    "level1_observe_recommend",
    "level2_bounded_autonomy",
    "level3_autonomous",
];

/// Commands that are permanently forbidden regardless of policy contents.
/// There is intentionally no code path that can execute these.
pub const FORBIDDEN_COMMANDS: &[&str] = &[
    "delete_file",
    "delete_chunk",
    "remove_node",
    "disable_auth",
    "change_permissions",
    "update_policy",
    "set_kill_switch",
    "raw_sql",
    "shell",
    "exec",
    "filesystem_read",
    "filesystem_write",
];

/// Commands the coordinator can actually execute today. This list must stay in
/// sync with the command oneof in `proto/storage.proto` and with
/// `ops_command_name` in the coordinator. Adding a command requires a safety
/// review, an allowlist entry, and tests before it appears here.
pub const IMPLEMENTED_COMMANDS: &[&str] = &["nop"];

/// Concrete policy loaded and validated for this process.
#[derive(Debug, Clone)]
pub struct OpsPolicy {
    /// SHA-256 hex of the canonical policy bytes.
    pub digest_hex: String,
    pub schema_version: u32,
    pub autonomy_level: String,
    /// Sorted, deduplicated allowlist in canonical form.
    pub allowed_commands: Vec<String>,
}

/// Strict policy document schema. `deny_unknown_fields` means a typo or an
/// unexpected key fails the load instead of being ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyDocument {
    schema_version: u32,
    autonomy_level: String,
    allowed_commands: Vec<String>,
}

/// Serialized canonical form. Field order and array ordering are fixed by this
/// struct, so the digest is independent of source-file formatting.
#[derive(Debug, Serialize)]
struct CanonicalPolicy<'a> {
    schema_version: u32,
    autonomy_level: &'a str,
    allowed_commands: &'a [String],
}

/// Policy load failures. All variants are fail-closed: no policy is returned.
#[derive(Debug, thiserror::Error)]
pub enum OpsPolicyError {
    #[error("invalid ops policy JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("failed to read ops policy artifact: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported ops policy schema_version {found}; this build supports {supported}")]
    UnsupportedSchema { found: u32, supported: u32 },
    #[error("ops policy autonomy_level '{0}' is not recognized")]
    UnknownAutonomyLevel(String),
    #[error("ops policy permanently forbids command '{0}'")]
    ForbiddenCommand(String),
    #[error("ops policy allows command '{0}' which is not implemented by this coordinator")]
    UnimplementedCommand(String),
    #[error("ops policy allowed_commands must not contain empty entries")]
    EmptyCommand,
    #[error(
        "OPS_AUTONOMY_LEVEL '{env}' does not match policy autonomy_level '{policy}'; \
         the policy artifact is the source of truth"
    )]
    AutonomyMismatch { env: String, policy: String },
}

impl OpsPolicy {
    /// Built-in Level 1 policy used when `OPS_POLICY_PATH` is not set.
    pub fn default_level1() -> Self {
        Self::from_document(&PolicyDocument {
            schema_version: POLICY_SCHEMA_VERSION,
            autonomy_level: DEFAULT_AUTONOMY_LEVEL.to_string(),
            allowed_commands: IMPLEMENTED_COMMANDS.iter().map(|c| c.to_string()).collect(),
        })
        .expect("built-in Level 1 policy is valid")
    }

    /// Load and validate the policy from `OPS_POLICY_PATH`, falling back to the
    /// built-in Level 1 policy when the variable is absent or empty.
    pub fn from_env() -> Result<Self, OpsPolicyError> {
        let raw = std::env::var("OPS_POLICY_PATH").unwrap_or_default();
        let path = raw.trim();
        let policy = if path.is_empty() {
            Self::default_level1()
        } else {
            let bytes = std::fs::read(path)?;
            Self::from_bytes(&bytes)?
        };

        // OPS_AUTONOMY_LEVEL is an operator-visible assertion, not a second
        // source of truth. It may restate the policy's level or be omitted, but
        // it can never widen what the policy allows.
        let env_level = std::env::var("OPS_AUTONOMY_LEVEL").unwrap_or_default();
        let env_level = env_level.trim();
        if !env_level.is_empty() && env_level != policy.autonomy_level {
            return Err(OpsPolicyError::AutonomyMismatch {
                env: env_level.to_string(),
                policy: policy.autonomy_level,
            });
        }
        Ok(policy)
    }

    /// Parse, validate, and canonicalize a policy document.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, OpsPolicyError> {
        let document: PolicyDocument = serde_json::from_slice(bytes)?;
        Self::from_document(&document)
    }

    fn from_document(document: &PolicyDocument) -> Result<Self, OpsPolicyError> {
        if document.schema_version != POLICY_SCHEMA_VERSION {
            return Err(OpsPolicyError::UnsupportedSchema {
                found: document.schema_version,
                supported: POLICY_SCHEMA_VERSION,
            });
        }

        let autonomy_level = document.autonomy_level.trim().to_string();
        if !KNOWN_AUTONOMY_LEVELS.contains(&autonomy_level.as_str()) {
            return Err(OpsPolicyError::UnknownAutonomyLevel(autonomy_level));
        }

        let mut allowed = Vec::with_capacity(document.allowed_commands.len());
        for command in &document.allowed_commands {
            let command = command.trim();
            if command.is_empty() {
                return Err(OpsPolicyError::EmptyCommand);
            }
            if FORBIDDEN_COMMANDS.contains(&command) {
                return Err(OpsPolicyError::ForbiddenCommand(command.to_string()));
            }
            if !IMPLEMENTED_COMMANDS.contains(&command) {
                return Err(OpsPolicyError::UnimplementedCommand(command.to_string()));
            }
            allowed.push(command.to_string());
        }
        allowed.sort();
        allowed.dedup();

        let canonical = CanonicalPolicy {
            schema_version: document.schema_version,
            autonomy_level: &autonomy_level,
            allowed_commands: &allowed,
        };
        let canonical_bytes =
            serde_json::to_vec(&canonical).expect("canonical policy serialization cannot fail");

        Ok(Self {
            digest_hex: sha256_hex(&canonical_bytes),
            schema_version: document.schema_version,
            autonomy_level,
            allowed_commands: allowed,
        })
    }

    /// Canonical bytes whose SHA-256 is [`Self::digest_hex`]. Exposed for
    /// tests and for the future ops service so both sides can cross-check.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let canonical = CanonicalPolicy {
            schema_version: self.schema_version,
            autonomy_level: &self.autonomy_level,
            allowed_commands: &self.allowed_commands,
        };
        serde_json::to_vec(&canonical).expect("canonical policy serialization cannot fail")
    }

    /// Whether `command` is allowed by this policy. Unknown or forbidden
    /// commands are never allowed, even if a malformed policy somehow listed
    /// them.
    pub fn allows(&self, command: &str) -> bool {
        IMPLEMENTED_COMMANDS.contains(&command)
            && !FORBIDDEN_COMMANDS.contains(&command)
            && self.allowed_commands.iter().any(|c| c == command)
    }
}

/// SHA-256 hex helper shared by policy digests and certificate pinning.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Fingerprint a certificate for ops mTLS identity pinning.
///
/// Tonic/rustls exposes peer certificates as DER bytes (`Certificate::get_ref()`).
/// Operators commonly hash a PEM file. To make pinning predictable, we return
/// the SHA-256 of DER contents when PEM is provided; otherwise we hash the raw
/// bytes. Callers comparing against configured pins should accept both this
/// value and [`sha256_hex`] of the raw bytes.
pub fn cert_fingerprint(bytes: &[u8]) -> String {
    sha256_hex(&pem_to_der(bytes).unwrap_or_else(|| bytes.to_vec()))
}

/// Candidate fingerprints for a peer certificate. Includes raw-byte hash and
/// DER-content hash so operators can pin using either the PEM file hash or the
/// DER certificate hash.
pub fn cert_fingerprint_candidates(bytes: &[u8]) -> Vec<String> {
    let raw = sha256_hex(bytes);
    let der = cert_fingerprint(bytes);
    if der == raw {
        vec![raw]
    } else {
        vec![raw, der]
    }
}

/// Extract DER bytes from a PEM certificate. Returns `None` when the input is
/// not a PEM certificate.
pub fn pem_to_der(bytes: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let begin = "-----BEGIN CERTIFICATE-----";
    let end = "-----END CERTIFICATE-----";
    let start = text.find(begin)? + begin.len();
    let stop = text[start..].find(end)? + start;
    let b64: String = text[start..stop]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    decode_base64(&b64)
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for &b in bytes {
        if b == b'=' {
            break;
        }
        let v = val(b)? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
            buf &= (1u32 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_allows_only_nop() {
        let policy = OpsPolicy::default_level1();
        assert!(policy.allows("nop"));
        assert!(!policy.allows("delete_file"));
        assert!(!policy.allows("shell"));
        assert!(!policy.allows("unknown_command"));
    }

    #[test]
    fn digest_is_independent_of_formatting_and_order() {
        let a = br#"{"schema_version":1,"autonomy_level":"level1_observe_recommend","allowed_commands":["nop"]}"#;
        let b = br#"
        {
          "allowed_commands": ["nop"],
          "autonomy_level": "level1_observe_recommend",
          "schema_version": 1
        }
        "#;
        let da = OpsPolicy::from_bytes(a).unwrap();
        let db = OpsPolicy::from_bytes(b).unwrap();
        assert_eq!(da.digest_hex, db.digest_hex);
        assert_eq!(da.digest_hex, sha256_hex(&da.canonical_bytes()));
    }

    #[test]
    fn duplicate_commands_do_not_change_digest() {
        let a = br#"{"schema_version":1,"autonomy_level":"level1_observe_recommend","allowed_commands":["nop"]}"#;
        let b = br#"{"schema_version":1,"autonomy_level":"level1_observe_recommend","allowed_commands":["nop","nop","nop"]}"#;
        assert_eq!(
            OpsPolicy::from_bytes(a).unwrap().digest_hex,
            OpsPolicy::from_bytes(b).unwrap().digest_hex
        );
    }

    #[test]
    fn semantic_change_changes_digest() {
        let a = br#"{"schema_version":1,"autonomy_level":"level1_observe_recommend","allowed_commands":["nop"]}"#;
        let b = br#"{"schema_version":1,"autonomy_level":"level2_bounded_autonomy","allowed_commands":["nop"]}"#;
        assert_ne!(
            OpsPolicy::from_bytes(a).unwrap().digest_hex,
            OpsPolicy::from_bytes(b).unwrap().digest_hex
        );
    }

    #[test]
    fn rejects_unknown_schema_version() {
        let bytes = br#"{"schema_version":2,"autonomy_level":"level1_observe_recommend","allowed_commands":["nop"]}"#;
        assert!(matches!(
            OpsPolicy::from_bytes(bytes),
            Err(OpsPolicyError::UnsupportedSchema { found: 2, .. })
        ));
    }

    #[test]
    fn rejects_unknown_fields() {
        let bytes = br#"{"schema_version":1,"autonomy_level":"level1_observe_recommend","allowed_commands":["nop"],"extra":true}"#;
        assert!(matches!(
            OpsPolicy::from_bytes(bytes),
            Err(OpsPolicyError::Json(_))
        ));
    }

    #[test]
    fn rejects_forbidden_command_even_if_listed() {
        let bytes = br#"{"schema_version":1,"autonomy_level":"level1_observe_recommend","allowed_commands":["nop","delete_file"]}"#;
        assert!(matches!(
            OpsPolicy::from_bytes(bytes),
            Err(OpsPolicyError::ForbiddenCommand(cmd)) if cmd == "delete_file"
        ));
    }

    #[test]
    fn rejects_unimplemented_command() {
        let bytes = br#"{"schema_version":1,"autonomy_level":"level1_observe_recommend","allowed_commands":["restart_node"]}"#;
        assert!(matches!(
            OpsPolicy::from_bytes(bytes),
            Err(OpsPolicyError::UnimplementedCommand(cmd)) if cmd == "restart_node"
        ));
    }

    #[test]
    fn empty_allowlist_is_a_valid_lockdown() {
        let bytes = br#"{"schema_version":1,"autonomy_level":"level1_observe_recommend","allowed_commands":[]}"#;
        let policy = OpsPolicy::from_bytes(bytes).unwrap();
        assert!(!policy.allows("nop"));
    }
}
