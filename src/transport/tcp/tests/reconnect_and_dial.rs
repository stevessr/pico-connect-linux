use super::*;

#[cfg(target_os = "linux")]
#[tokio::test]
async fn lan_dial_only_falls_back_when_allowed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let missing = Some("pico-missing0");
    assert!(dial_tcp(addr, missing, false).await.is_err());
    let stream = dial_tcp(addr, missing, true).await.unwrap();
    assert_eq!(stream.peer_addr().unwrap(), addr);
}

#[tokio::test]
async fn transparent_prc1_reconnect_preserves_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let registry = TcpReconnectRegistry::new();

    // Spawn server accept loop using accept_tcp_with_reconnect
    let reg_srv = registry.clone();
    let (srv_sess_tx, mut srv_sess_rx) = mpsc::channel(4);
    let srv_task = tokio::spawn(async move {
        loop {
            let Ok((stream, peer)) = listener.accept().await else {
                break;
            };
            let r = reg_srv.clone();
            let stx = srv_sess_tx.clone();
            tokio::spawn(async move {
                if let Ok(Some(pair)) = accept_tcp_with_reconnect(stream, peer, r).await {
                    let _ = stx.send(pair).await;
                }
            });
        }
    });

    // Client connects with initial PRC1 token
    let token = 0x1122_3344_5566_7788u64;
    let mut c1 = TcpStream::connect(addr).await.unwrap();
    c1.write_all(&encode_reconnect_hello(token)).await.unwrap();
    let mut wire = BytesMut::new();
    encode_packet(0, b"msg-before-drop", &mut wire).unwrap();
    c1.write_all(&wire).await.unwrap();

    let (srv_sender, mut srv_rx) =
        tokio::time::timeout(Duration::from_secs(2), srv_sess_rx.recv())
            .await
            .unwrap()
            .unwrap();
    let mut resync_rx = srv_sender.subscribe_resync().unwrap();
    let p1 = tokio::time::timeout(Duration::from_secs(2), srv_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&p1.payload[..], b"msg-before-drop");

    // Simulate abrupt Wi-Fi drop on client socket #1
    let before_drop = srv_sender.audio_epoch();
    drop(c1);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Client reconnects on a brand-new TCP socket with the SAME PRC1 token
    let mut c2 = TcpStream::connect(addr).await.unwrap();
    c2.write_all(&encode_reconnect_hello(token)).await.unwrap();
    wire.clear();
    encode_packet(0, b"msg-after-reconnect", &mut wire).unwrap();
    c2.write_all(&wire).await.unwrap();

    // Same existing session receives post-reconnect packet & triggers keyframe resync!
    let p2 = tokio::time::timeout(Duration::from_secs(2), srv_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&p2.payload[..], b"msg-after-reconnect");
    assert!(*resync_rx.borrow_and_update() >= 1);

    // A capture started on the first socket must not reach the second one.
    assert!(!srv_sender.try_send_audio_at(before_drop, 7, Bytes::from_static(b"old")).unwrap());

    // Server reply also arrives on client socket #2
    srv_sender
        .send(0, Bytes::from_static(b"reply-on-c2"))
        .await
        .unwrap();
    let mut dec = PacketDecoder::new();
    let mut buf = [0u8; 256];
    let n = tokio::time::timeout(Duration::from_secs(2), c2.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    dec.push(&buf[..n]);
    let reply = dec.decode_next().unwrap().unwrap();
    assert_eq!(&reply.payload[..], b"reply-on-c2");

    // No second PeerSession was created
    assert!(srv_sess_rx.try_recv().is_err());

    drop(c2);
    drop(srv_rx);
    srv_task.abort();
}

#[tokio::test]
async fn rpc_first_dial_starts_with_connect_peer_service() {
    use crate::proto::ps_rpc::{ConnectPeerServiceReq, Request};
    use crate::session::{PeerSession, ServerConfig};
    use crate::vr::session::VrTrackingHub;
    use prost::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = connect_tcp_with_recovery(addr, false).await.unwrap();
    let (mut socket, _) = listener.accept().await.unwrap();
    let session = PeerSession::new(ServerConfig::default(), tx, VrTrackingHub::new())
        .with_rpc_first_dial(true);
    let task = tokio::spawn(session.run(rx, true));
    tokio::time::timeout(Duration::from_secs(3), async {
        assert_eq!(socket.read_u8().await.unwrap(), 0);
        let len = socket.read_u32().await.unwrap() as usize;
        assert!((2..=65536).contains(&len));
        let mut payload = vec![0; len];
        socket.read_exact(&mut payload).await.unwrap();
        assert_eq!(payload[0], 0x30);
        let rpc = Request::decode(&payload[1..]).unwrap();
        assert_eq!(rpc.cmd_id, 101);
        let req = ConnectPeerServiceReq::decode(&rpc.body[..]).unwrap();
        assert!(req.device_info.is_some() && req.service_info.is_some());
        assert!(!req.connection_id.is_empty());
    })
    .await
    .unwrap();
    task.abort();
}

#[tokio::test]
async fn client_connect_tcp_recovers_transparently_with_prc1() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Accept initial connection, verify PRC1 + first msg, then forcibly close it,
    // then accept the automatic reconnect socket with the SAME PRC1 token!
    let srv = tokio::spawn(async move {
        let (mut s1, _) = listener.accept().await.unwrap();
        let tok1 = peek_reconnect_hello(&mut s1)
            .await
            .unwrap()
            .expect("initial PRC1 token");
        let mut dec = PacketDecoder::new();
        let mut buf = [0u8; 256];
        let n = s1.read(&mut buf).await.unwrap();
        dec.push(&buf[..n]);
        let p1 = dec.decode_next().unwrap().unwrap();
        assert_eq!(&p1.payload[..], b"hello-1");
        // Drop socket #1 to trigger client-side 5s transparent recovery
        drop(s1);

        let (mut s2, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let tok2 = peek_reconnect_hello(&mut s2)
            .await
            .unwrap()
            .expect("reconnect PRC1 token");
        assert_eq!(tok1, tok2);

        let mut wire = BytesMut::new();
        encode_packet(0, b"welcome-back", &mut wire).unwrap();
        s2.write_all(&wire).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let (client_tx, mut client_rx) = connect_tcp_with_prc1(addr, true).await.unwrap();
    let mut resync_rx = client_tx.subscribe_resync().unwrap();
    client_tx
        .send(0, Bytes::from_static(b"hello-1"))
        .await
        .unwrap();

    let back = tokio::time::timeout(Duration::from_secs(3), client_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&back.payload[..], b"welcome-back");
    assert!(*resync_rx.borrow_and_update() >= 1);

    drop(client_rx);
    srv.await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_tcp_qos_and_tcp_info_work_on_loopback() {
    use std::os::unix::io::AsRawFd;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move { listener.accept().await.unwrap() });
    let client = TcpStream::connect(addr).await.unwrap();
    let (_server, _) = accept_task.await.unwrap();

    configure_tcp_stream(&client);
    let info =
        read_tcp_info(client.as_raw_fd()).expect("TCP_INFO should succeed on Linux socket");
    assert!(info.snd_cwnd > 0);
}
