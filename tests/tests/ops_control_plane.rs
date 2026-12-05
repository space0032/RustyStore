use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::ops_policy::OpsPolicy;
use coordinator::{OpsAuthorizer, OpsGrpcService};
use metadata::MetadataStore;
use proto::storage::ops_service_client::OpsServiceClient;
use proto::storage::{
    ExecuteOpsCommandRequest, OpsNopCommand, OpsPermit, execute_ops_command_request,
};
use tokio::net::TcpListener;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Identity, ServerTlsConfig};
use uuid::Uuid;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/fixtures/ops-mtls/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap_or_else(|e| panic!("failed to read fixture {name}: {e}"))
}

fn cert_digest(name: &str) -> String {
    common::ops_policy::cert_fingerprint(&fixture(name))
}

async fn start_ops_server(
    allowed_digests: HashSet<String>,
    authorizer: OpsAuthorizer,
) -> (
    SocketAddr,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    // Ops service only reads coordinator metadata for GetObservationSnapshot.
    // The DB is not contacted by the command-path tests in this file.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy("postgres://postgres:postgres@127.0.0.1:1/rustystore_test")
        .expect("lazy pool");
    let store = Arc::new(MetadataStore::new(pool));
    let svc =
        OpsGrpcService::with_allowed_client_certs(store, Arc::new(authorizer), allowed_digests);

    let identity = Identity::from_pem(fixture("server.crt"), fixture("server.key"));
    let client_ca = Certificate::from_pem(fixture("ca.crt"));
    let tls = ServerTlsConfig::new()
        .identity(identity)
        .client_ca_root(client_ca);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ops listener");
    let addr = listener.local_addr().expect("ops addr");
    let incoming = async_stream::stream! {
        while let Ok((stream, _)) = listener.accept().await {
            yield Ok::<_, std::io::Error>(stream);
        }
    };
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let handle = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .tls_config(tls)
            .expect("tls config")
            .add_service(svc.into_server())
            .serve_with_incoming_shutdown(incoming, async move {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("ops server");
    });

    (addr, shutdown_tx, handle)
}

async fn connect_ops(
    addr: SocketAddr,
    client_cert: Option<&str>,
) -> Result<OpsServiceClient<Channel>, tonic::transport::Error> {
    let ca = Certificate::from_pem(fixture("ca.crt"));
    let mut tls = ClientTlsConfig::new()
        .ca_certificate(ca)
        .domain_name("localhost");
    if let Some(name) = client_cert {
        tls = tls.identity(Identity::from_pem(
            fixture(&format!("{name}.crt")),
            fixture(&format!("{name}.key")),
        ));
    }
    let endpoint =
        tonic::transport::Endpoint::from_shared(format!("https://localhost:{}", addr.port()))
            .expect("endpoint")
            .tls_config(tls)
            .expect("client tls");
    let channel = endpoint.connect().await?;
    Ok(OpsServiceClient::new(channel))
}

fn test_authorizer(secret: &[u8], policy: OpsPolicy) -> OpsAuthorizer {
    OpsAuthorizer::with_secret(Arc::new(policy), secret.to_vec(), None)
}

fn signed_nop_permit(
    secret: &[u8],
    policy_digest: &str,
    action_digest: &str,
    expires_epoch_ms: i64,
) -> OpsPermit {
    let now = coordinator::ops::now_epoch_ms();
    let mut permit = OpsPermit {
        permit_id: Uuid::new_v4().to_string(),
        plan_id: Uuid::new_v4().to_string(),
        issued_by: "integration-test".to_string(),
        issued_epoch_ms: now,
        expires_epoch_ms,
        policy_digest: policy_digest.to_string(),
        action_digest: action_digest.to_string(),
        signature: String::new(),
        signature_alg: coordinator::ops::PERMIT_ALG_HMAC_SHA256.to_string(),
    };
    permit.signature = coordinator::ops::sign_permit(secret, &permit).expect("sign permit");
    permit
}

fn nop_request(permit: OpsPermit, reason: &str) -> ExecuteOpsCommandRequest {
    ExecuteOpsCommandRequest {
        permit: Some(permit),
        command: Some(execute_ops_command_request::Command::Nop(OpsNopCommand {
            reason: reason.to_string(),
        })),
    }
}

#[tokio::test]
async fn rejects_unpinned_client_cert() {
    let policy = OpsPolicy::default_level1();
    let auth = test_authorizer(b"secret", policy.clone());
    let (addr, shutdown, handle) =
        start_ops_server([cert_digest("client.crt")].into_iter().collect(), auth).await;

    let mut client = connect_ops(addr, Some("bad-client"))
        .await
        .expect("tls connects");
    let cmd = OpsNopCommand {
        reason: "hi".into(),
    };
    let digest =
        coordinator::ops::command_digest("nop", &coordinator::ops::canonical_nop_bytes(&cmd));
    let permit = signed_nop_permit(
        b"secret",
        &policy.digest_hex,
        &digest,
        coordinator::ops::now_epoch_ms() + 60_000,
    );
    let err = client
        .execute_ops_command(nop_request(permit, "hi"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message().contains("not authorized"),
        "{}",
        err.message()
    );

    shutdown.send(()).expect("send shutdown");
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("ops server shut down")
        .expect("ops server task");
}

#[tokio::test]
async fn rejects_missing_client_cert() {
    let policy = OpsPolicy::default_level1();
    let auth = test_authorizer(b"secret", policy.clone());
    let (addr, shutdown, handle) =
        start_ops_server([cert_digest("client.crt")].into_iter().collect(), auth).await;

    // Server is configured with client_ca_root, so TLS handshake should reject
    // a client that presents no certificate. If a connection somehow completes,
    // the service must reject the command (never execute).
    match connect_ops(addr, None).await {
        Err(_) => {
            // Handshake rejected missing client cert - expected.
        }
        Ok(mut client) => {
            let cmd = OpsNopCommand { reason: "x".into() };
            let digest = coordinator::ops::command_digest(
                "nop",
                &coordinator::ops::canonical_nop_bytes(&cmd),
            );
            let permit = signed_nop_permit(
                b"secret",
                &policy.digest_hex,
                &digest,
                coordinator::ops::now_epoch_ms() + 60_000,
            );
            let result = client.execute_ops_command(nop_request(permit, "x")).await;
            assert!(result.is_err(), "missing client cert must not be accepted");
        }
    }

    shutdown.send(()).expect("send shutdown");
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("ops server shut down")
        .expect("ops server task");
}

#[tokio::test]
async fn rejects_expired_replayed_and_digest_mismatches_and_accepts_nop() {
    let policy = OpsPolicy::default_level1();
    let auth = test_authorizer(b"secret", policy.clone());
    let (addr, shutdown, handle) =
        start_ops_server([cert_digest("client.crt")].into_iter().collect(), auth).await;
    let mut client = connect_ops(addr, Some("client")).await.expect("connect");

    let cmd = OpsNopCommand {
        reason: "ok".into(),
    };
    let action_digest =
        coordinator::ops::command_digest("nop", &coordinator::ops::canonical_nop_bytes(&cmd));

    // Expired permit
    let expired = signed_nop_permit(
        b"secret",
        &policy.digest_hex,
        &action_digest,
        coordinator::ops::now_epoch_ms() - 1,
    );
    let err = client
        .execute_ops_command(nop_request(expired, "ok"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message().contains("expired"),
        "unexpected: {}",
        err.message()
    );

    // Policy digest mismatch
    let bad_policy = signed_nop_permit(
        b"secret",
        "deadbeef",
        &action_digest,
        coordinator::ops::now_epoch_ms() + 60_000,
    );
    let err = client
        .execute_ops_command(nop_request(bad_policy, "ok"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message().contains("policy digest"),
        "unexpected: {}",
        err.message()
    );

    // Action digest mismatch
    let bad_action = signed_nop_permit(
        b"secret",
        &policy.digest_hex,
        "00".repeat(32).as_str(),
        coordinator::ops::now_epoch_ms() + 60_000,
    );
    let err = client
        .execute_ops_command(nop_request(bad_action, "ok"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message().contains("action digest"),
        "unexpected: {}",
        err.message()
    );

    // Allowed nop
    let ok = signed_nop_permit(
        b"secret",
        &policy.digest_hex,
        &action_digest,
        coordinator::ops::now_epoch_ms() + 60_000,
    );
    let permit_id = ok.permit_id.clone();
    let resp = client
        .execute_ops_command(nop_request(ok, "ok"))
        .await
        .expect("nop accepted")
        .into_inner();
    assert!(resp.accepted);
    assert!(resp.executed);
    assert_eq!(resp.command, "nop");
    assert_eq!(resp.permit_id, permit_id);

    // Replay
    let mut replay = signed_nop_permit(
        b"secret",
        &policy.digest_hex,
        &action_digest,
        coordinator::ops::now_epoch_ms() + 60_000,
    );
    replay.permit_id = permit_id; // force same permit id
    // signature no longer matches because permit_id changed; sign again to test replay detection specifically
    replay.signature = coordinator::ops::sign_permit(b"secret", &replay).expect("sign");
    let err = client
        .execute_ops_command(nop_request(replay, "ok"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(
        err.message().contains("replay"),
        "unexpected: {}",
        err.message()
    );

    shutdown.send(()).expect("send shutdown");
    handle.await.expect("server task");
}
