//! The whole daemon in its own process, driven over HTTP and the events WebSocket.
//!
//! A unit test rather than an integration test, which would need the library and the
//! executable compiled again: the process is this test binary running only [`daemon`].

use std::{
    net::{Ipv4Addr, TcpListener},
    process::Stdio,
    time::Duration,
};

use futures::{SinkExt, StreamExt};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Error as WsError, Message as WsMessage, client::IntoClientRequest},
};

/// Tells [`daemon`] its arguments, one per line.
const ARGS: &str = "HTTP_SMOKE_ARGS";

/// The web password chosen during first-run setup.
const PASSWORD: &str = "smoke-secret";

trait Send {
    /// Sends the request; panics when it gets no response.
    async fn sent(self) -> reqwest::Response;
    /// Sends the request, expecting a success with a JSON body.
    async fn ok_json(self) -> Value;
}

impl Send for reqwest::RequestBuilder {
    async fn sent(self) -> reqwest::Response {
        self.send().await.unwrap()
    }

    async fn ok_json(self) -> Value {
        let response = self.sent().await.error_for_status().unwrap();
        response.json().await.unwrap()
    }
}

/// Asserts that `response` is a JSON error with `status` and returns its message.
async fn error(response: reqwest::Response, status: StatusCode) -> String {
    assert_eq!(response.status(), status, "{}", response.url());
    let body: Value = response.json().await.unwrap();
    body["error"].as_str().expect("a JSON error").to_owned()
}

#[test]
#[ignore = "the daemon process of daemon_http_smoke"]
fn daemon() {
    let Ok(args) = std::env::var(ARGS) else {
        return;
    };
    let args = ["slskr"].into_iter().chain(args.lines());
    let cli = crate::Cli::parse_from(args, |_| None).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(crate::run(cli, &[])).unwrap();
}

#[tokio::test]
async fn daemon_http_smoke() {
    let data_dir = tempfile::tempdir().unwrap();
    let shares_dir = data_dir.path().join("shared");
    let content_dir = data_dir.path().join("www");
    std::fs::create_dir_all(&shares_dir).unwrap();
    std::fs::create_dir_all(content_dir.join("assets")).unwrap();
    std::fs::write(shares_dir.join("sample.txt"), "shared sample").unwrap();
    std::fs::write(content_dir.join("index.html"), "smoke index").unwrap();
    std::fs::write(content_dir.join("assets/smoke.txt"), "static asset").unwrap();

    // Reserve an ephemeral loopback port, then let the daemon own it.
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let share_path = serde_json::to_string(&shares_dir.to_string_lossy()).unwrap();
    // JSON string escaping is valid TOML basic-string escaping.
    let config = format!(
        "[soulseek]\nconnect = false\n\n[shares]\ndirectories = [{share_path}]\n\n[web]\nlisten = \"127.0.0.1:{port}\"\nurl_base = \"/client\"\nusername = \"smoke\"\n"
    );
    std::fs::write(data_dir.path().join("slskr.toml"), &config).unwrap();

    let mut command = Command::new(std::env::current_exe().unwrap());
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"SLSKR_") {
            command.env_remove(name);
        }
    }
    let args = format!(
        "--no-connect\n--data-dir\n{}\n--web-dir\n{}",
        data_dir.path().display(),
        content_dir.display()
    );
    let mut daemon = command
        .args(["http_smoke::daemon", "--exact", "--ignored", "--nocapture"])
        .env(ARGS, args)
        .kill_on_drop(true)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(daemon.stderr.take().unwrap()).lines();
    let base = format!("http://127.0.0.1:{port}");
    // The session cookie's path is the url_base, so use the prefixed API.
    let api = format!("{base}/client/api");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .cookie_store(true)
        .build()
        .unwrap();

    timeout(Duration::from_secs(30), async {
        loop {
            if daemon.try_wait().unwrap().is_some() {
                panic!("slskr exited before the HTTP listener became ready");
            }
            if client
                .get(format!("{api}/application"))
                .send()
                .await
                .is_ok()
            {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("slskr HTTP listener did not become ready");

    // First run: no web password anywhere, so the API waits for setup.
    let gated = client.get(format!("{api}/application")).sent().await;
    let gated = error(gated, StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(gated, "setup required");
    let auth: Value = client.get(format!("{api}/auth")).ok_json().await;
    assert_eq!(auth, json!({"enabled": true, "setup_required": true}));
    // The setup code and URL are printed on stderr.
    let (code, url) = timeout(Duration::from_secs(10), async {
        let (mut code, mut url) = (None, None);
        while code.is_none() || url.is_none() {
            let line = stderr.next_line().await.unwrap().expect("setup banner");
            if let Some(rest) = line.split("Setup code").nth(1) {
                code = rest.rsplit(' ').next().map(str::to_owned);
            }
            if let Some(rest) = line.split("Open ").nth(1) {
                url = rest.split(' ').next().map(str::to_owned);
            }
        }
        (code.unwrap(), url.unwrap())
    })
    .await
    .expect("the setup banner was printed");
    assert_eq!(url, format!("{base}/client/setup"));
    // Keep draining stderr so the daemon never blocks on it.
    tokio::spawn(async move { while let Ok(Some(_)) = stderr.next_line().await {} });

    // Through a (pretend) reverse proxy the caller is not local and needs the code.
    let setup_status = |proxied: bool| {
        let mut request = client.get(format!("{api}/setup"));
        if proxied {
            request = request.header("x-forwarded-for", "192.0.2.7");
        }
        request.sent()
    };
    let status: Value = setup_status(true).await.json().await.unwrap();
    assert_eq!(status["required"], true);
    assert_eq!(status["code_required"], true);
    assert_eq!(status["web_username_pinned"], true);
    let status: Value = setup_status(false).await.json().await.unwrap();
    assert_eq!(status["code_required"], false);
    let setup = |code: &str| {
        client
            .post(format!("{api}/setup"))
            .header("x-forwarded-for", "192.0.2.7")
            .json(&json!({
                "code": code,
                "web": {"username": "smoke", "password": PASSWORD},
            }))
            .sent()
    };
    let wrong = setup("AAAA-AAAA-AAAA").await;
    assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
    let done = setup(&code).await;
    assert_eq!(done.status(), StatusCode::CREATED);
    assert!(
        done.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .starts_with("slskr_session=")
    );
    // The setup cookie signs in; setup is over.
    let session = client.get(format!("{api}/session")).sent().await;
    assert_eq!(session.status(), StatusCode::OK);
    assert_eq!(setup(&code).await.status(), StatusCode::CONFLICT);
    let store = std::fs::read_to_string(data_dir.path().join("settings.json")).unwrap();
    assert!(store.contains("$argon2id$") && !store.contains(PASSWORD));
    client
        .delete(format!("{api}/session"))
        .sent()
        .await
        .error_for_status()
        .unwrap();

    let anonymous = client.get(format!("{api}/session")).sent().await;
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    let denied = client
        .post(format!("{api}/session"))
        .json(&json!({"username": "smoke", "password": "wrong"}))
        .sent()
        .await;
    assert_eq!(
        error(denied, StatusCode::UNAUTHORIZED).await,
        "Unauthorized"
    );

    let login = client
        .post(format!("{api}/session"))
        .json(&json!({"username": "smoke", "password": PASSWORD}))
        .sent()
        .await;
    assert_eq!(login.status(), StatusCode::CREATED);
    let cookie = login.headers()["set-cookie"].to_str().unwrap().to_owned();
    assert!(cookie.starts_with("slskr_session="), "{cookie}");
    for attribute in [
        "HttpOnly",
        "SameSite=Strict",
        "Path=/client",
        "Max-Age=2592000",
    ] {
        assert!(cookie.split("; ").any(|a| a == attribute), "{cookie}");
    }
    assert!(!cookie.contains("Secure"), "{cookie}");

    // Gzip is decoded before validating the JSON, and the limit applies after decoding.
    let downloads = format!("{api}/transfers/downloads");
    let gzip = |input: &[u8]| {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(input).unwrap();
        encoder.finish().unwrap()
    };
    for (encoding, body, status, message) in [
        (
            "gzip",
            gzip(br#"{"username":"peer","files":[]}"#),
            StatusCode::BAD_REQUEST,
            Some("At least one file is required"),
        ),
        (
            "gzip",
            gzip(&vec![b' '; 2 * 1024 * 1024 + 1]),
            StatusCode::PAYLOAD_TOO_LARGE,
            None,
        ),
        ("br", vec![0], StatusCode::UNSUPPORTED_MEDIA_TYPE, None),
    ] {
        let response = client
            .post(&downloads)
            .header("content-type", "application/json")
            .header("content-encoding", encoding)
            .body(body)
            .sent()
            .await;
        let error = error(response, status).await;
        if let Some(message) = message {
            assert_eq!(error, message);
        }
    }

    // Both application state and report JSON negotiate compression.
    for path in ["/application", "/reports/transfers/chart?buckets=60"] {
        for (accept, expected) in [
            ("br", None),
            ("br, gzip", Some("gzip")),
            ("gzip", Some("gzip")),
            ("identity", None),
        ] {
            let response = client
                .get(format!("{api}{path}"))
                .header("accept-encoding", accept)
                .sent()
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            let encoding = response.headers().get("content-encoding");
            assert_eq!(
                encoding.map(|v| v.to_str().unwrap()),
                expected,
                "{path} {accept}"
            );
        }
    }
    let login: Value = login.json().await.unwrap();
    assert_eq!(login, json!({"username": "smoke", "role": "admin"}));
    let session: Value = client.get(format!("{api}/session")).ok_json().await;
    assert_eq!(session, login);

    // Live events: the socket under url_base takes the session cookie and sends the
    // state snapshot on subscribe; a foreign Origin and a missing cookie are refused.
    let session_cookie = cookie.split(';').next().unwrap();
    let events_url = format!("ws://127.0.0.1:{port}/client/api/events");
    let events_request = |headers: &[(&str, &str)]| {
        let mut request = events_url.as_str().into_client_request().unwrap();
        for (name, value) in headers {
            request.headers_mut().insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        request
    };
    for (headers, status) in [
        (vec![], 401),
        (
            vec![
                ("cookie", session_cookie),
                ("origin", "http://evil.example"),
            ],
            403,
        ),
    ] {
        match connect_async(events_request(&headers)).await {
            Err(WsError::Http(response)) => assert_eq!(response.status().as_u16(), status),
            other => panic!("expected HTTP {status}, got {:?}", other.map(|_| ())),
        }
    }
    let (mut events, _) = timeout(
        Duration::from_secs(5),
        connect_async(events_request(&[
            ("cookie", session_cookie),
            ("origin", base.as_str()),
        ])),
    )
    .await
    .unwrap()
    .unwrap();
    events
        .send(WsMessage::Text(
            r#"{"type":"subscribe","topics":["state"]}"#.into(),
        ))
        .await
        .unwrap();
    let snapshot = loop {
        match timeout(Duration::from_secs(5), events.next())
            .await
            .unwrap()
        {
            Some(Ok(WsMessage::Text(text))) => break serde_json::from_str::<Value>(&text).unwrap(),
            Some(Ok(WsMessage::Ping(_))) => continue,
            other => panic!("expected the state snapshot, got {other:?}"),
        }
    };
    assert_eq!(snapshot["type"], "state");
    assert!(snapshot["data"]["shares"].get("scan_progress").is_some());
    events.close(None).await.unwrap();

    let state = client.get(format!("{api}/application")).ok_json().await;
    assert!(state["shares"].get("scan_progress").is_some());
    assert!(state.get("distributed_network").is_some());
    assert_eq!(state["server"]["state"], "disconnected");

    let options: Value = client.get(format!("{api}/config")).ok_json().await;
    assert_eq!(options["web"]["url_base"], "/client");
    assert_eq!(options["web"]["username"], "smoke");
    assert_eq!(options["web"]["password"], "*****");
    assert!(options["shares"].get("directories").is_some());

    // Settings: keys from slskr.toml are pinned, secrets are never returned.
    let settings: Value = client.get(format!("{api}/settings")).ok_json().await;
    let pinned: Vec<&str> = settings["pinned"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for key in [
        "soulseek.connect",
        "shares.directories",
        "web.listen",
        "web.url_base",
        "web.username",
    ] {
        assert!(pinned.contains(&key), "{key} not in {pinned:?}");
    }
    assert!(!pinned.contains(&"uploads.slots"));
    // Set during first-run setup: stored as a hash, not pinned.
    assert!(!pinned.contains(&"web.password"));
    assert_eq!(settings["secrets_set"], json!(["web.password"]));
    assert!(settings["values"]["web"].get("password").is_none());
    assert_eq!(settings["values"]["web"]["username"], "smoke");
    assert!(!settings.to_string().contains(PASSWORD), "{settings}");
    assert_eq!(settings["pending_restart"], false);

    let patch = |body: Value| client.patch(format!("{api}/settings")).json(&body);
    let changed: Value = patch(json!({"uploads": {"slots": 3}})).ok_json().await;
    assert_eq!(changed["values"]["uploads"]["slots"], 3);
    let metrics = client.get(format!("{api}/metrics")).ok_json().await;
    assert_eq!(metrics["upload_slots"], json!({"used": 0, "limit": 3}));
    let speeds = client.get(format!("{api}/metrics/speeds")).ok_json().await;
    assert_eq!(speeds["samples"][0]["download"], 0.0);
    assert_eq!(changed["pending_restart"], true);
    let store: Value = serde_json::from_str(
        &std::fs::read_to_string(data_dir.path().join("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(store["settings"], json!({"uploads": {"slots": 3}}));
    let pinned = patch(json!({"web": {"listen": "127.0.0.1:1"}}))
        .sent()
        .await;
    let pinned = error(pinned, StatusCode::CONFLICT).await;
    assert!(pinned.contains("web.listen"));
    let invalid = patch(json!({"uploads": {"slots": 0}})).sent().await;
    let invalid = error(invalid, StatusCode::BAD_REQUEST).await;
    assert!(invalid.contains("uploads.slots"));
    let reset = client.delete(format!("{api}/settings/uploads.slots"));
    let reset = reset.ok_json().await;
    assert_eq!(reset["values"]["uploads"]["slots"], 20);
    assert_eq!(reset["pending_restart"], false);
    // Removed endpoints and the old versioned prefix answer JSON 404s.
    for path in ["/options", "/v0/application", "/application/loopback"] {
        let gone = client.get(format!("{api}{path}")).sent().await;
        error(gone, StatusCode::NOT_FOUND).await;
    }

    // API keys: created once, used with X-API-Key, refused after deletion.
    let created = client
        .post(format!("{api}/api-keys"))
        .json(&json!({"name": "smoke-key", "role": "readwrite"}))
        .sent()
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created: Value = created.json().await.unwrap();
    let key = created["key"].as_str().unwrap().to_owned();
    let keyed = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let with_key = |path: &str| {
        keyed
            .get(format!("{api}{path}"))
            .header("X-API-Key", &key)
            .sent()
    };
    assert_eq!(with_key("/application").await.status(), StatusCode::OK);
    // Settings need an interactive sign-in.
    assert_eq!(
        with_key("/settings").await.status(),
        StatusCode::UNAUTHORIZED
    );
    let listed: Value = client.get(format!("{api}/settings")).ok_json().await;
    assert_eq!(
        listed["api_keys"],
        json!([{"name": "smoke-key", "role": "readwrite", "allow": ["0.0.0.0/0", "::/0"], "pinned": false}])
    );
    assert!(!listed.to_string().contains(&key));
    let deleted = client
        .delete(format!("{api}/api-keys/smoke-key"))
        .sent()
        .await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        with_key("/application").await.status(),
        StatusCode::UNAUTHORIZED
    );

    // Deleting a missing download is a 404; deletion is confined to the downloads root.
    let deletion = client
        .delete(format!("{api}/files/downloads?path=sample.txt"))
        .sent()
        .await;
    assert_eq!(deletion.status(), StatusCode::NOT_FOUND);
    for path in ["..%2Fslskr.toml", "", "%2E%2E"] {
        let refused = client
            .delete(format!("{api}/files/downloads?path={path}"))
            .sent()
            .await;
        assert!(
            matches!(refused.status().as_u16(), 400 | 403),
            "{path}: {}",
            refused.status()
        );
    }
    let listing: Value = client.get(format!("{api}/files/downloads")).ok_json().await;
    assert_eq!(listing["path"], "");
    assert!(listing["files"].is_array());

    // Requests the daemon cannot serve while disconnected, and malformed bodies.
    let search = client
        .post(format!("{api}/searches"))
        .json(&json!({"query": "smoke test"}))
        .sent()
        .await;
    assert!(
        error(search, StatusCode::CONFLICT)
            .await
            .contains("logged in")
    );
    // Server-dependent reads and sends answer 409 too, not 500.
    for path in ["users/someone/info", "users/someone/browse", "rooms"] {
        let response = client.get(format!("{api}/{path}")).sent().await;
        assert_eq!(response.status(), StatusCode::CONFLICT, "{path}");
    }
    let message = client
        .post(format!("{api}/conversations/someone/messages"))
        .json(&json!({"message": "hi"}))
        .sent()
        .await;
    assert_eq!(message.status(), StatusCode::CONFLICT);
    let connect = client.post(format!("{api}/server/connect")).sent().await;
    assert!(
        error(connect, StatusCode::CONFLICT)
            .await
            .contains("credentials")
    );
    let malformed = client
        .post(format!("{api}/searches"))
        .header("content-type", "application/json")
        .body("{not json")
        .sent()
        .await;
    error(malformed, StatusCode::BAD_REQUEST).await;
    let wrong_shape = client
        .post(format!("{api}/searches"))
        .json(&json!({"query": 5}))
        .sent()
        .await;
    assert_eq!(wrong_shape.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let not_allowed = client.put(format!("{api}/searches")).sent().await;
    error(not_allowed, StatusCode::METHOD_NOT_ALLOWED).await;
    let unknown_transfer = client
        .get(format!(
            "{api}/transfers/downloads/00000000-0000-0000-0000-000000000000"
        ))
        .sent()
        .await;
    assert_eq!(unknown_transfer.status(), StatusCode::NOT_FOUND);
    // Folder downloads: validation first, then 409 while not logged in.
    for (path, body, status) in [
        (
            "transfers/downloads",
            json!({"username": "peer", "root": "@@m\\Album",
                "files": [{"filename": "@@m\\Other\\a.flac", "size": 1}]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "transfers/downloads",
            json!({"username": "peer", "root": "@@m\\..",
                "files": [{"filename": "@@m\\..\\a.flac", "size": 1}]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "transfers/downloads",
            json!({"username": "peer", "root": "@@m\\Album",
                "files": [{"filename": "@@m\\Album\\CD1\\a.flac", "size": 1}]}),
            StatusCode::CONFLICT,
        ),
        (
            "transfers/downloads/folder",
            json!({"username": "", "path": "@@m\\Album"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "transfers/downloads/folder",
            json!({"username": "peer", "path": ""}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "transfers/downloads/folder",
            json!({"username": "peer", "path": "@@m\\Album\\..\\..", "recursive": true}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "transfers/downloads/folder",
            json!({"username": "peer", "path": "@@m\\Album", "recursive": true}),
            StatusCode::CONFLICT,
        ),
    ] {
        let response = client
            .post(format!("{api}/{path}"))
            .json(&body)
            .sent()
            .await;
        assert_eq!(response.status(), status, "{path} {body}");
        let error: Value = response.json().await.unwrap();
        assert!(error["error"].is_string(), "{path} {body}");
    }
    // Seed history before taking the first snapshot, with Soulseek disconnected. Times are
    // stored as nanoseconds since the epoch (2025-01-01T00:00:00Z and a minute later), ids
    // as their 16 UUID bytes, and paths in the interned path tables.
    const TRANSFER_ID: &str = "11111111-1111-1111-1111-111111111111";
    const STORED_ID: &str = "unhex(replace(?1, '-', ''))";
    rusqlite::Connection::open(data_dir.path().join("db/transfers.db"))
        .unwrap()
        .execute_batch(&format!(
            "INSERT INTO transfer_directories (path) VALUES ('album/');
             INSERT INTO transfer_files (directory_id, name)
                 SELECT directory_id, 'track.flac' FROM transfer_directories WHERE path = 'album/';
             INSERT INTO transfers (id, username, direction, file_id, size, state, requested_at, ended_at)
             VALUES (unhex('{}'), 'peer', 'Download', last_insert_rowid(), 1, 48,
                 1735689600000000000, 1735689660000000000);",
            TRANSFER_ID.replace('-', "")
        ))
        .unwrap();
    let report = format!(
        "{api}/reports/transfers/summary?start=2025-01-01T00:00:00Z&end=2025-01-02T00:00:00Z"
    );
    let report_size = |body: &Value| body["download"]["succeeded"]["total_bytes"].as_u64();
    let summary: Value = client.get(&report).ok_json().await;
    assert_eq!(report_size(&summary), Some(1));
    rusqlite::Connection::open(data_dir.path().join("db/transfers.db"))
        .unwrap()
        .execute(
            &format!("UPDATE transfers SET size = 2 WHERE id = {STORED_ID}"),
            [TRANSFER_ID],
        )
        .unwrap();
    let updated: Value = client.get(&report).ok_json().await;
    assert_eq!(report_size(&updated), Some(2));
    let anonymous = reqwest::get(&report).await.unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    let snapshot = client
        .get(&downloads)
        .sent()
        .await
        .error_for_status()
        .unwrap();
    let tag = snapshot.headers()[reqwest::header::ETAG].clone();
    assert!(tag.to_str().unwrap().starts_with("W/"));
    let snapshot: Value = snapshot.json().await.unwrap();
    assert_eq!(snapshot[0]["id"], TRANSFER_ID);
    let unchanged = client
        .get(&downloads)
        .header(reqwest::header::IF_NONE_MATCH, tag.clone())
        .sent()
        .await;
    assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(unchanged.headers()[reqwest::header::ETAG], tag);
    assert!(unchanged.bytes().await.unwrap().is_empty());
    for url in [
        format!("{downloads}?include_removed=true"),
        format!("{downloads}?username=someone-else"),
        format!("{api}/transfers/uploads"),
    ] {
        let scoped = client
            .get(url)
            .header(reqwest::header::IF_NONE_MATCH, tag.clone())
            .sent()
            .await;
        assert_eq!(scoped.status(), StatusCode::OK);
        assert_ne!(scoped.headers()[reqwest::header::ETAG], tag);
    }
    let removed = client
        .delete(format!("{downloads}/{TRANSFER_ID}"))
        .sent()
        .await;
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    let changed = client
        .get(&downloads)
        .header(reqwest::header::IF_NONE_MATCH, tag.clone())
        .sent()
        .await;
    assert_eq!(changed.status(), StatusCode::OK);
    assert_ne!(changed.headers()[reqwest::header::ETAG], tag);
    assert_eq!(changed.json::<Value>().await.unwrap(), json!([]));

    let scan = client.post(format!("{api}/shares/scan")).sent().await;
    // The startup scan may still be running.
    assert!(
        scan.status().is_success() || scan.status() == StatusCode::CONFLICT,
        "share scan returned {}",
        scan.status()
    );
    timeout(Duration::from_secs(30), async {
        loop {
            let shares: Value = client.get(format!("{api}/shares")).ok_json().await;
            let id = shares[0]["id"].as_str().unwrap();
            let response = client
                .get(format!("{api}/shares/{id}/contents"))
                .sent()
                .await;
            if response.status().is_success() {
                let body: Value = response.json().await.unwrap();
                if body.to_string().contains("sample.txt") {
                    break;
                }
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("share scan did not expose the local sample through browse");

    let asset = client
        .get(format!("{base}/client/assets/smoke.txt"))
        .sent()
        .await;
    assert_eq!(asset.status(), StatusCode::OK);
    assert_eq!(asset.text().await.unwrap(), "static asset");
    for root in ["/client", "/client/"] {
        let index = client.get(format!("{base}{root}")).sent().await;
        assert_eq!(index.status(), StatusCode::OK, "{root}");
        assert_eq!(index.text().await.unwrap(), "smoke index");
    }
    let deep_link = client
        .get(format!("{base}/client/library/local"))
        .sent()
        .await;
    assert_eq!(deep_link.status(), StatusCode::OK);
    assert_eq!(deep_link.text().await.unwrap(), "smoke index");

    let missing = client.get(format!("{api}/not-a-route")).sent().await;
    assert_eq!(error(missing, StatusCode::NOT_FOUND).await, "Not Found");

    // A page on another site cannot use the cookie to change state.
    let forged = client
        .post(format!("{api}/shares/scan"))
        .header("origin", "http://evil.example")
        .sent()
        .await;
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);
    let forged = client
        .post(format!("{api}/session"))
        .header("origin", "http://evil.example")
        .json(&json!({"username": "smoke", "password": PASSWORD}))
        .sent()
        .await;
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);
    let same_origin = client
        .post(format!("{api}/server/disconnect"))
        .header("origin", &base)
        .sent()
        .await;
    assert_eq!(same_origin.status(), StatusCode::NO_CONTENT);

    let logout = client.delete(format!("{api}/session")).sent().await;
    assert_eq!(logout.status(), StatusCode::NO_CONTENT);
    let cleared = logout.headers()["set-cookie"].to_str().unwrap();
    assert!(cleared.starts_with("slskr_session=;"), "{cleared}");
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    for path in ["/session", "/application"] {
        let response = client.get(format!("{api}{path}")).sent().await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }

    daemon.start_kill().unwrap();
    daemon.wait().await.unwrap();
}
