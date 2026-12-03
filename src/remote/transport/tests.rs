use super::*;

#[test]
fn close_if_idle_obeys_channel_reservations_and_transport_identity() -> Result<()> {
    let transport = Transport {
        lifecycle: Mutex::new(Lifecycle::Accepting { channels: 0 }),
        mux: Mutex::new(None),
        instance: std::process::id(),
    };
    let options = crate::remote_options(SshTarget::new("unused".into()))?;
    let program = std::env::current_exe()?;
    let fixture = tempfile::tempdir()?;
    let endpoint = SocketPath::private(fixture.path().join("transport"));
    let listener = NativeLocalIpc.bind(&endpoint)?;

    thread::scope(|scope| -> Result<()> {
        let exchange = |request: Request| -> Result<BufReader<Stream>> {
            scope.spawn(|| -> Result<()> {
                let local = listener.accept_timeout(CONNECT_TIMEOUT)?;
                serve_stream(local, &transport, "profile", &options, &program)
            });
            let mut local = NativeLocalIpc.connect(&endpoint)?;
            local.set_read_timeout(Some(CONNECT_TIMEOUT))?;
            framing::write(&mut local, &request)?;
            Ok(BufReader::new(local))
        };
        let close = || Request::CloseIfIdle {
            instance: transport.instance,
        };

        let lease = ChannelLease::reserve(&transport.lifecycle, true).unwrap();
        assert!(matches!(
            read_control(&mut exchange(close())?)?,
            Some(CloseReply::Busy)
        ));
        drop(lease);

        assert!(matches!(
            read_control(&mut exchange(Request::CloseIfIdle {
                instance: transport.instance + 1,
            })?)?,
            Some(CloseReply::DifferentInstance)
        ));
        let mut passive = exchange(Request::OpenExisting {
            profile: "profile".into(),
        })?;
        assert!(matches!(
            read_control(&mut passive)?,
            Some(OpenReply::Reserved)
        ));
        assert!(matches!(
            read_control(&mut passive)?,
            Some(OpenReply::Failed { .. })
        ));

        let _passive = ChannelLease::reserve(&transport.lifecycle, false).unwrap();
        assert!(matches!(
            read_control(&mut exchange(close())?)?,
            Some(CloseReply::Closing)
        ));
        assert!(matches!(
            read_control(&mut exchange(Request::Open(OpenStream {
                profile: "profile".into(),
                askpass: PathBuf::new(),
            }))?)?,
            Some(OpenReply::Draining)
        ));
        Ok(())
    })
}
