//! Regression tests for specific bugs, mostly using a hand-crafted peer

use tcpstate::{options::FIN_WAIT_2_TIMEOUT, *};

#[macro_use]
mod common;
use common::sim_net::{Incoming, Packet, RemoteAddr};
use common::socket_manual::{ListenCtx, ManualHandler, ManualInstant, SocketCtx};
use common::*;

const PEER_ISS: u32 = 1000;
/// Receive window size used by the library
const WINDOW: u16 = 4096;

fn take_seg(handler: &ManualHandler) -> SegmentMeta {
    match handler.try_take() {
        Some(Incoming::Packet(pkt)) => pkt.seg,
        other => panic!("Expected a packet, got {:?}", other),
    }
}

fn drain(handler: &ManualHandler) -> Vec<SegmentMeta> {
    let mut result = Vec::new();
    while let Some(inc) = handler.try_take() {
        match inc {
            Incoming::Packet(pkt) => result.push(pkt.seg),
            other => panic!("Unexpected {:?}", other),
        }
    }
    result
}

fn seg(seqn: u32, ackn: SeqN, flags: SegmentFlags, data: &[u8]) -> SegmentMeta {
    SegmentMeta {
        seqn: SeqN::new(seqn),
        ackn,
        window: 4096,
        flags,
        data: data.to_vec(),
    }
}

/// A client socket connected to a hand-crafted peer.
/// Returns (client, client handler, deliver-to-client, client's next seqn)
fn connected_client() -> (SocketCtx, ManualHandler, impl FnMut(SegmentMeta), SeqN) {
    connected_client_with(WINDOW, core::time::Duration::ZERO)
}

/// Like [`connected_client`], with the peer advertising `window` in its SYN-ACK,
/// which arrives `rtt` after the SYN was sent
fn connected_client_with(
    window: u16,
    rtt: core::time::Duration,
) -> (SocketCtx, ManualHandler, impl FnMut(SegmentMeta), SeqN) {
    init();

    let server_addr = RemoteAddr::new();
    let handler = ManualHandler::new();
    let local = handler.local;
    let (client, mut on_packet) = SocketCtx::new(handler.clone());

    {
        let mut s = client.socket.lock().unwrap();
        expect_continue!(s.call_connect(server_addr));
    }
    let syn = take_seg(&handler);
    let client_next = syn.seqn.wrapping_add(1);

    let mut deliver = move |seg: SegmentMeta| {
        on_packet(Packet {
            src: server_addr,
            dst: local,
            seg,
        })
    };

    ManualInstant::advance(rtt);
    deliver(SegmentMeta {
        window,
        ..seg(
            PEER_ISS,
            client_next,
            SegmentFlags::SYN | SegmentFlags::ACK,
            &[],
        )
    });
    client.consume_event().expect("Connect");
    let ack = take_seg(&handler);
    assert_eq!(ack.ackn, SeqN::new(PEER_ISS + 1));

    (client, handler, deliver, client_next)
}

/// Advance time enough for any pending retransmit timer to expire, and process timers
fn tick(socket: &SocketCtx) {
    ManualInstant::advance(core::time::Duration::from_secs(120));
    socket.on_time_tick(ManualInstant::now());
}

/// Read everything currently available, plus EOF if `expect_eof`
fn read_all(socket: &SocketCtx, expect_eof: bool) -> Vec<u8> {
    let mut result = Vec::new();
    let mut buffer = [0u8; 64];
    loop {
        match socket.call_recv(&mut buffer) {
            Ok(0) => {
                assert!(expect_eof, "Unexpected EOF");
                return result;
            }
            Ok(n) => result.extend_from_slice(&buffer[..n]),
            Err(Error::RetryAfter(_)) => {
                assert!(!expect_eof, "Expected EOF");
                return result;
            }
            Err(e) => panic!("recv failed: {:?}", e),
        }
    }
}

/// A recv waiting for data must be woken when data arrives,
/// even if the segment doesn't ACK anything new.
#[test]
fn recv_wakes_on_data_without_new_ack() {
    let (client, _handler, mut deliver, client_next) = connected_client();

    expect_retry!(client.call_recv(&mut [0u8; 16]));

    deliver(seg(PEER_ISS + 1, client_next, SegmentFlags::ACK, b"hello"));

    client.consume_event().expect("recv wakeup");
    let mut buffer = [0u8; 16];
    assert_eq!(client.call_recv(&mut buffer), Ok(5));
    assert_eq!(&buffer[..5], b"hello");
}

/// recv returns what is available, and a buffer larger than the window works
#[test]
fn recv_returns_available_data() {
    let (client, _handler, mut deliver, client_next) = connected_client();

    deliver(seg(PEER_ISS + 1, client_next, SegmentFlags::ACK, b"abc"));

    let mut buffer = [0u8; 10_000];
    assert_eq!(client.call_recv(&mut buffer), Ok(3));
    assert_eq!(&buffer[..3], b"abc");
}

#[test]
fn empty_send_and_recv() {
    let (client, _handler, mut deliver, client_next) = connected_client();

    // Both used to panic
    assert_eq!(client.call_send(Vec::new()), Ok(()));
    deliver(seg(PEER_ISS + 1, client_next, SegmentFlags::ACK, b"x"));
    assert_eq!(client.call_recv(&mut []), Ok(0));
    assert_eq!(client.recv_available(), 1);
}

/// A segment carrying both data and FIN used to panic
#[test]
fn data_and_fin_in_one_segment() {
    let (client, handler, mut deliver, client_next) = connected_client();

    deliver(seg(
        PEER_ISS + 1,
        client_next,
        SegmentFlags::ACK | SegmentFlags::FIN,
        b"bye",
    ));

    let ack = drain(&handler).pop().expect("ACK");
    assert_eq!(ack.ackn, SeqN::new(PEER_ISS + 1 + 3 + 1));
    assert_eq!(read_all(&client, true), b"bye");
}

#[test]
fn out_of_order_segments_are_buffered() {
    let (client, handler, mut deliver, client_next) = connected_client();
    let s = PEER_ISS + 1;

    deliver(seg(
        s + 6,
        client_next,
        SegmentFlags::ACK | SegmentFlags::FIN,
        b"ghi",
    ));
    deliver(seg(s + 3, client_next, SegmentFlags::ACK, b"def"));

    // Nothing deliverable yet, and every ACK still asks for the first byte
    assert_eq!(client.recv_available(), 0);
    for ack in drain(&handler) {
        assert_eq!(ack.ackn, SeqN::new(s));
    }

    // Fill the gap
    deliver(seg(s, client_next, SegmentFlags::ACK, b"abc"));

    let ack = drain(&handler).pop().expect("ACK");
    assert_eq!(ack.ackn, SeqN::new(s + 9 + 1), "data and FIN acknowledged");
    assert_eq!(read_all(&client, true), b"abcdefghi");
}

/// Retransmission covering partially received data delivers only the new part
#[test]
fn overlapping_retransmission_is_trimmed() {
    let (client, _handler, mut deliver, client_next) = connected_client();
    let s = PEER_ISS + 1;

    deliver(seg(s, client_next, SegmentFlags::ACK, b"abcd"));
    deliver(seg(s, client_next, SegmentFlags::ACK, b"abcdefgh"));
    // Exact duplicate is ignored
    deliver(seg(s + 4, client_next, SegmentFlags::ACK, b"efgh"));

    assert_eq!(read_all(&client, false), b"abcdefgh");
}

#[test]
fn rst_in_time_wait_closes() {
    let (client, handler, mut deliver, client_next) = connected_client();
    let s = PEER_ISS + 1;

    // Active close: our FIN is ACK'd, then the peer sends its FIN
    client.call_close().expect("close");
    let fin = take_seg(&handler);
    assert!(fin.flags.contains(SegmentFlags::FIN));
    let after_fin = client_next.wrapping_add(1);

    deliver(seg(s, after_fin, SegmentFlags::ACK, &[]));
    deliver(seg(
        s,
        after_fin,
        SegmentFlags::ACK | SegmentFlags::FIN,
        &[],
    ));
    assert_eq!(client.state(), ConnectionState::TimeWait);

    // Used to hit unreachable!()
    deliver(seg(s + 1, SeqN::ZERO, SegmentFlags::RST, &[]));
    assert_eq!(client.state(), ConnectionState::Closed);
}

#[test]
fn send_after_shutdown_is_an_error() {
    let (client, _handler, _deliver, _client_next) = connected_client();

    client.call_shutdown().expect("shutdown");
    assert_eq!(
        client.call_send(b"late".to_vec()),
        Err(Error::ConnectionClosing)
    );
}

#[test]
fn syn_sent_rst_requires_ack() {
    init();
    let server_addr = RemoteAddr::new();
    let handler = ManualHandler::new();
    let local = handler.local;
    let (client, mut on_packet) = SocketCtx::new(handler.clone());
    {
        let mut s = client.socket.lock().unwrap();
        expect_continue!(s.call_connect(server_addr));
    }
    let syn = take_seg(&handler);
    let mut deliver = |seg| {
        on_packet(Packet {
            src: server_addr,
            dst: local,
            seg,
        })
    };

    // RST without ACK is ignored in SynSent
    deliver(seg(0, SeqN::ZERO, SegmentFlags::RST, &[]));
    assert_eq!(client.state(), ConnectionState::SynSent);

    // RST with an acceptable ACK refuses the connection
    deliver(seg(
        0,
        syn.seqn.wrapping_add(1),
        SegmentFlags::RST | SegmentFlags::ACK,
        &[],
    ));
    assert_eq!(client.consume_event(), Err(Error::ConnectionReset));
    assert_eq!(client.state(), ConnectionState::Reset);
}

#[test]
fn retransmit_gives_up_after_one_minute() {
    init();
    let handler = ManualHandler::new();
    let (client, _) = SocketCtx::new(handler.clone());
    {
        let mut s = client.socket.lock().unwrap();
        expect_continue!(s.call_connect(RemoteAddr::new()));
    }
    assert!(take_seg(&handler).flags.contains(SegmentFlags::SYN));

    // Timeouts 1, 2, 4, 8, 16 and finally 29 seconds, totaling 60s
    for _ in 0..5 {
        tick(&client);
        let resent = take_seg(&handler);
        assert!(resent.flags.contains(SegmentFlags::SYN), "SYN resent");
        assert_eq!(client.state(), ConnectionState::SynSent);
    }

    tick(&client);
    assert!(
        drain(&handler).is_empty(),
        "No RST for a connection never established"
    );
    assert_eq!(client.consume_event(), Err(Error::TimedOut));
    assert_eq!(client.state(), ConnectionState::Reset);
}

#[test]
fn established_connection_gives_up_with_rst() {
    let (client, handler, _deliver, _client_next) = connected_client();

    client.call_send(b"data".to_vec()).expect("send");
    assert_eq!(take_seg(&handler).data, b"data");

    for _ in 0..5 {
        tick(&client);
        assert_eq!(take_seg(&handler).data, b"data");
    }

    expect_retry!(client.call_recv(&mut [0u8; 4]));
    tick(&client);
    assert_eq!(client.consume_event(), Err(Error::TimedOut));
    assert!(take_seg(&handler).flags.contains(SegmentFlags::RST));
    assert_eq!(client.state(), ConnectionState::Reset);
    assert_eq!(client.call_send(b"x".to_vec()), Err(Error::ConnectionReset));
}

/// Fill the receiver's window, lose its window update, and recover with a zero window probe
#[test]
fn zero_window_recovers() {
    init();
    let (server, client, mut communicate) = scenario::manual::open_pair();

    for _ in 0..(WINDOW as usize / 512) {
        client.call_send(vec![b'a'; 512]).expect("send");
        communicate();
    }
    // Window is now full, this stays in the client's buffer
    client.call_send(vec![b'b'; 100]).expect("send");
    communicate();
    assert_eq!(server.recv_available(), WINDOW as usize);

    // A buffer larger than the window returns everything available
    let mut buffer = vec![0u8; 8192];
    assert_eq!(server.call_recv(&mut buffer), Ok(WINDOW as usize));

    // Lose the window update
    let lost = drain(&server.socket.lock().unwrap().user_data().clone());
    assert_eq!(lost.len(), 1);
    assert_eq!(lost[0].window, WINDOW);
    communicate();
    assert_eq!(server.recv_available(), 0);

    // Persist timer probes the window, and the data follows
    tick(&client);
    communicate();
    assert_eq!(server.call_recv(&mut buffer), Ok(100));
    assert!(buffer[..100].iter().all(|b| *b == b'b'));
}

/// Congestion window grew by received data and overflowed u16 after ~60kB
#[test]
fn long_bidirectional_transfer() {
    init();
    let (server, client, mut communicate) = scenario::manual::open_pair();
    // Server holds small writes, so they are sent together with the ACK
    // for the client's data, as in a request/response protocol
    server.socket.lock().unwrap().options_mut().nagle_delay =
        core::time::Duration::from_millis(200);
    let mut buffer = [0u8; 500];

    for round in 0..200u32 {
        let payload = vec![(round % 251) as u8; 500];
        server.call_send(payload.clone()).expect("server send");
        client.call_send(payload.clone()).expect("client send");
        communicate();

        assert_eq!(server.call_recv(&mut buffer), Ok(500));
        assert_eq!(&buffer[..], &payload[..]);
        assert_eq!(client.call_recv(&mut buffer), Ok(500));
        assert_eq!(&buffer[..], &payload[..]);
        communicate();
    }
}

#[test]
fn response_to_closed_follows_rfc() {
    // ACK set: <SEQ=SEG.ACK><CTL=RST>
    let rst = response_to_closed(seg(5, SeqN::new(77), SegmentFlags::ACK, b"abc")).unwrap();
    assert_eq!(rst.flags, SegmentFlags::RST);
    assert_eq!(rst.seqn, SeqN::new(77));

    // No ACK: <SEQ=0><ACK=SEG.SEQ+SEG.LEN><CTL=RST,ACK>, SYN counts in SEG.LEN
    let rst = response_to_closed(seg(5, SeqN::ZERO, SegmentFlags::SYN, &[])).unwrap();
    assert_eq!(rst.flags, SegmentFlags::RST | SegmentFlags::ACK);
    assert_eq!(rst.seqn, SeqN::ZERO);
    assert_eq!(rst.ackn, SeqN::new(6));

    assert!(response_to_closed(seg(5, SeqN::ZERO, SegmentFlags::RST, &[])).is_none());
}

#[test]
fn listen_backlog_full_refuses_with_valid_rst() {
    init();
    let handler = ManualHandler::new();
    let mut listen = ListenSocket::call_listen(1, handler.clone());

    listen.on_segment(
        RemoteAddr::new(),
        seg(100, SeqN::ZERO, SegmentFlags::SYN, &[]),
    );
    assert!(drain(&handler).is_empty());

    listen.on_segment(
        RemoteAddr::new(),
        seg(200, SeqN::ZERO, SegmentFlags::SYN, &[]),
    );
    let rst = take_seg(&handler);
    assert_eq!(rst.flags, SegmentFlags::RST | SegmentFlags::ACK);
    assert_eq!(
        rst.ackn,
        SeqN::new(201),
        "acceptable to the peer in SynSent"
    );
}

#[test]
fn listen_ignores_retransmitted_syn() {
    init();
    let handler = ManualHandler::new();
    let mut listen = ListenSocket::call_listen(5, handler.clone());
    let addr = RemoteAddr::new();

    listen.on_segment(addr, seg(100, SeqN::ZERO, SegmentFlags::SYN, &[]));
    listen.on_segment(addr, seg(100, SeqN::ZERO, SegmentFlags::SYN, &[]));

    listen
        .call_accept(|l| l.user_data().clone())
        .expect("first accept");
    expect_retry!(listen.call_accept(|l| l.user_data().clone()));
}

#[test]
fn syn_received_rejects_unacceptable_ack() {
    init();
    let handler = ManualHandler::new();
    let (listen, mut on_packet) = ListenCtx::new(5, handler.clone());
    let client_addr = RemoteAddr::new();

    on_packet(Packet {
        src: client_addr,
        dst: handler.local,
        seg: seg(100, SeqN::ZERO, SegmentFlags::SYN, &[]),
    });
    let (_, server) = listen.accept().expect("accept");
    let synack = take_seg(&handler);
    assert_eq!(server.state(), ConnectionState::SynReceived);

    // ACK that doesn't acknowledge our SYN
    server
        .socket
        .lock()
        .unwrap()
        .on_segment(client_addr, seg(101, synack.seqn, SegmentFlags::ACK, &[]));
    let rst = take_seg(&handler);
    assert_eq!(rst.flags, SegmentFlags::RST);
    assert_eq!(rst.seqn, synack.seqn);
    assert_eq!(server.state(), ConnectionState::SynReceived);
}

#[test]
fn listen_keeps_socket_options() {
    let mut socket = Socket::new(ManualHandler::new());
    socket.options_mut().nagle_delay = core::time::Duration::from_millis(123);
    socket.call_listen(1).expect("listen");
    assert_eq!(
        socket.options().nagle_delay,
        core::time::Duration::from_millis(123)
    );
}

#[test]
fn seqn_lt_is_strict() {
    let a = SeqN::new(10);
    assert!(!a.lt(a));
    assert!(a.lte(a));
    assert!(a.lt(SeqN::new(11)));
    assert!(SeqN::new(u32::MAX).lt(SeqN::new(0)));
}

/// The handshake RTT sample sets the retransmission timeout:
/// RTO = SRTT + 4 * RTTVAR = 3s + 4 * 1.5s = 9s
#[test]
fn rtt_sample_sets_rto() {
    use core::time::Duration;
    let (client, handler, _deliver, _client_next) =
        connected_client_with(WINDOW, Duration::from_secs(3));

    client.call_send(b"data".to_vec()).expect("send");
    assert_eq!(take_seg(&handler).data, b"data");

    ManualInstant::advance(Duration::from_millis(8_999));
    client.on_time_tick(ManualInstant::now());
    assert!(drain(&handler).is_empty(), "RTO is not over yet");

    ManualInstant::advance(Duration::from_millis(1));
    client.on_time_tick(ManualInstant::now());
    assert_eq!(take_seg(&handler).data, b"data", "retransmitted at 9s");
}

/// Three duplicate ACKs retransmit the missing segment without waiting for the timer
#[test]
fn fast_retransmit() {
    let (client, handler, mut deliver, client_next) = connected_client();

    client.call_send(vec![b'x'; 4 * 512]).expect("send");
    let sent = drain(&handler);
    assert_eq!(sent.len(), 4);
    assert_eq!(sent[0].seqn, client_next);

    // First segment was lost, the peer ACKs each of the later ones with a duplicate
    let dup_ack = seg(PEER_ISS + 1, client_next, SegmentFlags::ACK, &[]);
    deliver(dup_ack.clone());
    deliver(dup_ack.clone());
    assert!(drain(&handler).iter().all(|s| s.data.is_empty()));

    deliver(dup_ack);
    let resent: Vec<_> = drain(&handler)
        .into_iter()
        .filter(|s| !s.data.is_empty())
        .collect();
    assert_eq!(resent.len(), 1, "exactly the missing segment is resent");
    assert_eq!(resent[0].seqn, client_next);
}

/// Sends queued during the handshake each complete when their own data is ACK'd
#[test]
fn handshake_queued_sends_complete_in_order() {
    init();
    let handler = ManualHandler::new();
    let (listen, mut on_packet) = ListenCtx::new(5, handler.clone());
    let client_addr = RemoteAddr::new();

    on_packet(Packet {
        src: client_addr,
        dst: handler.local,
        seg: seg(100, SeqN::ZERO, SegmentFlags::SYN, &[]),
    });
    let (_, server) = listen.accept().expect("accept");
    let synack = take_seg(&handler);
    let data_start = synack.seqn.wrapping_add(1);

    let first = expect_continue!(server.call_send(vec![1, 2, 3, 4]));
    let second = expect_continue!(server.call_send(vec![5, 6, 7, 8]));

    let deliver = |ackn: SeqN| {
        server
            .socket
            .lock()
            .unwrap()
            .on_segment(client_addr, seg(101, ackn, SegmentFlags::ACK, &[]))
    };

    // Handshake completes, and the buffered data is sent
    deliver(data_start);
    let data: Vec<u8> = drain(&handler).into_iter().flat_map(|s| s.data).collect();
    assert_eq!(data, [1, 2, 3, 4, 5, 6, 7, 8]);
    assert!(server.take_triggered().is_empty());

    deliver(data_start.wrapping_add(4));
    assert_eq!(server.take_triggered(), [(first, Ok(()))]);

    deliver(data_start.wrapping_add(8));
    assert_eq!(server.take_triggered(), [(second, Ok(()))]);
}

/// The peer shrinking its window below the data in flight must not
/// make the sender think it has a huge window
#[test]
fn window_shrink_does_not_overflow() {
    let (client, handler, mut deliver, client_next) =
        connected_client_with(1024, core::time::Duration::ZERO);

    client.call_send(vec![b'x'; 2000]).expect("send");
    let sent: usize = drain(&handler).iter().map(|s| s.data.len()).sum();
    assert_eq!(sent, 1024, "limited by the window");

    // Shrink the window to 512 bytes, while 1024 are in flight
    deliver(SegmentMeta {
        window: 512,
        ..seg(PEER_ISS + 1, client_next, SegmentFlags::ACK, &[])
    });
    for s in drain(&handler) {
        assert!(s.data.is_empty(), "sent data past the window: {:?}", s);
    }

    // Everything in flight is ACK'd, and the 512 byte window allows one more segment
    deliver(SegmentMeta {
        window: 512,
        ..seg(
            PEER_ISS + 1,
            client_next.wrapping_add(1024),
            SegmentFlags::ACK,
            &[],
        )
    });
    let sent: usize = drain(&handler).iter().map(|s| s.data.len()).sum();
    assert_eq!(sent, 512);
}

// POSIX close semantics

/// The peer closed first; we close without reading the end of stream
#[test]
fn close_without_reading_eof() {
    let (client, handler, mut deliver, client_next) = connected_client();

    deliver(seg(
        PEER_ISS + 1,
        client_next,
        SegmentFlags::ACK | SegmentFlags::FIN,
        &[],
    ));
    drain(&handler);

    client.call_close().expect("close");
    let fin = take_seg(&handler);
    assert!(fin.flags.contains(SegmentFlags::FIN));

    deliver(seg(
        PEER_ISS + 2,
        client_next.wrapping_add(1),
        SegmentFlags::ACK,
        &[],
    ));
    assert_eq!(client.state(), ConnectionState::Closed);
}

#[test]
fn close_with_unread_data_resets() {
    let (client, handler, mut deliver, client_next) = connected_client();

    deliver(seg(PEER_ISS + 1, client_next, SegmentFlags::ACK, b"unread"));
    drain(&handler);

    client.call_close().expect("close");
    let rst = take_seg(&handler);
    assert_eq!(rst.flags, SegmentFlags::RST);
    assert_eq!(client.state(), ConnectionState::Closed);
}

#[test]
fn data_after_close_resets() {
    let (client, handler, mut deliver, client_next) = connected_client();

    client.call_close().expect("close");
    assert!(take_seg(&handler).flags.contains(SegmentFlags::FIN));

    deliver(seg(
        PEER_ISS + 1,
        client_next.wrapping_add(1),
        SegmentFlags::ACK,
        b"late",
    ));
    let rst = drain(&handler).pop().expect("RST");
    assert_eq!(rst.flags, SegmentFlags::RST);
    assert_eq!(client.state(), ConnectionState::Closed);
}

#[test]
fn fin_wait_2_times_out() {
    let (client, handler, mut deliver, client_next) = connected_client();

    client.call_close().expect("close");
    drain(&handler);
    deliver(seg(
        PEER_ISS + 1,
        client_next.wrapping_add(1),
        SegmentFlags::ACK,
        &[],
    ));
    assert!(matches!(
        client.state(),
        ConnectionState::Established { .. }
    ));

    ManualInstant::advance(FIN_WAIT_2_TIMEOUT - core::time::Duration::from_millis(1));
    client.on_time_tick(ManualInstant::now());
    assert!(matches!(
        client.state(),
        ConnectionState::Established { .. }
    ));

    ManualInstant::advance(core::time::Duration::from_millis(1));
    client.on_time_tick(ManualInstant::now());
    assert_eq!(client.state(), ConnectionState::Closed);
}

/// close doesn't wait for queued data, and FIN follows the data once the window allows
#[test]
fn close_with_queued_data() {
    let (client, handler, mut deliver, client_next) =
        connected_client_with(512, core::time::Duration::ZERO);

    client.call_send(vec![b'x'; 1000]).expect("send");
    client.call_close().expect("close");
    let sent = drain(&handler);
    assert_eq!(sent.iter().map(|s| s.data.len()).sum::<usize>(), 512);
    assert!(sent.iter().all(|s| !s.flags.contains(SegmentFlags::FIN)));
    assert_eq!(client.call_send(vec![b'y']), Err(Error::ConnectionClosing));

    deliver(SegmentMeta {
        window: 512,
        ..seg(
            PEER_ISS + 1,
            client_next.wrapping_add(512),
            SegmentFlags::ACK,
            &[],
        )
    });
    let last = drain(&handler).pop().expect("rest of data");
    assert_eq!(last.data.len(), 488);
    assert!(last.flags.contains(SegmentFlags::FIN), "FIN after the data");
}

#[test]
fn closed_listen_socket_is_closed() {
    let mut socket = Socket::new(ManualHandler::new());
    socket.call_listen(1).expect("listen");
    assert_eq!(socket.state(), ConnectionState::Listen);
    socket.call_close().expect("close");
    assert_eq!(socket.state(), ConnectionState::Closed);
}
