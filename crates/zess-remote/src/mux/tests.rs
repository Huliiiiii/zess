use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::*;

fn connect() -> (TcpStream, TcpStream, Mux, Mux) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    for stream in [&client, &server] {
        stream.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
    }
    let client_mux = Mux::new(
        client.try_clone().unwrap(),
        client.try_clone().unwrap(),
        MuxRole::Client,
    )
    .unwrap();
    let server_mux = Mux::new(
        server.try_clone().unwrap(),
        server.try_clone().unwrap(),
        MuxRole::Server,
    )
    .unwrap();
    (client, server, client_mux, server_mux)
}

#[test]
fn a_stalled_channel_leaves_other_channels_usable() {
    let (client_socket, server_socket, client, server) = connect();
    let (_bulk_reader, mut bulk) = client.open().unwrap().split();
    let (mut stalled, _bulk_writer) = server.accept().unwrap().unwrap().split();
    let payload = vec![5; WINDOW];
    bulk.write_all(&payload).unwrap();
    bulk.flush().unwrap();

    let (finished, finish) = mpsc::channel();
    let worker = thread::spawn(move || finished.send(bulk.write(b"!")).unwrap());
    let (mut response, mut request) = client.open().unwrap().split();
    let (mut incoming, mut reply) = server.accept().unwrap().unwrap().split();
    request.write_all(b"list").unwrap();
    let mut received = [0; 4];
    incoming.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"list");
    reply.write_all(b"done").unwrap();
    drop(reply);
    response.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"done");
    assert_eq!(response.read(&mut received).unwrap(), 0);
    assert!(matches!(finish.try_recv(), Err(mpsc::TryRecvError::Empty)));

    let mut received = vec![0; WINDOW];
    stalled.read_exact(&mut received).unwrap();
    assert_eq!(received, payload);
    assert_eq!(
        finish
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap(),
        1
    );
    worker.join().unwrap();
    let mut received = [0];
    stalled.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"!");

    client_socket.shutdown(Shutdown::Both).unwrap();
    let _ = server_socket.shutdown(Shutdown::Both);
}

#[test]
fn a_peer_can_reply_after_reading_request_eof() {
    let (client_socket, server_socket, client, server) = connect();
    let (mut response, mut request) = server.open().unwrap().split();
    let (mut reader, mut writer) = client.accept().unwrap().unwrap().split();
    request.write_all(b"list").unwrap();
    drop(request);

    let mut received = Vec::new();
    reader.read_to_end(&mut received).unwrap();
    assert_eq!(&received, b"list");
    drop(reader);
    writer.write_all(b"reply").unwrap();
    drop(writer);

    received.clear();
    response.read_to_end(&mut received).unwrap();
    assert_eq!(&received, b"reply");

    client_socket.shutdown(Shutdown::Both).unwrap();
    let _ = server_socket.shutdown(Shutdown::Both);
}

#[test]
fn aborting_a_blocked_writer_keeps_the_incoming_half_open() {
    let (client_socket, server_socket, client, server) = connect();
    let (mut reader, mut writer) = client.open().unwrap().split();
    let (_peer_reader, mut peer_writer) = server.accept().unwrap().unwrap().split();
    writer.write_all(&vec![0; WINDOW]).unwrap();
    writer.flush().unwrap();

    let abort = writer.abort_handle();
    let (started, start) = mpsc::channel();
    let (finished, finish) = mpsc::channel();
    let worker = thread::spawn(move || {
        started.send(()).unwrap();
        finished.send(writer.write(b"!")).unwrap();
    });
    start.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(
        finish.recv_timeout(Duration::from_millis(20)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    abort();
    let error = finish
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    worker.join().unwrap();

    peer_writer.write_all(b"reply").unwrap();
    let mut received = [0; 5];
    reader.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"reply");

    client_socket.shutdown(Shutdown::Both).unwrap();
    let _ = server_socket.shutdown(Shutdown::Both);
}

struct PausedFrameWriter {
    flushing: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

impl Write for PausedFrameWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushing
            .send(())
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        self.resume.recv().map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(())
    }
}

#[test]
fn flush_after_peer_stop_waits_for_an_in_flight_frame_unless_queued_bytes_were_discarded() {
    let timeout = Duration::from_secs(2);
    for queued in [false, true] {
        let mux = Mux {
            shared: Arc::new(Shared {
                state: Mutex::new(State::new(MuxRole::Client)),
                changed: Condvar::new(),
            }),
        };
        let (_reader, mut writer) = mux.open().unwrap().split();
        let id = writer.0.id;
        let (flushing, frame) = mpsc::channel();
        let (resume, released) = mpsc::channel();
        let shared = mux.shared.clone();
        let worker = thread::spawn(move || {
            shared.write_frames(PausedFrameWriter {
                flushing,
                resume: released,
            })
        });
        frame.recv_timeout(timeout).unwrap();
        resume.send(()).unwrap();

        writer.write_all(b"in flight").unwrap();
        frame.recv_timeout(timeout).unwrap();
        if queued {
            writer.write_all(b"still queued").unwrap();
        }

        let mut stop = Vec::new();
        Frame::Stop.write(id, &mut stop).unwrap();
        mux.shared.read_frames(stop.as_slice()).unwrap();

        let (started, start) = mpsc::channel();
        let (finished, finish) = mpsc::channel();
        let flush = thread::spawn(move || {
            started.send(()).unwrap();
            finished.send(writer.flush()).unwrap();
            writer
        });
        start.recv_timeout(timeout).unwrap();
        if queued {
            let error = finish.recv_timeout(timeout).unwrap().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        } else {
            assert!(matches!(
                finish.recv_timeout(Duration::from_millis(20)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
        }

        resume.send(()).unwrap();
        if !queued {
            finish.recv_timeout(timeout).unwrap().unwrap();
        }
        let writer = flush.join().unwrap();
        mux.shared.end(Ok(()));
        worker.join().unwrap().unwrap();
        drop(writer);
    }
}

#[test]
fn connection_eof_wakes_and_closes_each_channel() {
    let (client_socket, server_socket, client, server) = connect();
    let mut waiting = Vec::new();
    let mut peers = Vec::new();
    for _ in 0..2 {
        let (mut reader, writer) = client.open().unwrap().split();
        let (peer_reader, mut peer_writer) = server.accept().unwrap().unwrap().split();
        peer_writer.write_all(b"pending").unwrap();

        let (started, start) = mpsc::channel();
        let (finished, finish) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut received = [0; 7];
            reader.read_exact(&mut received).unwrap();
            assert_eq!(&received, b"pending");
            started.send(()).unwrap();
            finished.send(reader.read(&mut [0])).unwrap();
        });
        start.recv_timeout(Duration::from_secs(2)).unwrap();
        waiting.push((writer, finish, worker));
        peers.push((peer_reader, peer_writer));
    }
    server_socket.shutdown(Shutdown::Write).unwrap();

    for (mut writer, finish, worker) in waiting {
        assert_eq!(
            finish
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap(),
            0
        );
        assert_eq!(
            writer.write(b"new").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        worker.join().unwrap();
    }
    assert!(client.accept().unwrap().is_none());
    let _ = client_socket.shutdown(Shutdown::Both);
    let _ = server_socket.shutdown(Shutdown::Both);
    drop(peers);
}

#[test]
fn closing_a_channel_frees_a_slot_for_the_next_open() {
    let (client_socket, server_socket, client, server) = connect();
    let mut channels = Vec::new();
    let mut peers = Vec::new();
    for _ in 0..MAX_CHANNELS_PER_ROLE {
        channels.push(client.open().unwrap());
        peers.push(server.accept().unwrap().unwrap());
    }
    assert_eq!(
        client.open().err().unwrap().kind(),
        io::ErrorKind::WouldBlock
    );

    drop(channels.pop());
    drop(peers.pop());
    let deadline = Instant::now() + Duration::from_secs(2);
    let (_reader, mut next) = loop {
        match client.open() {
            Ok(next) => break next.split(),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::yield_now();
            }
            Err(error) => panic!("could not open a channel after closing another: {error}"),
        }
    };
    next.write_all(b"next").unwrap();
    let mut received = [0; 4];
    server
        .accept()
        .unwrap()
        .unwrap()
        .split()
        .0
        .read_exact(&mut received)
        .unwrap();
    assert_eq!(&received, b"next");

    client_socket.shutdown(Shutdown::Both).unwrap();
    let _ = server_socket.shutdown(Shutdown::Both);
}
