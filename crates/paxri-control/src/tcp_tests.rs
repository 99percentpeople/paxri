use super::*;
use std::fmt;
use tokio::{io::duplex, sync::mpsc};

struct MemoryConnector(mpsc::UnboundedSender<ControlStream>);
struct MemoryAcceptor(mpsc::UnboundedReceiver<ControlStream>);

impl fmt::Display for MemoryConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("in-memory gateway")
    }
}

#[async_trait::async_trait]
impl StreamConnector for MemoryConnector {
    async fn open_stream(&self) -> Result<ControlStream> {
        let (client, server) = duplex(1024);
        self.0
            .send(Box::new(server))
            .map_err(|_| anyhow::anyhow!("listener closed"))?;
        Ok(Box::new(client))
    }
}

#[async_trait::async_trait]
impl StreamAcceptor for MemoryAcceptor {
    async fn accept_stream(&mut self) -> Result<Option<ControlStream>> {
        Ok(self.0.recv().await)
    }
}

#[tokio::test]
async fn connect_negotiates_delivery_and_preserves_legacy_trailers() -> Result<()> {
    // The same in-memory transport exercises either legacy endpoint policy.
    for negotiated in [false, true] {
        for legacy_ack in [false, true] {
            let (send, recv) = mpsc::unbounded_channel();
            let mut listener = MemoryAcceptor(recv);
            let mut endpoint = Endpoint::new(MemoryConnector(send));
            if legacy_ack {
                endpoint = endpoint.with_legacy_delivery_ack();
            }
            for requested in [false, true] {
                let accepted = negotiated || legacy_ack || !requested;
                let has_trailer = if negotiated { requested } else { legacy_ack };
                let serve = async {
                    let mut stream = listener.accept_stream().await?.unwrap();
                    assert!(matches!(receive(&mut stream).await?,
                        Command::Connect { delivery_ack: Some(value), .. } if value == requested));
                    if negotiated {
                        assert_eq!(
                            accept_tcp(&mut stream, Some(requested), legacy_ack).await?,
                            has_trailer
                        );
                    } else {
                        respond(&mut stream, Ok(())).await?;
                    }
                    if accepted {
                        let mut uploaded = Vec::new();
                        bridge(&mut stream, b"pong".as_slice(), &mut uploaded).await?;
                        assert_eq!(uploaded, b"ping");
                        if has_trailer {
                            // A final error must reach the user, even after both FINs.
                            respond::<()>(&mut stream, Err(anyhow::anyhow!("delivery failed")))
                                .await?;
                        }
                    } else {
                        assert_eq!(
                            stream.read(&mut [0]).await?,
                            0,
                            "client sent unconfirmed data"
                        );
                    }
                    Ok::<_, anyhow::Error>(())
                };
                let mut downloaded = Vec::new();
                let client = connect_tcp(
                    &endpoint,
                    "peer".into(),
                    "target".into(),
                    requested,
                    b"ping".as_slice(),
                    &mut downloaded,
                );
                let (client, server) = tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::join!(client, serve)
                })
                .await?;
                server?;
                if !accepted {
                    assert!(
                        client
                            .unwrap_err()
                            .to_string()
                            .contains("does not support TCP delivery confirmation")
                    );
                    assert!(downloaded.is_empty());
                } else {
                    assert_eq!(downloaded, b"pong");
                    if has_trailer {
                        assert_eq!(client.unwrap_err().to_string(), "delivery failed");
                    } else {
                        client?;
                    }
                }
            }
            drop(endpoint);
            assert!(listener.accept_stream().await?.is_none());
        }
    }
    Ok(())
}

#[tokio::test]
async fn legacy_connect_receives_a_unit_opening_reply() -> Result<()> {
    let request: Request = serde_json::from_value(serde_json::json!({
        "version": 1, "command": "connect", "peer": "host", "target": "22"
    }))?;
    let Command::Connect { delivery_ack, .. } = request.command else {
        panic!("expected connect")
    };
    assert_eq!(delivery_ack, None);
    for legacy_ack in [false, true] {
        let (mut client, mut server) = duplex(1024);
        assert_eq!(
            accept_tcp(&mut server, delivery_ack, legacy_ack).await?,
            legacy_ack
        );
        read_ack(&mut client).await?;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn unconfirmed_update_retries_only_busy_replies_and_never_forces_shutdown() -> Result<()> {
    for (busy, final_reply) in [(2, None), (0, Some("externally managed")), (10, Some(UPDATE_BUSY))] {
        let (send, mut recv) = mpsc::unbounded_channel();
        let endpoint = Endpoint::new(MemoryConnector(send));
        let serve = async {
            for i in 0..=busy {
                let mut stream = recv.recv().await.unwrap();
                assert!(matches!(receive(&mut stream).await?, Command::ShutdownForUpdate));
                let error = if i < busy { Some(UPDATE_BUSY) } else { final_reply };
                respond(&mut stream, error.map_or(Ok(()), |e| Err(anyhow::Error::msg(e)))).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (result, served) = tokio::join!(shutdown_for_update(&endpoint, UpdateMode::IfIdle), serve);
        served?;
        match final_reply {
            Some(UPDATE_BUSY) => assert_eq!(result?, UpdateShutdown::Busy),
            Some(error) => assert_eq!(result.unwrap_err().to_string(), error),
            None => assert_eq!(result?, UpdateShutdown::Stopped),
        }
        assert!(recv.try_recv().is_err());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn confirmed_update_requests_shutdown_once_and_requires_acknowledgement() -> Result<()> {
    for accepted in [true, false] {
        let (send, mut recv) = mpsc::unbounded_channel();
        let endpoint = Endpoint::new(MemoryConnector(send));
        let serve = async {
            let mut stream = recv.recv().await.unwrap();
            assert!(matches!(receive(&mut stream).await?, Command::Shutdown));
            if accepted {
                respond(&mut stream, Ok(())).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (result, served) = tokio::join!(shutdown_for_update(&endpoint, UpdateMode::Confirmed), serve);
        served?;
        if accepted {
            assert_eq!(result?, UpdateShutdown::Stopped);
        } else {
            assert!(result.is_err());
        }
        assert!(recv.try_recv().is_err());
    }
    Ok(())
}
