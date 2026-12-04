//! Ops control-plane trust boundary (Phase 47).
//!
//! This module validates signed, one-time permits and enforces the read-only
//! policy digest before any ops command is dispatched. The coordinator is the
//! final authority: it does not trust the ops service, the model, or a permit
//! that fails local validation.
//!
//! Security invariants:
//! - Commands are explicitly allowlisted; unknown commands are denied.
//! - Permits are signed (HMAC-SHA256), time-limited, single-use, and bound to
//!   the canonical command digest and policy digest.
//! - Policy is loaded read-only at startup; digest mismatch is denied.
//! - No shell, raw SQL, filesystem, auth/policy mutation, or delete operations
//!   are representable in the OpsService command oneof.

use proto::storage::{
    ExecuteOpsCommandRequest, ExecuteOpsCommandResponse, GetObservationSnapshotRequest,
    GetObservationSnapshotResponse, OpsNopCommand, OpsPermit, execute_ops_command_request,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tonic::{Request, Response, Status};
use uuid::Uuid;

/// Permit signing algorithm accepted by Phase 47.
pub const PERMIT_ALG_HMAC_SHA256: &str = "hmac-sha256";
/// Default autonomy level until policy file/config is expanded.
pub const DEFAULT_AUTONOMY_LEVEL: &str = "level1_observe_recommend";

#[derive(Clone, Debug)]
pub struct OpsPolicy {
    pub digest_hex: String,
    pub autonomy_level: String,
    pub allowed_commands: Vec<String>,
}

impl OpsPolicy {
    /// Load policy from a read-only JSON file when configured. The digest is the
    /// SHA-256 of the canonicalized policy bytes actually loaded.
    pub fn from_env() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let autonomy_level = std::env::var("OPS_AUTONOMY_LEVEL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_AUTONOMY_LEVEL.to_string());

        let (digest_hex, allowed_commands) = if let Ok(path) = std::env::var("OPS_POLICY_PATH") {
            let path = path.trim().to_string();
            if path.is_empty() {
                (
                    Self::digest_bytes(b"default-level1"),
                    vec!["nop".to_string()],
                )
            } else {
                let bytes = std::fs::read(&path)?;
                let digest_hex = Self::digest_bytes(&bytes);
                // Minimal parse: look for "allowed_commands":[...] strings.
                // Full schema validation lands with the ops service; this keeps
                // coordinator independent and fail-closed on unknown format.
                let allowed =
                    parse_allowed_commands(&bytes).unwrap_or_else(|| vec!["nop".to_string()]);
                (digest_hex, allowed)
            }
        } else {
            (
                Self::digest_bytes(b"default-level1"),
                vec!["nop".to_string()],
            )
        };

        Ok(Self {
            digest_hex,
            autonomy_level,
            allowed_commands,
        })
    }

    pub fn digest_bytes(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hex::encode(hasher.finalize())
    }

    pub fn allows(&self, command: &str) -> bool {
        self.allowed_commands.iter().any(|c| c == command)
    }
}

fn parse_allowed_commands(bytes: &[u8]) -> Option<Vec<String>> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let cmds = value.get("allowed_commands")?.as_array()?;
    let mut out = Vec::new();
    for cmd in cmds {
        if let Some(s) = cmd.as_str() {
            if !s.trim().is_empty() {
                out.push(s.trim().to_string());
            }
        }
    }
    Some(out)
}

#[derive(Clone)]
pub struct OpsAuthorizer {
    policy: Arc<OpsPolicy>,
    signing_secret: Arc<Vec<u8>>,
    used_nonces: Arc<Mutex<HashMap<String, i64>>>, // permit_id -> expires_epoch_ms
    nonce_ttl: Duration,
    nonce_store: Option<Arc<metadata::MetadataStore>>,
}

impl OpsAuthorizer {
    pub fn from_env(
        policy: Arc<OpsPolicy>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Self::from_env_with_store(policy, None)
    }

    pub fn from_env_with_store(
        policy: Arc<OpsPolicy>,
        nonce_store: Option<Arc<metadata::MetadataStore>>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let secret = std::env::var("OPS_PERMIT_SECRET")
            .ok()
            .map(|v| v.into_bytes())
            .filter(|v| !v.is_empty())
            .unwrap_or_default();
        Ok(Self {
            policy,
            signing_secret: Arc::new(secret),
            used_nonces: Arc::new(Mutex::new(HashMap::new())),
            nonce_ttl: Duration::from_secs(24 * 60 * 60),
            nonce_store,
        })
    }

    pub fn policy(&self) -> &OpsPolicy {
        &self.policy
    }

    #[allow(clippy::result_large_err)]
    pub async fn verify_and_consume(
        &self,
        permit: &OpsPermit,
        command_name: &str,
        command_digest: &str,
        now_epoch_ms: i64,
    ) -> Result<(), Status> {
        if self.signing_secret.is_empty() {
            return Err(Status::failed_precondition(
                "OPS_PERMIT_SECRET is not configured; ops commands are disabled",
            ));
        }
        if permit.signature_alg != PERMIT_ALG_HMAC_SHA256 {
            return Err(Status::permission_denied(
                "unsupported permit signature algorithm",
            ));
        }
        validate_uuid(&permit.permit_id, "permit_id")?;
        validate_uuid(&permit.plan_id, "plan_id")?;
        if permit.issued_by.trim().is_empty() {
            return Err(Status::invalid_argument("permit.issued_by is required"));
        }
        if permit.expires_epoch_ms <= now_epoch_ms {
            return Err(Status::permission_denied("permit expired"));
        }
        if permit.issued_epoch_ms > now_epoch_ms + 60_000 {
            return Err(Status::invalid_argument(
                "permit.issued_epoch_ms is in the future",
            ));
        }
        if permit.policy_digest != self.policy.digest_hex {
            return Err(Status::permission_denied("permit policy digest mismatch"));
        }
        if !self.policy.allows(command_name) {
            return Err(Status::permission_denied(format!(
                "command '{}' is not allowed by policy",
                command_name
            )));
        }
        if permit.action_digest != command_digest {
            return Err(Status::permission_denied("permit action digest mismatch"));
        }

        let expected = sign_permit(&self.signing_secret, permit)?;
        if !constant_time_eq(expected.as_bytes(), permit.signature.as_bytes()) {
            return Err(Status::permission_denied("invalid permit signature"));
        }

        self.consume_nonce(&permit.permit_id, permit.expires_epoch_ms, now_epoch_ms)
            .await
    }

    #[allow(clippy::result_large_err)]
    async fn consume_nonce(
        &self,
        permit_id: &str,
        expires_epoch_ms: i64,
        now_epoch_ms: i64,
    ) -> Result<(), Status> {
        {
            let mut guard = self
                .used_nonces
                .lock()
                .map_err(|_| Status::internal("nonce cache poisoned"))?;
            guard.retain(|_, exp| *exp + self.nonce_ttl.as_millis() as i64 > now_epoch_ms);
            if guard.contains_key(permit_id) {
                return Err(Status::permission_denied("permit replay detected"));
            }
        }

        if let Some(store) = &self.nonce_store {
            let permit_uuid = Uuid::parse_str(permit_id)
                .map_err(|_| Status::invalid_argument("permit_id must be a UUID"))?;
            let expires_at =
                chrono::DateTime::<chrono::Utc>::from_timestamp_millis(expires_epoch_ms)
                    .ok_or_else(|| {
                        Status::invalid_argument("permit.expires_epoch_ms is invalid")
                    })?;
            let consumed = store
                .consume_ops_permit_nonce(permit_uuid, expires_at)
                .await
                .map_err(|e| Status::internal(format!("nonce store error: {e}")))?;
            if !consumed {
                return Err(Status::permission_denied("permit replay detected"));
            }
        }

        let mut guard = self
            .used_nonces
            .lock()
            .map_err(|_| Status::internal("nonce cache poisoned"))?;
        guard.retain(|_, exp| *exp + self.nonce_ttl.as_millis() as i64 > now_epoch_ms);
        if guard.contains_key(permit_id) {
            return Err(Status::permission_denied("permit replay detected"));
        }
        guard.insert(permit_id.to_string(), expires_epoch_ms);
        Ok(())
    }
}

#[allow(clippy::result_large_err)]
fn validate_uuid(value: &str, field: &str) -> Result<Uuid, Status> {
    Uuid::parse_str(value).map_err(|_| Status::invalid_argument(format!("{field} must be a UUID")))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Canonical bytes signed for a permit. The signature field itself is excluded.
pub fn canonical_permit_bytes(permit: &OpsPermit) -> Vec<u8> {
    let mut out = Vec::new();
    push_field(&mut out, b"permit_id", permit.permit_id.as_bytes());
    push_field(&mut out, b"plan_id", permit.plan_id.as_bytes());
    push_field(&mut out, b"issued_by", permit.issued_by.as_bytes());
    push_field(
        &mut out,
        b"issued_epoch_ms",
        permit.issued_epoch_ms.to_string().as_bytes(),
    );
    push_field(
        &mut out,
        b"expires_epoch_ms",
        permit.expires_epoch_ms.to_string().as_bytes(),
    );
    push_field(&mut out, b"policy_digest", permit.policy_digest.as_bytes());
    push_field(&mut out, b"action_digest", permit.action_digest.as_bytes());
    push_field(&mut out, b"signature_alg", permit.signature_alg.as_bytes());
    out
}

fn push_field(out: &mut Vec<u8>, key: &[u8], value: &[u8]) {
    out.extend_from_slice(&(key.len() as u32).to_be_bytes());
    out.extend_from_slice(key);
    out.extend_from_slice(&(value.len() as u32).to_be_bytes());
    out.extend_from_slice(value);
}

#[allow(clippy::result_large_err)]
pub fn sign_permit(secret: &[u8], permit: &OpsPermit) -> Result<String, Status> {
    let msg = canonical_permit_bytes(permit);
    let mac = hmac_sha256(secret, &msg);
    Ok(hex::encode(mac))
}

pub fn command_digest(command_name: &str, payload: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(command_name.as_bytes());
    hasher.update([0u8]);
    hasher.update(payload);
    hex::encode(hasher.finalize())
}

pub fn canonical_nop_bytes(cmd: &OpsNopCommand) -> Vec<u8> {
    let mut out = Vec::new();
    push_field(&mut out, b"reason", cmd.reason.as_bytes());
    out
}

/// Minimal HMAC-SHA256 to avoid adding a dependency in an offline environment.
/// Test vectors cover correctness.
fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        let mut h = Sha256::new();
        h.update(key);
        let d = h.finalize();
        k[..d.len()].copy_from_slice(&d);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner);
    let out = outer.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

fn cert_digests_allowed(
    cert_digests: impl IntoIterator<Item = String>,
    allowed: &HashSet<String>,
) -> bool {
    cert_digests.into_iter().any(|d| allowed.contains(&d))
}
pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[allow(clippy::result_large_err)]
pub fn ops_command_name(req: &ExecuteOpsCommandRequest) -> Result<(&'static str, Vec<u8>), Status> {
    match req.command.as_ref() {
        Some(execute_ops_command_request::Command::Nop(cmd)) => {
            Ok(("nop", canonical_nop_bytes(cmd)))
        }
        None => Err(Status::invalid_argument("missing ops command")),
    }
}

/// gRPC service implementation. The coordinator enforces permit/policy here;
/// callers cannot bypass by reaching internal methods.
#[derive(Clone)]
pub struct OpsGrpcService {
    store: Arc<metadata::MetadataStore>,
    authorizer: Arc<OpsAuthorizer>,
    allowed_client_cert_digests: Arc<HashSet<String>>,
}

impl OpsGrpcService {
    pub fn new(store: Arc<metadata::MetadataStore>, authorizer: Arc<OpsAuthorizer>) -> Self {
        Self::with_allowed_client_certs(store, authorizer, HashSet::new())
    }

    pub fn with_allowed_client_certs(
        store: Arc<metadata::MetadataStore>,
        authorizer: Arc<OpsAuthorizer>,
        allowed_client_cert_digests: HashSet<String>,
    ) -> Self {
        Self {
            store,
            authorizer,
            allowed_client_cert_digests: Arc::new(allowed_client_cert_digests),
        }
    }

    pub fn into_server(self) -> proto::storage::ops_service_server::OpsServiceServer<Self> {
        proto::storage::ops_service_server::OpsServiceServer::new(self)
    }

    #[allow(clippy::result_large_err)]
    fn authorize_peer<T>(&self, request: &Request<T>) -> Result<(), Status> {
        if self.allowed_client_cert_digests.is_empty() {
            return Err(Status::failed_precondition(
                "OPS_GRPC_ALLOWED_CLIENT_CERT_SHA256 is not configured; ops requests are denied",
            ));
        }
        let certs = request.peer_certs().ok_or_else(|| {
            observability::events::ops_permit_rejected("unknown", "missing_peer_cert");
            Status::permission_denied("missing client certificate; ops mTLS identity required")
        })?;
        if certs.is_empty() {
            observability::events::ops_permit_rejected("unknown", "empty_peer_cert");
            return Err(Status::permission_denied(
                "missing client certificate; ops mTLS identity required",
            ));
        }
        let digests = certs
            .iter()
            .map(|cert| OpsPolicy::digest_bytes(cert.get_ref()));
        if !cert_digests_allowed(digests, &self.allowed_client_cert_digests) {
            observability::events::ops_permit_rejected("unknown", "unauthorized_peer_cert");
            return Err(Status::permission_denied(
                "client certificate is not authorized for ops control plane",
            ));
        }
        Ok(())
    }
}

#[tonic::async_trait]
impl proto::storage::ops_service_server::OpsService for OpsGrpcService {
    async fn get_observation_snapshot(
        &self,
        request: Request<GetObservationSnapshotRequest>,
    ) -> Result<Response<GetObservationSnapshotResponse>, Status> {
        self.authorize_peer(&request)?;
        let nodes = self
            .store
            .all_nodes()
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        let healthy_nodes = nodes.iter().filter(|n| n.healthy).count() as i32;
        let total_nodes = nodes.len() as i32;
        let total_capacity: i64 = nodes.iter().map(|n| n.capacity_bytes).sum();
        let total_available: i64 = nodes.iter().map(|n| n.available_bytes).sum();
        let (total_files, total_chunks) = self
            .store
            .cluster_object_counts()
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        let under_replicated_chunks = self
            .store
            .count_under_replicated_chunks()
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        let stats = proto::storage::GetStatsResponse {
            total_nodes,
            healthy_nodes,
            total_capacity_bytes: total_capacity,
            total_available_bytes: total_available,
            total_files,
            total_chunks,
            under_replicated_chunks,
        };

        let node_infos = nodes
            .into_iter()
            .map(|n| proto::storage::NodeInfo {
                node_id: n.node_id.to_string(),
                addr: n.addr,
                grpc_addr: n.grpc_addr,
                healthy: n.healthy,
                available_bytes: n.available_bytes,
                capacity_bytes: n.capacity_bytes,
                used_bytes: n.used_bytes,
                chunk_count: n.chunk_count,
                last_seen_epoch_ms: n.last_seen.timestamp_millis(),
                lease_expiry_epoch_ms: n.lease_expiry.timestamp_millis(),
                version: n.version.unwrap_or_default(),
            })
            .collect();

        Ok(Response::new(GetObservationSnapshotResponse {
            stats: Some(stats),
            nodes: node_infos,
            policy_digest: self.authorizer.policy().digest_hex.clone(),
            autonomy_level: self.authorizer.policy().autonomy_level.clone(),
            generated_epoch_ms: now_epoch_ms(),
        }))
    }

    async fn execute_ops_command(
        &self,
        request: Request<ExecuteOpsCommandRequest>,
    ) -> Result<Response<ExecuteOpsCommandResponse>, Status> {
        self.authorize_peer(&request)?;
        let req = request.into_inner();
        let permit = req
            .permit
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("missing permit"))?;
        let (command_name, canonical_cmd) = match ops_command_name(&req) {
            Ok(v) => v,
            Err(e) => {
                observability::events::ops_permit_rejected("unknown", "invalid_command");
                return Err(e);
            }
        };
        let digest = command_digest(command_name, &canonical_cmd);
        if let Err(e) = self
            .authorizer
            .verify_and_consume(permit, command_name, &digest, now_epoch_ms())
            .await
        {
            observability::events::ops_permit_rejected(command_name, "permit_rejected");
            return Err(e);
        }

        let detail = match req.command {
            Some(execute_ops_command_request::Command::Nop(_)) => {
                "nop accepted: no cluster mutation performed".to_string()
            }
            None => return Err(Status::invalid_argument("missing ops command")),
        };

        observability::events::ops_command_executed(command_name, &permit.permit_id);
        Ok(Response::new(ExecuteOpsCommandResponse {
            accepted: true,
            executed: true,
            permit_id: permit.permit_id.clone(),
            command: command_name.to_string(),
            detail,
            policy_digest: self.authorizer.policy().digest_hex.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_authorizer() -> OpsAuthorizer {
        let policy = Arc::new(OpsPolicy {
            digest_hex: OpsPolicy::digest_bytes(b"default-level1"),
            autonomy_level: DEFAULT_AUTONOMY_LEVEL.to_string(),
            allowed_commands: vec!["nop".to_string()],
        });
        let mut auth = OpsAuthorizer::from_env(policy).unwrap();
        auth.signing_secret = Arc::new(b"test-secret".to_vec());
        auth
    }

    fn signed_permit(auth: &OpsAuthorizer, cmd: &OpsNopCommand) -> OpsPermit {
        let now = now_epoch_ms();
        let mut permit = OpsPermit {
            permit_id: Uuid::new_v4().to_string(),
            plan_id: Uuid::new_v4().to_string(),
            issued_by: "tester".to_string(),
            issued_epoch_ms: now,
            expires_epoch_ms: now + 60_000,
            policy_digest: auth.policy().digest_hex.clone(),
            action_digest: command_digest("nop", &canonical_nop_bytes(cmd)),
            signature: String::new(),
            signature_alg: PERMIT_ALG_HMAC_SHA256.to_string(),
        };
        permit.signature = sign_permit(&auth.signing_secret, &permit).unwrap();
        permit
    }

    #[test]
    fn hmac_sha256_rfc4231_case1() {
        let mac = hmac_sha256(b"\x0b".repeat(20).as_slice(), b"Hi There");
        assert_eq!(
            hex::encode(mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[tokio::test]
    async fn permit_accepts_valid_nop_and_rejects_replay() {
        let auth = test_authorizer();
        let cmd = OpsNopCommand {
            reason: "ok".to_string(),
        };
        let permit = signed_permit(&auth, &cmd);
        let digest = command_digest("nop", &canonical_nop_bytes(&cmd));
        auth.verify_and_consume(&permit, "nop", &digest, now_epoch_ms())
            .await
            .unwrap();
        let err = auth
            .verify_and_consume(&permit, "nop", &digest, now_epoch_ms())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }

    #[tokio::test]
    async fn permit_rejects_digest_or_policy_mismatch() {
        let auth = test_authorizer();
        let cmd = OpsNopCommand {
            reason: "ok".to_string(),
        };
        let mut permit = signed_permit(&auth, &cmd);
        permit.action_digest = "00".repeat(32);
        permit.signature = sign_permit(&auth.signing_secret, &permit).unwrap();
        let err = auth
            .verify_and_consume(
                &permit,
                "nop",
                &command_digest("nop", &canonical_nop_bytes(&cmd)),
                now_epoch_ms(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);

        let mut permit = signed_permit(&auth, &cmd);
        permit.policy_digest = "bad".to_string();
        permit.signature = sign_permit(&auth.signing_secret, &permit).unwrap();
        let err = auth
            .verify_and_consume(
                &permit,
                "nop",
                &command_digest("nop", &canonical_nop_bytes(&cmd)),
                now_epoch_ms(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }
}

#[test]
fn cert_digest_allowlist_matches() {
    let mut allowed = HashSet::new();
    allowed.insert("abc123".to_string());
    assert!(cert_digests_allowed(
        vec!["zzz".to_string(), "abc123".to_string()],
        &allowed
    ));
    assert!(!cert_digests_allowed(vec!["zzz".to_string()], &allowed));
    assert!(!cert_digests_allowed(Vec::<String>::new(), &allowed));
}
