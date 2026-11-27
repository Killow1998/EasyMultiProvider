use std::{
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    time::Duration,
};
use tokio::{net::UdpSocket as AsyncSocket, runtime::Runtime, task::AbortHandle, time::timeout};

pub struct AnnouncementSocket(UdpSocket);

impl AnnouncementSocket {
    pub fn bind(port: u16) -> io::Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))?;
        socket.set_nonblocking(true)?;
        Ok(Self(socket))
    }

    pub fn announce(
        self,
        runtime: &Runtime,
        networks: Vec<(Ipv4Addr, Ipv4Addr)>,
        probe: &'static [u8],
        response: Vec<u8>,
        active: Duration,
    ) -> io::Result<AbortHandle> {
        let socket = {
            let _runtime = runtime.enter();
            AsyncSocket::from_std(self.0)?
        };
        Ok(runtime
            .spawn(async move {
                let _ = timeout(active, async {
                    let mut buffer = [0; 128];
                    while let Ok((size, peer)) = socket.recv_from(&mut buffer).await {
                        if &buffer[..size] == probe && local_peer(peer, &networks) {
                            let _ = socket.send_to(&response, peer).await;
                        }
                    }
                })
                .await;
            })
            .abort_handle())
    }
}

pub async fn broadcast<T>(
    port: u16,
    probe: &[u8],
    networks: &[(Ipv4Addr, Ipv4Addr)],
    window: Duration,
    mut decode: impl FnMut(&[u8]) -> Option<T>,
) -> io::Result<Vec<T>> {
    let socket = AsyncSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    socket.set_broadcast(true)?;
    for (ip, mask) in networks {
        let broadcast = Ipv4Addr::from(u32::from(*ip) | !u32::from(*mask));
        let _ = socket.send_to(probe, (broadcast, port)).await;
    }
    let mut buffer = [0; 1024];
    let mut found = Vec::new();
    let _ = timeout(window, async {
        while let Ok((size, peer)) = socket.recv_from(&mut buffer).await {
            if peer.port() != port || !local_peer(peer, networks) {
                continue;
            }
            if let Some(value) = decode(&buffer[..size]) {
                found.push(value);
            }
        }
    })
    .await;
    Ok(found)
}

fn local_peer(peer: SocketAddr, networks: &[(Ipv4Addr, Ipv4Addr)]) -> bool {
    let SocketAddr::V4(peer) = peer else {
        return false;
    };
    networks.iter().any(|(ip, mask)| {
        let mask = u32::from(*mask);
        u32::from(*peer.ip()) & mask == u32::from(*ip) & mask
    })
}
