use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use ed25519_dalek::{Signer, SigningKey};
use farsail_coordinator::{AppState, Mailer, router};
use http_body_util::BodyExt;
use rand::RngCore;
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;
use uuid::Uuid;

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
    user: Option<&str>,
    device: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(t) = user {
        builder = builder.header("authorization", format!("Bearer {t}"));
    }
    if let Some(t) = device {
        builder = builder.header("x-farsail-device-token", t);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}
async fn post(
    app: &Router,
    path: &str,
    body: Value,
    user: Option<&str>,
    device: Option<&str>,
) -> (StatusCode, Value) {
    call(app, "POST", path, body, user, device).await
}
async fn report_transport_end(app: &Router, id: &str, participant: &str) -> StatusCode {
    post(
        app,
        &format!("/v1/remote/{id}/transport-end"),
        Value::Null,
        Some(participant),
        None,
    )
    .await
    .0
}
async fn transport_call(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
    bearer: &str,
    device: Option<&str>,
    generation: i64,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .header("x-farsail-generation", generation.to_string());
    if let Some(t) = device {
        builder = builder.header("x-farsail-device-token", t);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
async fn register(app: &Router, mailer: &Mailer, email: &str) -> (Uuid, String) {
    let (s, v) = post(
        app,
        "/v1/auth/register",
        json!({"email":email,"password":"correct horse battery staple"}),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let id = Uuid::parse_str(v["id"].as_str().unwrap()).unwrap();
    let token = mailer.messages().last().unwrap().token.clone();
    let (s, _) = post(
        app,
        "/v1/auth/verify",
        json!({"email":email,"token":token}),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = post(
        app,
        "/v1/auth/login",
        json!({"email":email,"password":"correct horse battery staple"}),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    (id, v["access_token"].as_str().unwrap().to_owned())
}
fn signing_key() -> SigningKey {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    SigningKey::from_bytes(&bytes)
}
async fn bind(
    app: &Router,
    user: &str,
    key: &SigningKey,
    name: &str,
    host: bool,
) -> (Uuid, String) {
    let pubkey = hex::encode(key.verifying_key().to_bytes());
    let (s, c) = post(
        app,
        "/v1/devices/challenge",
        json!({"public_key":pubkey}),
        Some(user),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{c}");
    let signature = hex::encode(
        key.sign(c["message"].as_str().unwrap().as_bytes())
            .to_bytes(),
    );
    let input = json!({"challenge_id":c["challenge_id"],"signature":signature,"name":name,"platform":"windows","can_host":host,"can_files":true});
    let (s, b) = post(app, "/v1/devices/bind", input.clone(), Some(user), None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (replay, _) = post(app, "/v1/devices/bind", input, Some(user), None).await;
    assert_eq!(replay, StatusCode::BAD_REQUEST);
    (
        Uuid::parse_str(b["id"].as_str().unwrap()).unwrap(),
        b["device_token"].as_str().unwrap().to_owned(),
    )
}
async fn online(app: &Router, token: &str) -> i64 {
    let (s, v) = post(app, "/v1/devices/heartbeat", json!({}), Some(token), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["generation"].as_i64().unwrap()
}

#[tokio::test]
async fn postgres_identity_device_and_grant_lifecycle() {
    let url = std::env::var("FARSAIL_TEST_DATABASE_URL")
        .expect("set dedicated FARSAIL_TEST_DATABASE_URL");
    let admin = PgPool::connect(&url).await.unwrap();
    let schema = format!("fs_test_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .after_connect(move |conn, _| {
            let sql = format!("SET search_path TO {search_path}");
            Box::pin(async move {
                sqlx::query(&sql).execute(conn).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    let mut previous = sqlx::migrate!("./migrations");
    previous.migrations = std::borrow::Cow::Owned(
        previous
            .iter()
            .filter(|m| m.version < 20261009000000)
            .cloned()
            .collect(),
    );
    previous.run(&pool).await.unwrap();
    let old_constraint: String = sqlx::query_scalar("SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid='devices'::regclass AND conname='devices_platform_check'")
        .fetch_one(&pool).await.unwrap();
    assert!(!old_constraint.contains("linux"));
    let mailer = Mailer::memory();
    let app = router(AppState {
        pool: pool.clone(),
        mailer: mailer.clone(),
        allowed_relays: std::sync::Arc::new(vec![]),
    });

    let (_alice_id, alice) = register(&app, &mailer, "alice@example.test").await;
    // Upgrade a populated installation, retaining historical migration checksums.
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    let upgraded_constraint: String = sqlx::query_scalar("SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid='devices'::regclass AND conname='devices_platform_check'")
        .fetch_one(&pool).await.unwrap();
    assert!(upgraded_constraint.contains("linux"));
    for (email, password, expected) in [
        (
            "missing@example.test",
            "wrong-password",
            "account_not_found",
        ),
        ("alice@example.test", "wrong-password", "invalid_password"),
    ] {
        let (status, body) = post(
            &app,
            "/v1/auth/login",
            json!({"email":email,"password":password}),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], expected);
    }
    let (bob_id, bob) = register(&app, &mailer, "bob@example.test").await;
    sqlx::query("UPDATE users SET role='admin' WHERE id=$1")
        .bind(bob_id)
        .execute(&pool)
        .await
        .unwrap();
    let (_charlie_id, charlie) = register(&app, &mailer, "charlie@example.test").await;
    let (s, me) = call(&app, "GET", "/v1/me", Value::Null, Some(&alice), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(me["email"], "alice@example.test");
    let alice_key = signing_key();
    let bob_key = signing_key();
    // Linux cannot host screens, even if a caller bypasses the desktop UI.
    let (status, challenge) = post(
        &app,
        "/v1/devices/challenge",
        json!({"public_key":hex::encode(alice_key.verifying_key().to_bytes())}),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for (can_host, can_files) in [(true, false), (true, true)] {
        let (status, _) = post(&app, "/v1/devices/bind", json!({"challenge_id":challenge["challenge_id"], "signature":hex::encode(alice_key.sign(challenge["message"].as_str().unwrap().as_bytes()).to_bytes()), "name":"Ubuntu", "platform":"linux", "can_host":can_host, "can_files":can_files}), Some(&alice), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (alice_device, alice_device_token) = bind(&app, &alice, &alice_key, "Alice", false).await;
    let (bob_device, bob_device_token) = bind(&app, &bob, &bob_key, "Bob", true).await;

    // Internal admission is independent of application grants and fails closed.
    let secret = "disposable-integration-relay-secret-32bytes";
    let admission = farsail_coordinator::relay_access::router(pool.clone(), secret).unwrap();
    async fn admit(app: &Router, secret: Option<&str>, key: &str) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri("/internal/relay-access")
            .header("x-iroh-nodeid", key);
        if let Some(secret) = secret {
            request = request.header("authorization", format!("Bearer {secret}"));
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
    let public_key = hex::encode(alice_key.verifying_key().to_bytes());
    assert_eq!(
        admit(&admission, None, &public_key).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        admit(&admission, Some("wrong"), &public_key).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        admit(&admission, Some(secret), "invalid").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        admit(&admission, Some(secret), &"00".repeat(32)).await,
        (StatusCode::OK, json!(false))
    );
    assert_eq!(
        admit(&admission, Some(secret), &public_key).await,
        (StatusCode::OK, json!(true))
    );
    for (table, field, id, bad, good) in [
        ("devices", "enabled", alice_device, "false", "true"),
        ("devices", "bound", alice_device, "false", "true"),
        ("users", "enabled", _alice_id, "false", "true"),
        ("users", "verified", _alice_id, "false", "true"),
    ] {
        sqlx::query(&format!("UPDATE {table} SET {field}={bad} WHERE id=$1"))
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            admit(&admission, Some(secret), &public_key).await.1,
            json!(false)
        );
        if table == "users" {
            let (status, body) = post(
                &app,
                "/v1/auth/login",
                json!({"email":"alice@example.test","password":"correct horse battery staple"}),
                None,
                None,
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(
                body["error"],
                if field == "enabled" {
                    "account_disabled"
                } else {
                    "email_not_verified"
                }
            );
        }
        sqlx::query(&format!("UPDATE {table} SET {field}={good} WHERE id=$1"))
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE auth_sessions SET revoked_at=now() WHERE id=(SELECT credential_session_id FROM devices WHERE id=$1)")
        .bind(alice_device).execute(&pool).await.unwrap();
    assert_eq!(
        admit(&admission, Some(secret), &public_key).await.1,
        json!(false)
    );
    sqlx::query("UPDATE auth_sessions SET revoked_at=NULL WHERE id=(SELECT credential_session_id FROM devices WHERE id=$1)")
        .bind(alice_device).execute(&pool).await.unwrap();

    let (s, _) = call(
        &app,
        "GET",
        &format!("/v1/devices/{bob_device}"),
        Value::Null,
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, v) = call(
        &app,
        "GET",
        "/v1/devices?limit=100",
        Value::Null,
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v.as_array().unwrap().len(), 1);
    let (s, _) = call(
        &app,
        "GET",
        "/v1/devices",
        Value::Null,
        Some(&alice_device_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = post(&app, "/v1/devices/heartbeat", json!({}), Some(&alice), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let first = online(&app, &alice_device_token).await;
    let second = online(&app, &alice_device_token).await;
    assert!(second > first);
    let (s, _) = post(
        &app,
        "/v1/devices/heartbeat",
        json!({"generation":first}),
        Some(&alice_device_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    // An opt-in wait must never rotate an unestablished generation.
    let (s, _) = post(
        &app,
        "/v1/devices/heartbeat",
        json!({"wait_for_next":true}),
        Some(&alice_device_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, legacy) = post(
        &app,
        "/v1/devices/heartbeat",
        json!({"generation":second}),
        Some(&alice_device_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(legacy.get("standby_wait_ms").is_none());
    sqlx::query("UPDATE devices SET last_seen_at='2000-01-01' WHERE id=$1")
        .bind(alice_device)
        .execute(&pool)
        .await
        .unwrap();
    let wait = tokio::spawn({
        let app = app.clone();
        let proof = alice_device_token.clone();
        async move {
            post(
                &app,
                "/v1/devices/heartbeat",
                json!({"generation":second,"wait_for_next":true}),
                Some(&proof),
                None,
            )
            .await
        }
    });
    let accepted_lease: chrono::DateTime<chrono::Utc> =
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let row: (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) =
                    sqlx::query_as("SELECT last_seen_at,lease_until FROM devices WHERE id=$1")
                        .bind(alice_device)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                if row.0.timestamp() > 1_000_000_000 {
                    break row.1;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    assert!(
        !wait.is_finished(),
        "wait endpoint replied before its server delay"
    );
    let (s, waited) = wait.await.unwrap();
    assert_eq!(s, StatusCode::OK);
    assert_eq!(waited["standby_wait_ms"], 15000);
    assert!(waited["expires_in"].as_i64().unwrap() <= 45);
    let after_lease: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT lease_until FROM devices WHERE id=$1")
            .bind(alice_device)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        accepted_lease, after_lease,
        "delivering a response must not extend device authority"
    );
    // A disabled device must not receive a successful acknowledgement from an
    // old, still-open request. Use a separate device to preserve later cases.
    let sleeper_key = signing_key();
    let (sleeper, sleeper_token) = bind(&app, &alice, &sleeper_key, "Idle probe", false).await;
    let sleeper_generation = online(&app, &sleeper_token).await;
    sqlx::query("UPDATE devices SET last_seen_at='2000-01-01' WHERE id=$1")
        .bind(sleeper)
        .execute(&pool)
        .await
        .unwrap();
    let revoked_wait = tokio::spawn({
        let app = app.clone();
        let proof = sleeper_token.clone();
        async move {
            post(
                &app,
                "/v1/devices/heartbeat",
                json!({"generation":sleeper_generation,"wait_for_next":true}),
                Some(&proof),
                None,
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let seen: chrono::DateTime<chrono::Utc> =
                sqlx::query_scalar("SELECT last_seen_at FROM devices WHERE id=$1")
                    .bind(sleeper)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            if seen.timestamp() > 1_000_000_000 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    sqlx::query("UPDATE devices SET enabled=false WHERE id=$1")
        .bind(sleeper)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(revoked_wait.await.unwrap().0, StatusCode::UNAUTHORIZED);
    sqlx::query("DELETE FROM devices WHERE id=$1")
        .bind(sleeper)
        .execute(&pool)
        .await
        .unwrap();
    let (s, _) = post(
        &app,
        "/v1/devices/heartbeat",
        json!({"generation":second}),
        Some(&alice_device_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let bob_generation = online(&app, &bob_device_token).await;

    // Two valid challenges for one key race through the PostgreSQL unique constraint.
    let racing = signing_key();
    let key_hex = hex::encode(racing.verifying_key().to_bytes());
    let (_, c1) = post(
        &app,
        "/v1/devices/challenge",
        json!({"public_key":key_hex}),
        Some(&alice),
        None,
    )
    .await;
    let (_, c2) = post(
        &app,
        "/v1/devices/challenge",
        json!({"public_key":key_hex}),
        Some(&alice),
        None,
    )
    .await;
    let b1 = json!({"challenge_id":c1["challenge_id"],"signature":hex::encode(racing.sign(c1["message"].as_str().unwrap().as_bytes()).to_bytes()),"name":"race","platform":"windows","can_host":false,"can_files":false});
    let b2 = json!({"challenge_id":c2["challenge_id"],"signature":hex::encode(racing.sign(c2["message"].as_str().unwrap().as_bytes()).to_bytes()),"name":"race","platform":"windows","can_host":false,"can_files":false});
    let (r1, r2) = tokio::join!(
        post(&app, "/v1/devices/bind", b1, Some(&alice), None),
        post(&app, "/v1/devices/bind", b2, Some(&alice), None)
    );
    assert_eq!(r1.0, StatusCode::OK, "{:?}", r1.1);
    assert_eq!(r2.0, StatusCode::OK, "{:?}", r2.1);
    assert_eq!(r1.1["id"], r2.1["id"]);
    let count: (i64,) =
        sqlx::query_as("SELECT count(*) FROM devices WHERE public_key=$1 AND bound")
            .bind(racing.verifying_key().to_bytes().as_slice())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count.0, 1);
    let (s, foreign_challenge) = post(
        &app,
        "/v1/devices/challenge",
        json!({"public_key":hex::encode(bob_key.verifying_key().to_bytes())}),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s,_) = post(&app,"/v1/devices/bind",json!({"challenge_id":foreign_challenge["challenge_id"],"signature":hex::encode(bob_key.sign(foreign_challenge["message"].as_str().unwrap().as_bytes()).to_bytes()),"name":"stolen","platform":"windows","can_host":true,"can_files":true}),Some(&alice),None).await;
    assert_eq!(s, StatusCode::CONFLICT); // Even proof cannot silently overwrite an existing owner.

    let (_, invite) = post(
        &app,
        "/v1/invitations",
        json!({"target_device_id":bob_device,"permission":"view"}),
        Some(&bob),
        None,
    )
    .await;
    let (s,request)=post(&app,"/v1/remote/request",json!({"source_device_id":alice_device,"target_device_id":bob_device,"permission":"view","invitation_code":invite["code"]}),Some(&alice),Some(&alice_device_token)).await;
    assert_eq!(s, StatusCode::OK, "{request}");
    let remote_id = request["id"].as_str().unwrap();
    let (s, v) = call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}"),
        Value::Null,
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["state"], "pending");
    let (_, own_sessions) = call(
        &app,
        "GET",
        "/v1/remote/sessions",
        Value::Null,
        Some(&alice),
        None,
    )
    .await;
    assert!(
        own_sessions
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == remote_id)
    );
    let (_, foreign_sessions) = call(
        &app,
        "GET",
        "/v1/remote/sessions",
        Value::Null,
        Some(&charlie),
        None,
    )
    .await;
    assert!(foreign_sessions.as_array().unwrap().is_empty());
    let (s, _) = call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}"),
        Value::Null,
        Some(&charlie),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s,_) = post(&app,"/v1/remote/request",json!({"source_device_id":alice_device,"target_device_id":bob_device,"permission":"view","invitation_code":invite["code"]}),Some(&alice),Some(&alice_device_token)).await;
    assert_eq!(s, StatusCode::FORBIDDEN); // One-use invitation.
    let (s, _) = call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}/grant"),
        Value::Null,
        Some("bogus"),
        Some(&alice_device_token),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, audit) = call(
        &app,
        "GET",
        "/v1/admin/audit",
        Value::Null,
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(!audit.as_array().unwrap().is_empty());
    let (s, _) = call(
        &app,
        "GET",
        "/v1/admin/audit",
        Value::Null,
        Some(&charlie),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = post(
        &app,
        &format!("/v1/remote/{remote_id}/decide"),
        json!({"approve":true}),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED); // User or admin tokens cannot approve as a device.
    let (s, grant) = post(
        &app,
        &format!("/v1/remote/{remote_id}/decide"),
        json!({"approve":true}),
        Some(&bob_device_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{grant}");
    assert_eq!(grant["permission"], "view");
    let (s, v) = call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}"),
        Value::Null,
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["state"], "approved");
    assert!(v.get("grant_token").is_none());
    let grant_token = grant["grant_token"].as_str().unwrap();
    let (s, g) = call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}/grant"),
        Value::Null,
        Some(grant_token),
        Some(&alice_device_token),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{g}");
    assert_eq!(g["permission"], "view");
    let alice_addr =
        iroh::EndpointAddr::new(iroh::SecretKey::from_bytes(&alice_key.to_bytes()).public())
            .with_ip_addr("127.0.0.1:43001".parse().unwrap());
    let bob_addr =
        iroh::EndpointAddr::new(iroh::SecretKey::from_bytes(&bob_key.to_bytes()).public())
            .with_ip_addr("127.0.0.1:43002".parse().unwrap());
    let (s, _) = transport_call(
        &app,
        "POST",
        "/v1/devices/endpoint-address",
        json!({"generation":first,"endpoint_addr":alice_addr}),
        &alice_device_token,
        None,
        first,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT); // Stale process cannot publish.
    for (token, generation, addr) in [
        (&alice_device_token, second, &alice_addr),
        (&bob_device_token, bob_generation, &bob_addr),
    ] {
        let (s, v) = transport_call(
            &app,
            "POST",
            "/v1/devices/endpoint-address",
            json!({"generation":generation,"endpoint_addr":addr}),
            token,
            None,
            generation,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    // A delayed old publication must not overwrite a newer generation at conflict update.
    let stale = sqlx::query("INSERT INTO device_endpoint_addresses(device_id,generation,endpoint_addr) VALUES($1,$2,$3) ON CONFLICT(device_id) DO UPDATE SET generation=EXCLUDED.generation,endpoint_addr=EXCLUDED.endpoint_addr WHERE device_endpoint_addresses.generation<=EXCLUDED.generation")
        .bind(alice_device).bind(first).bind(serde_json::to_string(&alice_addr).unwrap()).execute(&pool).await.unwrap();
    assert_eq!(stale.rows_affected(), 0);
    let (stored_generation,): (i64,) =
        sqlx::query_as("SELECT generation FROM device_endpoint_addresses WHERE device_id=$1")
            .bind(alice_device)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored_generation, second);
    let (s, v) = transport_call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}/peer-address"),
        Value::Null,
        &alice_device_token,
        None,
        second,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["endpoint_addr"], serde_json::to_value(&bob_addr).unwrap());
    let (s, _) = transport_call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}/peer-address"),
        Value::Null,
        &alice_device_token,
        None,
        first,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, g) = transport_call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}/transport-grant"),
        Value::Null,
        grant_token,
        Some(&alice_device_token),
        second,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{g}");
    assert!(g["expires_in"].as_i64().unwrap() > 0);
    let (s, _) = transport_call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}/transport-grant"),
        Value::Null,
        grant_token,
        Some(&alice_device_token),
        first,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let malicious =
        iroh::EndpointAddr::new(iroh::SecretKey::from_bytes(&bob_key.to_bytes()).public())
            .with_relay_url("https://user:secret@evil.example/?token=x".parse().unwrap());
    let (s, _) = transport_call(
        &app,
        "POST",
        "/v1/devices/endpoint-address",
        json!({"generation":bob_generation,"endpoint_addr":malicious}),
        &bob_device_token,
        None,
        bob_generation,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}/grant"),
        Value::Null,
        Some(grant_token),
        r2.1["device_token"].as_str(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN); // Third device cannot use the grant.
    assert_eq!(
        report_transport_end(&app, remote_id, &alice_device_token).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        report_transport_end(&app, remote_id, &alice).await,
        StatusCode::OK
    );
    let (_, ended) = call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}"),
        Value::Null,
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(ended["state"], "expired");
    assert!(ended["grant_expires_at"].is_string());
    assert_eq!(
        report_transport_end(&app, remote_id, &bob_device_token).await,
        StatusCode::OK
    );
    let (_, history) = call(
        &app,
        "GET",
        "/v1/remote/sessions",
        Value::Null,
        Some(&bob),
        None,
    )
    .await;
    assert!(history.as_array().unwrap().contains(&ended));
    let erased: bool =
        sqlx::query_scalar("SELECT grant_hash IS NULL FROM remote_sessions WHERE id=$1")
            .bind(Uuid::parse_str(remote_id).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(erased);
    for (method, endpoint, bearer, device, generation) in [
        (
            "GET",
            "grant",
            grant_token,
            Some(alice_device_token.as_str()),
            second,
        ),
        (
            "GET",
            "transport-grant",
            grant_token,
            Some(alice_device_token.as_str()),
            second,
        ),
        (
            "POST",
            "renew",
            bob_device_token.as_str(),
            None,
            bob_generation,
        ),
        (
            "POST",
            "transport-renew",
            bob_device_token.as_str(),
            None,
            bob_generation,
        ),
    ] {
        let (status, _) = transport_call(
            &app,
            method,
            &format!("/v1/remote/{remote_id}/{endpoint}"),
            Value::Null,
            bearer,
            device,
            generation,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{endpoint}");
    }
    let (status, _) = transport_call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}/peer-address"),
        Value::Null,
        &alice_device_token,
        None,
        second,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (s, _) = post(
        &app,
        &format!("/v1/remote/{remote_id}/revoke"),
        json!({}),
        Some(&bob_device_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        report_transport_end(&app, remote_id, &alice).await,
        StatusCode::OK
    );
    let (_, v) = call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}"),
        Value::Null,
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(v["state"], "revoked");
    assert!(v["grant_expires_at"].is_null());
    let (s, _) = call(
        &app,
        "GET",
        &format!("/v1/remote/{remote_id}/grant"),
        Value::Null,
        Some(grant_token),
        Some(&alice_device_token),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (_, invite2) = post(
        &app,
        "/v1/invitations",
        json!({"target_device_id":bob_device,"permission":"view"}),
        Some(&bob),
        None,
    )
    .await;
    let (_,request2)=post(&app,"/v1/remote/request",json!({"source_device_id":alice_device,"target_device_id":bob_device,"permission":"view","invitation_code":invite2["code"]}),Some(&alice),Some(&alice_device_token)).await;
    let id2 = request2["id"].as_str().unwrap();
    let (_, grant2) = post(
        &app,
        &format!("/v1/remote/{id2}/decide"),
        json!({"approve":true}),
        Some(&bob_device_token),
        None,
    )
    .await;
    sqlx::query("UPDATE remote_sessions SET grant_until=now()-interval '1 second' WHERE id=$1")
        .bind(Uuid::parse_str(id2).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let (s, _) = call(
        &app,
        "GET",
        &format!("/v1/remote/{id2}/grant"),
        Value::Null,
        Some(grant2["grant_token"].as_str().unwrap()),
        Some(&alice_device_token),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = post(
        &app,
        &format!("/v1/remote/{id2}/renew"),
        json!({}),
        Some(&bob_device_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (_, v) = call(
        &app,
        "GET",
        &format!("/v1/remote/{id2}"),
        Value::Null,
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(v["state"], "expired");
    assert_eq!(
        report_transport_end(&app, id2, &bob_device_token).await,
        StatusCode::OK
    );
    for can_host in [false, true] {
        let (status, _) = post(
            &app,
            "/v1/devices/capability",
            json!({"generation":bob_generation,"can_host":can_host}),
            Some(&bob_device_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(
        report_transport_end(&app, id2, &alice).await,
        StatusCode::OK
    );
    let (_, stopped) = call(
        &app,
        "GET",
        &format!("/v1/remote/{id2}"),
        Value::Null,
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(stopped["state"], "revoked");
    assert!(stopped["grant_expires_at"].is_null());

    let (_, invite3) = post(
        &app,
        "/v1/invitations",
        json!({"target_device_id":bob_device,"permission":"control"}),
        Some(&bob),
        None,
    )
    .await;
    let (s, request3) = post(&app,"/v1/remote/request",json!({"source_device_id":alice_device,"target_device_id":bob_device,"permission":"control","invitation_code":invite3["code"]}),Some(&alice),Some(&alice_device_token)).await;
    assert_eq!(s, StatusCode::OK);
    let id3 = request3["id"].as_str().unwrap();
    assert_eq!(
        report_transport_end(&app, id3, &alice).await,
        StatusCode::OK
    );
    let (s, _) = post(
        &app,
        &format!("/v1/remote/{id3}/decide"),
        json!({"approve":false}),
        Some(&bob_device_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        report_transport_end(&app, id3, &bob_device_token).await,
        StatusCode::OK
    );
    let (_, v) = call(
        &app,
        "GET",
        &format!("/v1/remote/{id3}"),
        Value::Null,
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(v["state"], "denied");

    let (_, login) = post(
        &app,
        "/v1/auth/login",
        json!({"email":"alice@example.test","password":"correct horse battery staple"}),
        None,
        None,
    )
    .await;
    let old_refresh = login["refresh_token"].as_str().unwrap();
    let (s, rotated) = post(
        &app,
        "/v1/auth/refresh",
        json!({"refresh_token":old_refresh}),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{rotated}");
    let (s, _) = post(
        &app,
        "/v1/auth/refresh",
        json!({"refresh_token":old_refresh}),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = post(
        &app,
        "/v1/auth/refresh",
        json!({"refresh_token":rotated["refresh_token"]}),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Admin powers do not grant a remote approval; device disable survives rebind attempts.
    let (s, _) = call(
        &app,
        "PUT",
        "/v1/admin/registration",
        json!({"value":"invite_only"}),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = post(
        &app,
        "/v1/auth/register",
        json!({"email":"invited@example.test","password":"correct horse battery staple"}),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, signup) = post(
        &app,
        "/v1/admin/signup-invitations",
        json!({"email":"invited@example.test"}),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s,_) = post(&app,"/v1/auth/register",json!({"email":"invited@example.test","password":"correct horse battery staple","invite_code":signup["code"]}),None,None).await;
    assert_eq!(s, StatusCode::OK);
    let (s,_) = post(&app,"/v1/auth/register",json!({"email":"invited@example.test","password":"correct horse battery staple","invite_code":signup["code"]}),None,None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = post(
        &app,
        &format!("/v1/admin/users/{bob_id}/enabled"),
        json!({"enabled":false}),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let racing_id = Uuid::parse_str(r1.1["id"].as_str().unwrap()).unwrap();
    let (s, _) = post(
        &app,
        &format!("/v1/admin/devices/{racing_id}/revoke"),
        json!({}),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, v) = call(&app, "GET", "/v1/devices", Value::Null, Some(&alice), None).await;
    assert_eq!(v.as_array().unwrap().len(), 2);
    assert!(
        v.as_array()
            .unwrap()
            .iter()
            .any(|d| d["id"] == r1.1["id"] && d["enabled"] == false)
    );
    let (_, c) = post(
        &app,
        "/v1/devices/challenge",
        json!({"public_key":key_hex}),
        Some(&alice),
        None,
    )
    .await;
    let (s,_) = post(&app,"/v1/devices/bind",json!({"challenge_id":c["challenge_id"],"signature":hex::encode(racing.sign(c["message"].as_str().unwrap().as_bytes()).to_bytes()),"name":"retry","platform":"windows","can_host":false,"can_files":false}),Some(&alice),None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = post(
        &app,
        &format!("/v1/admin/devices/{racing_id}/enabled"),
        json!({"enabled":true}),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_id, _new_device_token) = bind(&app, &alice, &racing, "reapproved", false).await;

    let (s, _) = post(
        &app,
        "/v1/auth/recovery/request",
        json!({"email":"alice@example.test"}),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let reset1 = mailer.messages().last().unwrap().token.clone();
    let (s, _) = post(
        &app,
        "/v1/auth/recovery/request",
        json!({"email":"alice@example.test"}),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let reset2 = mailer.messages().last().unwrap().token.clone();
    let (s, _) = post(
        &app,
        "/v1/auth/recovery/complete",
        json!({"token":reset1,"password":"new correct horse battery staple"}),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = post(
        &app,
        "/v1/auth/recovery/complete",
        json!({"token":reset2,"password":"third correct horse battery staple"}),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = call(&app, "GET", "/v1/me", Value::Null, Some(&alice), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = post(
        &app,
        "/v1/devices/heartbeat",
        json!({}),
        Some(&alice_device_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED); // Recovery revoked credential's issuing login.
    let (s, v) = post(
        &app,
        "/v1/auth/login",
        json!({"email":"alice@example.test","password":"new correct horse battery staple"}),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let new_alice = v["access_token"].as_str().unwrap();
    let alice_id = Uuid::parse_str(me["id"].as_str().unwrap()).unwrap();
    let (s, _) = post(
        &app,
        &format!("/v1/admin/users/{alice_id}/enabled"),
        json!({"enabled":false}),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call(&app, "GET", "/v1/me", Value::Null, Some(new_alice), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = post(
        &app,
        "/v1/devices/heartbeat",
        json!({}),
        Some(&alice_device_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = post(&app, "/v1/auth/logout", json!({}), Some(&bob), None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = post(
        &app,
        "/v1/devices/heartbeat",
        json!({}),
        Some(&bob_device_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}

#[tokio::test]
async fn verification_codes_are_bound_expiring_limited_and_single_use() {
    use sha2::{Digest, Sha256};
    let url = std::env::var("FARSAIL_TEST_DATABASE_URL").expect("dedicated test database");
    let admin = PgPool::connect(&url).await.unwrap();
    let schema = format!("fs_test_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .after_connect(move |conn, _| {
            let sql = format!("SET search_path TO {search_path}");
            Box::pin(async move {
                sqlx::query(&sql).execute(conn).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    let mailer = Mailer::memory();
    let app = router(AppState {
        pool: pool.clone(),
        mailer: mailer.clone(),
        allowed_relays: std::sync::Arc::new(vec![]),
    });
    let password = "correct horse battery staple";
    let email = "codes@example.test";
    let (status, _) = post(
        &app,
        "/v1/auth/register",
        json!({"email":email,"password":password}),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let original = mailer.messages().last().unwrap().token.clone();
    assert_eq!(original.len(), 6);
    assert!(original.bytes().all(|c| c.is_ascii_digit()));
    assert_eq!(
        mailer.messages().last().unwrap().subject,
        "FarSail 遥舟｜邮箱验证"
    );
    let remaining: f64 = sqlx::query_scalar("SELECT extract(epoch FROM expires_at-now())::double precision FROM email_tokens WHERE consumed_at IS NULL").fetch_one(&pool).await.unwrap();
    assert!(remaining > 590.0 && remaining <= 600.0);
    let (status, _) = post(
        &app,
        "/v1/auth/verify",
        json!({"token":original}),
        None,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "six-digit code requires account context"
    );
    for (wrong_email, wrong_password) in [
        (email, "incorrect password"),
        ("missing@example.test", password),
    ] {
        let (status, _) = post(
            &app,
            "/v1/auth/verify/resend",
            json!({"email":wrong_email,"password":wrong_password}),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            mailer.messages().len(),
            1,
            "ineligible requests do not send"
        );
    }
    let (status, _) = post(
        &app,
        "/v1/auth/verify/resend",
        json!({"email":email,"password":password}),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let latest = mailer.messages().last().unwrap().token.clone();
    assert_ne!(original, latest);
    for (which_email, code) in [
        (email, original.as_str()),
        ("other@example.test", latest.as_str()),
    ] {
        let (status, _) = post(
            &app,
            "/v1/auth/verify",
            json!({"email":which_email,"token":code}),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let input = json!({"email":" CODES@EXAMPLE.TEST ","token":latest});
    let (a, b) = tokio::join!(
        post(&app, "/v1/auth/verify", input.clone(), None, None),
        post(&app, "/v1/auth/verify", input, None, None)
    );
    assert!(matches!(
        (a.0, b.0),
        (StatusCode::OK, StatusCode::BAD_REQUEST) | (StatusCode::BAD_REQUEST, StatusCode::OK)
    ));
    let (status, _) = post(
        &app,
        "/v1/auth/verify/resend",
        json!({"email":email,"password":password}),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        mailer.messages().len(),
        2,
        "verified accounts do not resend"
    );
    // Synthetic fixed codes demonstrate equal codes in separate accounts are isolated.
    for account in [
        "bound-a@example.test",
        "bound-b@example.test",
        "expired@example.test",
        "limited@example.test",
        "legacy@example.test",
        "disabled@example.test",
        "racing@example.test",
    ] {
        let (status, _) = post(
            &app,
            "/v1/auth/register",
            json!({"email":account,"password":password}),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let digest = Sha256::digest(format!("verify-code:{account}:012345")).to_vec();
        sqlx::query("UPDATE email_tokens SET token_hash=$1 WHERE user_id=(SELECT id FROM users WHERE email=$2) AND kind='verify' AND consumed_at IS NULL").bind(digest).bind(account).execute(&pool).await.unwrap();
    }
    for account in ["bound-a@example.test", "bound-b@example.test"] {
        let (status, _) = post(
            &app,
            "/v1/auth/verify",
            json!({"email":account,"token":"012345"}),
            None,
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "same leading-zero code bound to each account"
        );
    }
    sqlx::query("UPDATE email_tokens SET expires_at=now()-interval '1 second' WHERE user_id=(SELECT id FROM users WHERE email='expired@example.test')").execute(&pool).await.unwrap();
    sqlx::query("UPDATE users SET enabled=false WHERE email='disabled@example.test'")
        .execute(&pool)
        .await
        .unwrap();
    for account in ["expired@example.test", "disabled@example.test"] {
        let (status, _) = post(
            &app,
            "/v1/auth/verify",
            json!({"email":account,"token":"012345"}),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    for _ in 0..5 {
        let (status, _) = post(
            &app,
            "/v1/auth/verify",
            json!({"email":"limited@example.test","token":"999999"}),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (status, _) = post(
        &app,
        "/v1/auth/verify",
        json!({"email":"limited@example.test","token":"012345"}),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let legacy = "L".repeat(43);
    sqlx::query("UPDATE email_tokens SET token_hash=$1 WHERE user_id=(SELECT id FROM users WHERE email='legacy@example.test')").bind(Sha256::digest(legacy.as_bytes()).to_vec()).execute(&pool).await.unwrap();
    let (status, _) = post(&app, "/v1/auth/verify", json!({"token":legacy}), None, None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "already-issued legacy tokens remain usable"
    );
    let input = json!({"email":"racing@example.test","password":password});
    let (a, b) = tokio::join!(
        post(&app, "/v1/auth/verify/resend", input.clone(), None, None),
        post(&app, "/v1/auth/verify/resend", input, None, None)
    );
    assert_eq!((a.0, b.0), (StatusCode::OK, StatusCode::OK));
    let active: i64 = sqlx::query_scalar("SELECT count(*) FROM email_tokens WHERE user_id=(SELECT id FROM users WHERE email='racing@example.test') AND kind='verify' AND consumed_at IS NULL").fetch_one(&pool).await.unwrap();
    assert_eq!(
        active, 1,
        "concurrent resends keep exactly one current code"
    );
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
}
