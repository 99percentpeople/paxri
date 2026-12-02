//! One framed stream and one connected target socket per UDP source address.
use anyhow::Result;
use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UdpSocket, lookup_host},
    sync::{Notify, Semaphore, mpsc},
    task::JoinSet,
    time::timeout,
};

const IDLE: Duration = Duration::from_secs(60);
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const QUEUE: usize = 8;
// Enough room to receive a complete IPv4 or IPv6 UDP payload.
const BUFFER: usize = u16::MAX as usize;

pub async fn connect(target: &str) -> io::Result<UdpSocket> {
    timeout(super::TARGET_CONNECT, async {
        let mut last = io::Error::new(io::ErrorKind::AddrNotAvailable, "No UDP target address");
        for addr in lookup_host(target).await? {
            let ip = match addr {
                SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            };
            let attempt = async {
                let socket = UdpSocket::bind((ip, 0)).await?;
                socket.connect(addr).await?;
                Ok(socket)
            }
            .await;
            match attempt {
                Ok(socket) => return Ok(socket),
                Err(err) => last = err,
            }
        }
        Err(last)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "UDP target lookup timed out"))?
}

type Reply = (SocketAddr, Vec<u8>);

enum PacketSource<'a> {
    Socket(&'a UdpSocket),
    Client(mpsc::Receiver<Vec<u8>>),
}

enum PacketSink<'a> {
    Socket(&'a UdpSocket),
    Client(SocketAddr, mpsc::Sender<Reply>),
}

async fn transfer(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    mut source: PacketSource<'_>,
    sink: PacketSink<'_>,
) -> io::Result<()> {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let activity = Notify::new();
    // Each direction owns its partial frames until the association ends. Zero is a valid length.
    let upload = async {
        let mut buf = vec![0; 2 + BUFFER];
        loop {
            let n = match &mut source {
                PacketSource::Socket(socket) => socket.recv(&mut buf[2..]).await?,
                PacketSource::Client(packets) => {
                    let Some(packet) = packets.recv().await else {
                        return Ok(());
                    };
                    buf[2..2 + packet.len()].copy_from_slice(&packet);
                    packet.len()
                }
            };
            buf[..2].copy_from_slice(&(n as u16).to_be_bytes());
            writer.write_all(&buf[..2 + n]).await?;
            writer.flush().await?;
            activity.notify_one();
        }
    };
    let download = async {
        let mut buf = vec![0; BUFFER];
        let mut header = [0; 2];
        loop {
            if reader.read(&mut header[..1]).await? == 0 {
                return Ok(());
            }
            reader.read_exact(&mut header[1..]).await?;
            let n = u16::from_be_bytes(header) as usize;
            reader.read_exact(&mut buf[..n]).await?;
            match &sink {
                PacketSink::Socket(socket) => {
                    socket.send(&buf[..n]).await?;
                }
                PacketSink::Client(addr, replies) => {
                    replies
                        .send((*addr, buf[..n].to_vec()))
                        .await
                        .map_err(|_| io::ErrorKind::BrokenPipe)?;
                }
            }
            activity.notify_one();
        }
    };
    let idle = async {
        while timeout(IDLE, activity.notified()).await.is_ok() {}
        Ok(())
    };
    tokio::select! { result = upload => result, result = download => result, result = idle => result }
}

pub async fn serve_target(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    socket: UdpSocket,
) -> io::Result<()> {
    transfer(
        stream,
        PacketSource::Socket(&socket),
        PacketSink::Socket(&socket),
    )
    .await
}

/// Only the dispatch loop owns the bound socket, so stopping it immediately releases its port.
pub async fn listen<S, F>(
    socket: &UdpSocket,
    slots: Arc<Semaphore>,
    open: impl Fn() -> F,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Future<Output = Result<S>> + Send + 'static,
{
    let (replies, mut responses) = mpsc::channel::<Reply>(QUEUE);
    let mut clients = HashMap::<SocketAddr, mpsc::Sender<Vec<u8>>>::new();
    let mut flows = JoinSet::new();
    let mut buf = vec![0; BUFFER];
    loop {
        tokio::select! {
            done = flows.join_next(), if !flows.is_empty() => {
                match done {
                    Some(Ok(source)) if clients.get(&source).is_some_and(|tx| tx.is_closed()) => {
                        clients.remove(&source);
                    }
                    Some(Err(_)) => clients.retain(|_, tx| !tx.is_closed()),
                    _ => {}
                }
            }
            Some((source, packet)) = responses.recv() => {
                // A delivery error for one source must not stop the shared listener.
                let _ = socket.send_to(&packet, source).await;
            }
            received = socket.recv_from(&mut buf) => {
                let (len, source) = match received {
                    Ok(packet) => packet,
                    // Windows can report an ICMP error for a previous reply on this shared socket.
                    Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused | io::ErrorKind::Interrupted) => continue,
                    Err(e) => return Err(e),
                };
                if let Some(tx) = clients.get(&source) {
                    match tx.try_reserve() {
                        Ok(permit) => {
                            permit.send(buf[..len].to_vec());
                            continue;
                        }
                        // A slow source cannot block other clients.
                        Err(mpsc::error::TrySendError::Full(_)) => continue,
                        // Reopen even if the previous task has not been reaped yet.
                        Err(mpsc::error::TrySendError::Closed(_)) => {}
                    }
                }
                let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
                let (tx, packets) = mpsc::channel(QUEUE);
                tx.try_send(buf[..len].to_vec()).expect("new UDP queue has space");
                clients.insert(source, tx);
                let replies = replies.clone();
                let opening = open();
                flows.spawn(async move {
                    let _slot = slot;
                    if let Ok(Ok(stream)) = timeout(OPEN_TIMEOUT, opening).await {
                        let _ = transfer(stream, PacketSource::Client(packets), PacketSink::Client(source, replies)).await;
                    }
                    source
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn traffic_in_either_direction_keeps_an_association_until_idle() {
        let addr = SocketAddr::from(([127, 0, 0, 1], 1234));
        let (stream, mut peer) = tokio::io::duplex(64);
        let (client, packets) = mpsc::channel(1);
        let (replies, mut received) = mpsc::channel(1);
        let flow = tokio::spawn(transfer(
            stream,
            PacketSource::Client(packets),
            PacketSink::Client(addr, replies),
        ));

        // Leave a reply half-framed while a datagram travels in the other direction.
        peer.write_all(&[0]).await.unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(40)).await;
        client.send(vec![42]).await.unwrap();
        let mut frame = [0; 3];
        peer.read_exact(&mut frame).await.unwrap();
        assert_eq!(frame, [0, 1, 42]);
        tokio::time::advance(Duration::from_secs(40)).await;
        peer.write_all(&[1, 27]).await.unwrap();
        assert_eq!(received.recv().await, Some((addr, vec![27])));

        tokio::time::advance(IDLE - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(!flow.is_finished());
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert!(flow.is_finished());
        flow.await.unwrap().unwrap();
        assert!(client.is_closed());
    }
}
