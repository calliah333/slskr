use std::assert_matches;
use std::io::Cursor;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc};

use super::*;
use crate::client::TransferInput;
use crate::net::test_support::{FakeServer, read_frame};
use crate::options::ClientOptions;
use crate::protocol::codec::MessageBuilder;
use crate::protocol::codes::ServerCode;
use crate::protocol::init::{InitIncoming, PierceFirewall};
use crate::resolvers::DefaultResolvers;

const PEER: &str = "remote";
const FILE: &str = "share\\fixture.bin";
const FIREWALL_TOKEN: u32 = 700;

async fn with_peer<F: Future<Output = ()>>(
    scenario: impl FnOnce(SoulseekClient, FakeServer, mpsc::UnboundedSender<()>) -> F,
) {
    let server = FakeServer::bind().await;
    let peer = FakeServer::bind().await;
    let port = server.addr().port();
    let peer_endpoint = peer.addr();
    let client = SoulseekClient::new(
        ClientOptions {
            enable_listener: false,
            enable_distributed_network: false,
            ..ClientOptions::default()
        },
        Arc::new(DefaultResolvers),
    );
    let complete = CancellationToken::new();
    let (reverse, mut reverse_requested) = mpsc::unbounded_channel();
    let central = async {
        let socket = server.accept_login(true).await;
        let (mut reader, mut writer) = socket.into_split();
        let (addresses, mut address_requested) = mpsc::unbounded_channel();
        let incoming = async {
            loop {
                // This future stays alive if another branch needs to send a notice.
                let Ok(length) = reader.read_u32_le().await else {
                    // The client disconnected; the scenario ends the server.
                    std::future::pending().await
                };
                let mut body = vec![0; length as usize];
                reader.read_exact(&mut body).await.unwrap();
                if body[..4] == (ServerCode::GetPeerAddress as u32).to_le_bytes() {
                    addresses.send(()).unwrap();
                }
            }
        };
        let outgoing = async {
            loop {
                let response = tokio::select! {
                    Some(()) = address_requested.recv() => MessageBuilder::new()
                        .code_u32(ServerCode::GetPeerAddress as u32)
                        .string(PEER)
                        .ip(Ipv4Addr::LOCALHOST)
                        .u32(u32::from(peer_endpoint.port()))
                        .build(),
                    Some(()) = reverse_requested.recv() => MessageBuilder::new()
                        .code_u32(ServerCode::ConnectToPeer as u32)
                        .string(PEER)
                        .string("F")
                        .ip(Ipv4Addr::LOCALHOST)
                        .u32(u32::from(peer_endpoint.port()))
                        .u32(FIREWALL_TOKEN)
                        .build(),
                };
                writer.write_all(&response).await.unwrap();
            }
        };
        tokio::select! {
            biased;
            _ = complete.cancelled() => {},
            _ = incoming => {},
            _ = outgoing => {},
        }
    };
    let caller = async {
        client
            .connect("127.0.0.1", port, "local", "password")
            .await
            .unwrap();
        scenario(client, peer, reverse).await;
        complete.cancel();
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(central, caller);
    })
    .await
    .unwrap();
}

async fn accept_init(peer: &FakeServer, kind: &str) -> TcpStream {
    let mut socket = peer.accept().await;
    let InitIncoming::PeerInit(init) = InitIncoming::decode(read_frame(&mut socket).await).unwrap()
    else {
        panic!("peer did not receive PeerInit");
    };
    assert_eq!(init.username, "local");
    assert_eq!(init.connection_type, kind);
    socket
}

async fn request(socket: &mut TcpStream) -> TransferRequest {
    let PeerIncoming::TransferRequest(request) =
        PeerIncoming::decode(read_frame(socket).await).unwrap()
    else {
        panic!("peer did not receive TransferRequest");
    };
    assert_eq!(request.filename, FILE);
    request
}

fn discard() -> OutputFactory {
    Box::new(|| {
        Box::pin(async {
            Ok(Box::new(Cursor::new(Vec::<u8>::new())) as Box<dyn crate::client::TransferOutput>)
        })
    })
}

#[tokio::test]
async fn queued_download_resumes_and_limits_output_to_the_reported_size() {
    with_peer(|client, peer, reverse| async move {
        let enqueued = Notify::new();
        let output = tempfile::NamedTempFile::new().unwrap();
        tokio::fs::write(output.path(), b"hello ").await.unwrap();
        let reports = Arc::new(Mutex::new(Vec::new()));
        let downloader = async {
            let options = TransferOptions {
                governor: Some(Arc::new(|_, attempted| Box::pin(async move { attempted.min(2) }))),
                reporter: Some(Arc::new({
                    let reports = reports.clone();
                    move |_, attempted, granted, actual| reports.lock().unwrap().push((attempted, granted, actual))
                })),
                ..TransferOptions::default()
            };
            let path = output.path().to_owned();
            let file: OutputFactory = Box::new(|| Box::pin(async move {
                Ok(Box::new(tokio::fs::OpenOptions::new().write(true).open(path).await?) as Box<dyn crate::client::TransferOutput>)
            }));
            let handle = client.enqueue_download(
                PEER, FILE, file, None, 6, Some(100), options, CancellationToken::new(),
            ).await.unwrap();
            enqueued.notify_one();
            let transfer = handle.wait().await.unwrap();
            assert_eq!(transfer.state, State::COMPLETED | State::SUCCEEDED);
            assert_eq!(transfer.remote_token, Some(42));
            assert_eq!(transfer.start_offset, 6);
            assert_eq!(transfer.bytes_transferred, 11);
            assert_eq!(tokio::fs::read(output.path()).await.unwrap(), b"hello world");
            let reports = reports.lock().unwrap();
            assert_eq!(reports.iter().map(|&(_, _, actual)| actual).sum::<usize>(), 5);
            assert!(reports.iter().all(|&(attempted, granted, actual)| actual <= granted && granted <= attempted.min(2)));
        };
        let remote = async {
            let mut message = accept_init(&peer, "P").await;
            let incoming = request(&mut message).await;
            assert_eq!(incoming.direction, Direction::Download);
            assert_eq!(incoming.token, 100);
            message.write_all(&TransferResponse::rejected(incoming.token, "Queued.").to_bytes()).await.unwrap();
            enqueued.notified().await;
            let offer = TransferRequest { direction: Direction::Upload, token: 42, filename: FILE.into(), file_size: 11 }.to_bytes();
            message.write_all(&offer).await.unwrap();
            message.write_all(&offer).await.unwrap();
            assert_matches!(
                PeerIncoming::decode(read_frame(&mut message).await).unwrap(),
                PeerIncoming::TransferResponse(response) if response == TransferResponse::allowed(42, Some(11))
            );
            reverse.send(()).unwrap();
            let mut file = peer.accept().await;
            assert_eq!(InitIncoming::decode(read_frame(&mut file).await).unwrap(), InitIncoming::PierceFirewall(PierceFirewall { token: FIREWALL_TOKEN }));
            // Deliberately pipeline some payload behind the raw token to exercise buffered handoff.
            let mut first = [0; 6];
            first[..4].copy_from_slice(&42_u32.to_le_bytes());
            first[4..].copy_from_slice(b"wo");
            file.write_all(&first).await.unwrap();
            assert_eq!(file.read_u64_le().await.unwrap(), 6);
            file.write_all(b"rldextra").await.unwrap();
        };
        tokio::join!(downloader, remote);
    }).await;
}

#[tokio::test]
async fn upload_enqueues_and_honors_a_full_width_resume_offset_without_seeking() {
    with_peer(|client, peer, _| async move {
        let offset = u64::from(u32::MAX) + 7;
        let uploader = async {
            let source = UploadInput {
                size: offset + 3,
                factory: Box::new(move |requested| {
                    Box::pin(async move {
                        assert_eq!(requested, offset);
                        Ok(Box::new(Cursor::new(b"newextra")) as Box<dyn TransferInput>)
                    })
                }),
            };
            let options = TransferOptions {
                seek_input_stream_automatically: false,
                ..TransferOptions::default()
            };
            let handle = client
                .enqueue_upload(
                    PEER,
                    FILE,
                    source,
                    Some(200),
                    options,
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            let transfer = handle.wait().await.unwrap();
            assert_eq!(transfer.state, State::COMPLETED | State::SUCCEEDED);
            assert_eq!(transfer.start_offset, offset);
            assert_eq!(transfer.bytes_transferred, offset + 3);
        };
        let remote = async {
            let mut message = accept_init(&peer, "P").await;
            let incoming = request(&mut message).await;
            assert_eq!(incoming.direction, Direction::Upload);
            assert_eq!(incoming.file_size, offset + 3);
            message
                .write_all(&TransferResponse::allowed(incoming.token, None).to_bytes())
                .await
                .unwrap();
            let mut file = accept_init(&peer, "F").await;
            assert_eq!(file.read_u32_le().await.unwrap(), 200);
            file.write_u64_le(offset).await.unwrap();
            let mut data = [0; 3];
            file.read_exact(&mut data).await.unwrap();
            assert_eq!(&data, b"new");
            assert!(
                timeout(Duration::from_millis(20), file.read_u8())
                    .await
                    .is_err()
            );
            file.shutdown().await.unwrap();
        };
        tokio::join!(uploader, remote);
    })
    .await;
}

#[tokio::test]
async fn upload_reports_when_the_peer_closes_before_sending_the_resume_offset() {
    with_peer(|client, peer, _| async move {
        let uploader = async {
            let input = UploadInput {
                size: 3,
                factory: Box::new(|_| Box::pin(async { panic!("peer never requested an offset") })),
            };
            let transfer = client
                .enqueue_upload(PEER, FILE, input, Some(200), TransferOptions::default(), CancellationToken::new())
                .await
                .unwrap();
            let error = transfer.wait().await.unwrap_err();
            assert_matches!(error, Error::Connection(message)
                if message.contains("upload resume offset") && message.contains("Remote connection closed"));
        };
        let remote = async {
            let mut message = accept_init(&peer, "P").await;
            let incoming = request(&mut message).await;
            message.write_all(&TransferResponse::allowed(incoming.token, None).to_bytes()).await.unwrap();
            let mut file = accept_init(&peer, "F").await;
            assert_eq!(file.read_u32_le().await.unwrap(), incoming.token);
            file.shutdown().await.unwrap();
        };
        tokio::join!(uploader, remote);
    }).await;
}

#[tokio::test]
async fn download_reports_eof_instead_of_succeeding_with_partial_data() {
    with_peer(|client, peer, _| async move {
        let downloader = async {
            let handle = client.enqueue_download(PEER, FILE, discard(), Some(3), 0, None, TransferOptions::default(), CancellationToken::new()).await.unwrap();
            assert_matches!(handle.wait().await, Err(Error::Connection(message)) if message.contains("after 2 of 3 bytes"));
        };
        let remote = async {
            let mut message = accept_init(&peer, "P").await;
            let incoming = request(&mut message).await;
            message.write_all(&TransferResponse::allowed(incoming.token, Some(3)).to_bytes()).await.unwrap();
            let mut file = accept_init(&peer, "F").await;
            assert_eq!(file.read_u32_le().await.unwrap(), incoming.token);
            assert_eq!(file.read_u64_le().await.unwrap(), 0);
            file.write_all(b"no").await.unwrap();
            file.shutdown().await.unwrap();
        };
        tokio::join!(downloader, remote);
    }).await;
}

#[tokio::test]
async fn upload_seeks_before_reporting_an_early_end_of_source() {
    with_peer(|client, peer, _| async move {
        let uploader = async {
            let source = UploadInput {
                size: 6,
                factory: Box::new(|offset| Box::pin(async move {
                    assert_eq!(offset, 3);
                    Ok(Box::new(Cursor::new(b"oldok")) as Box<dyn TransferInput>)
                })),
            };
            let handle = client.enqueue_upload(
                PEER, FILE, source, None, TransferOptions::default(), CancellationToken::new(),
            ).await.unwrap();
            assert_matches!(handle.wait().await, Err(Error::TransferStream(message)) if message.contains("after 5 of 6 bytes"));
        };
        let remote = async {
            let mut message = accept_init(&peer, "P").await;
            let incoming = request(&mut message).await;
            message.write_all(&TransferResponse::allowed(incoming.token, None).to_bytes()).await.unwrap();
            let mut file = accept_init(&peer, "F").await;
            assert_eq!(file.read_u32_le().await.unwrap(), incoming.token);
            file.write_u64_le(3).await.unwrap();
            let mut data = Vec::new();
            file.read_to_end(&mut data).await.unwrap();
            assert_eq!(data, b"ok");
        };
        tokio::join!(uploader, remote);
    }).await;
}

#[tokio::test]
async fn stalled_download_uses_the_transfer_socket_idle_timeout() {
    with_peer(|client, peer, _| async move {
        client
            .inner
            .options
            .write()
            .unwrap()
            .transfer_connection_options
            .inactivity_timeout = Some(Duration::from_millis(100));
        let timed_out = Notify::new();
        let downloader = async {
            let handle = client
                .enqueue_download(
                    PEER,
                    FILE,
                    discard(),
                    Some(3),
                    0,
                    None,
                    TransferOptions::default(),
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            assert_matches!(handle.wait().await, Err(Error::Timeout(_)));
            timed_out.notify_one();
        };
        let remote = async {
            let mut message = accept_init(&peer, "P").await;
            let incoming = request(&mut message).await;
            message
                .write_all(&TransferResponse::allowed(incoming.token, Some(3)).to_bytes())
                .await
                .unwrap();
            let mut file = accept_init(&peer, "F").await;
            assert_eq!(file.read_u32_le().await.unwrap(), incoming.token);
            assert_eq!(file.read_u64_le().await.unwrap(), 0);
            timed_out.notified().await;
            assert_eq!(file.read(&mut [0]).await.unwrap(), 0);
        };
        tokio::join!(downloader, remote);
    })
    .await;
}

#[tokio::test]
async fn an_offer_reusing_another_downloads_token_fails_the_waiting_one() {
    with_peer(|client, peer, _| async move {
        let download = async |file, token| {
            let (options, cancel) = (TransferOptions::default(), CancellationToken::new());
            client
                .enqueue_download(PEER, file, discard(), Some(3), 0, Some(token), options, cancel)
                .await
                .unwrap()
        };
        let offer = |file: &str| {
            let filename = file.into();
            TransferRequest { direction: Direction::Upload, token: 42, filename, file_size: 3 }.to_bytes()
        };
        let queue = async |message: &mut TcpStream| {
            let PeerIncoming::TransferRequest(incoming) =
                PeerIncoming::decode(read_frame(message).await).unwrap()
            else {
                panic!("peer did not receive TransferRequest");
            };
            let queued = TransferResponse::rejected(incoming.token, "Queued").to_bytes();
            message.write_all(&queued).await.unwrap();
        };
        let mut remote = None;
        let (_first, ()) = tokio::join!(download("first", 100), async {
            queue(remote.insert(accept_init(&peer, "P").await)).await;
        });
        let mut message = remote.unwrap();
        let (second, ()) = tokio::join!(download("second", 101), queue(&mut message));
        message.write_all(&offer("first")).await.unwrap();
        read_frame(&mut message).await;
        message.write_all(&offer("second")).await.unwrap();
        assert_matches!(second.wait().await, Err(Error::Connection(message)) if message.contains("token 42"));
        assert_matches!(
            PeerIncoming::decode(read_frame(&mut message).await).unwrap(),
            PeerIncoming::TransferResponse(response) if !response.is_allowed
        );
    })
    .await;
}

#[tokio::test]
async fn a_sent_upload_succeeds_although_the_server_connection_drops() {
    with_peer(|client, peer, _| async move {
        let source = UploadInput {
            size: 3,
            factory: Box::new(|_| {
                Box::pin(async { Ok(Box::new(Cursor::new(b"new")) as Box<dyn TransferInput>) })
            }),
        };
        let (options, cancel) = (TransferOptions::default(), CancellationToken::new());
        let handle = client
            .enqueue_upload(PEER, FILE, source, None, options, cancel)
            .await
            .unwrap();
        let mut message = accept_init(&peer, "P").await;
        let incoming = request(&mut message).await;
        let allowed = TransferResponse::allowed(incoming.token, None).to_bytes();
        message.write_all(&allowed).await.unwrap();
        let mut file = accept_init(&peer, "F").await;
        file.read_u32_le().await.unwrap();
        file.write_u64_le(0).await.unwrap();
        file.read_exact(&mut [0; 3]).await.unwrap();
        // The peer has it all, but keeps the connection open.
        tokio::time::sleep(Duration::from_millis(50)).await;
        client.disconnect("bye", None).await;
        drop(file);
        let transfer = handle.wait().await.unwrap();
        assert_eq!(transfer.state, State::COMPLETED | State::SUCCEEDED);
    })
    .await;
}

#[tokio::test]
async fn re_offer_for_an_active_download_is_not_rejected() {
    with_peer(|client, peer, reverse| async move {
        let enqueued = Notify::new();
        let downloader = async {
            let handle = client
                .enqueue_download(
                    PEER,
                    FILE,
                    discard(),
                    Some(3),
                    0,
                    Some(100),
                    TransferOptions::default(),
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            enqueued.notify_one();
            let transfer = handle.wait().await.unwrap();
            assert_eq!(transfer.state, State::COMPLETED | State::SUCCEEDED);
            assert_eq!(transfer.remote_token, Some(42));
        };
        let remote = async {
            let mut message = accept_init(&peer, "P").await;
            let incoming = request(&mut message).await;
            message
                .write_all(&TransferResponse::rejected(incoming.token, "Queued").to_bytes())
                .await
                .unwrap();
            enqueued.notified().await;
            let offer = |token| {
                TransferRequest {
                    direction: Direction::Upload,
                    token,
                    filename: FILE.into(),
                    file_size: 3,
                }
                .to_bytes()
            };
            message.write_all(&offer(42)).await.unwrap();
            assert_matches!(
                PeerIncoming::decode(read_frame(&mut message).await).unwrap(),
                PeerIncoming::TransferResponse(response) if response == TransferResponse::allowed(42, Some(3))
            );
            // A re-offer under a new token while the download is still wanted must not be
            // answered with "Cancelled" (upstream only rejects unknown downloads).
            message.write_all(&offer(43)).await.unwrap();
            reverse.send(()).unwrap();
            let mut file = peer.accept().await;
            assert_eq!(
                InitIncoming::decode(read_frame(&mut file).await).unwrap(),
                InitIncoming::PierceFirewall(PierceFirewall {
                    token: FIREWALL_TOKEN
                })
            );
            file.write_all(&42_u32.to_le_bytes()).await.unwrap();
            assert_eq!(file.read_u64_le().await.unwrap(), 0);
            file.write_all(b"abc").await.unwrap();
            assert!(
                timeout(Duration::from_millis(200), message.read(&mut [0; 1]))
                    .await
                    .is_err(),
                "no reply may be sent for the re-offer"
            );
        };
        tokio::join!(downloader, remote);
    })
    .await;
}

#[tokio::test]
async fn download_slot_is_held_from_before_the_request() {
    with_peer(|client, peer, _| async move {
        client
            .inner
            .options
            .write()
            .unwrap()
            .maximum_concurrent_downloads = 1;
        let first = client.enqueue_download(
            PEER,
            FILE,
            discard(),
            Some(3),
            0,
            Some(100),
            TransferOptions::default(),
            CancellationToken::new(),
        );
        let remote = async {
            let mut message = accept_init(&peer, "P").await;
            let incoming = request(&mut message).await;
            message
                .write_all(&TransferResponse::rejected(incoming.token, "Queued").to_bytes())
                .await
                .unwrap();
            message
        };
        let (first, mut message) = tokio::join!(first, remote);
        let _first = first.unwrap();
        // The remotely queued download holds the only slot, so the next one is not requested.
        let cancel = CancellationToken::new();
        let second = client.enqueue_download(
            PEER,
            "share\\other.bin",
            discard(),
            Some(3),
            0,
            Some(101),
            TransferOptions::default(),
            cancel.clone(),
        );
        let probe = async {
            assert!(
                timeout(Duration::from_millis(200), message.read(&mut [0; 1]))
                    .await
                    .is_err(),
                "the second download must wait for a slot before requesting"
            );
            cancel.cancel();
        };
        let (second, ()) = tokio::join!(second, probe);
        assert_matches!(second, Err(Error::Cancelled));
    })
    .await;
}

#[test]
fn registry_user_index_tracks_inserts_and_removals() {
    fn pending(username: &str, filename: &str) -> Pending {
        Pending {
            direction: Direction::Download,
            username: username.into(),
            filename: filename.into(),
            session: CancellationToken::new(),
            response: None,
            offer: None,
            failure: None,
            remote_token: None,
            incoming: None,
        }
    }
    let files = |registry: &Registry, username: &str| {
        let mut files: Vec<_> = registry
            .user(username)
            .map(|entry| entry.filename.clone())
            .collect();
        files.sort();
        files
    };

    let mut registry = Registry::default();
    registry.insert(1, pending("alice", "a1"));
    registry.insert(2, pending("bob", "b1"));
    registry.insert(3, pending("alice", "a2"));
    assert_eq!(files(&registry, "alice"), ["a1", "a2"]);
    assert_eq!(files(&registry, "bob"), ["b1"]);
    assert!(files(&registry, "Alice").is_empty());

    registry.remove(3);
    registry.find_map_user("bob", |entry| {
        entry.remote_token = Some(9);
        None::<()>
    });
    assert!(
        registry
            .user("bob")
            .all(|entry| entry.remote_token == Some(9))
    );

    registry.remove(1);
    registry.remove(1);
    assert!(files(&registry, "alice").is_empty());
    assert!(!registry.by_user.contains_key("alice"));
    registry.remove(2);
    registry.remove(3);
    assert!(registry.by_user.is_empty());
    assert!(registry.active.is_empty());
}
