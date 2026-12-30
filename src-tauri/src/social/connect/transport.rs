use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{fs, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::{
    client::TlsStream,
    rustls::{
        pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName},
        ClientConfig, RootCertStore,
    },
    TlsConnector,
};
use uuid::Uuid;

const ALPN: &[u8] = b"foxy-fabric/1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    host: String,
    port: u16,
}

pub(super) struct Device {
    endpoint: Endpoint,
    tls: TlsConnector,
    pub fingerprint: String,
}

impl Device {
    pub fn load(folder: &Path) -> Result<Self> {
        let dir = folder.join("connect");
        let endpoint: Endpoint = serde_json::from_slice(
            &fs::read(dir.join("relay.json"))
                .context("Foxy Connect: missing connect/relay.json")?,
        )?;
        let cert = fs::read(dir.join("client.der"))?;
        let fingerprint = Sha256::digest(&cert)
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":");
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(fs::read(dir.join("ca.der"))?))?;
        let key = PrivatePkcs8KeyDer::from(fs::read(dir.join("key.der"))?);
        let mut config =
            ClientConfig::builder_with_protocol_versions(&[&tokio_rustls::rustls::version::TLS13])
                .with_root_certificates(roots)
                .with_client_auth_cert(vec![cert.into()], key.into())?;
        config.alpn_protocols = vec![ALPN.to_vec()];
        Ok(Self {
            endpoint,
            tls: TlsConnector::from(std::sync::Arc::new(config)),
            fingerprint,
        })
    }

    pub async fn open(self, room: Uuid, invitation: Uuid) -> Result<Tunnel> {
        let Endpoint { host, port } = self.endpoint;
        let mut relay = timeout(Duration::from_secs(10), async {
            let socket = TcpStream::connect((host.as_str(), port)).await?;
            socket.set_nodelay(true)?;
            let stream = self
                .tls
                .connect(ServerName::try_from(host)?, socket)
                .await?;
            ensure!(
                stream.get_ref().1.alpn_protocol() == Some(ALPN),
                "Unsupported Foxy relay"
            );
            Ok::<_, anyhow::Error>(stream)
        })
        .await??;
        relay
            .write_all(&[room.as_bytes().as_slice(), invitation.as_bytes()].concat())
            .await?;
        // Neither player launches until the relay has claimed the invitation for both.
        ensure!(
            timeout(Duration::from_secs(120), relay.read_u8()).await?? == 1,
            "Invitation rejected"
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        Ok(Tunnel { listener, relay })
    }
}

pub(crate) struct Tunnel {
    listener: TcpListener,
    relay: TlsStream<TcpStream>,
}

impl Tunnel {
    pub fn address(&self) -> Result<String> {
        Ok(self.listener.local_addr()?.to_string())
    }

    pub async fn forward(mut self, pid: u32) -> Result<()> {
        let mut game = tokio::select! {
            result=timeout(Duration::from_secs(120),accept_game(&self.listener,pid))=>result??,
            _=self.relay.read_u8()=>bail!("Foxy Connect: session closed before login"),
        };
        drop(self.listener);
        game.set_nodelay(true)?;
        tokio::io::copy_bidirectional(&mut game, &mut self.relay).await?;
        Ok(())
    }
}

pub(super) async fn accept_game(listener: &TcpListener, pid: u32) -> Result<TcpStream> {
    loop {
        let (socket, peer) = listener.accept().await?;
        if peer.ip().is_loopback() && owns_socket(pid, peer.port(), listener.local_addr()?.port())?
        {
            return Ok::<_, anyhow::Error>(socket);
        }
    }
}

// An unrelated local process must not consume the authenticated Quick Play connection.
#[cfg(windows)]
pub(super) fn owns_socket(pid: u32, source: u16, target: u16) -> Result<bool> {
    use std::mem::size_of;
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetTcpTable2, MIB_TCPROW2};
    let mut size = 0;
    for _ in 0..3 {
        let mut buf = vec![0u32; (size as usize).div_ceil(4)];
        let ptr = if buf.is_empty() {
            std::ptr::null_mut()
        } else {
            buf.as_mut_ptr().cast()
        };
        // SAFETY: DWORD-aligned storage spans at least size bytes. The first call queries size.
        let status = unsafe { GetTcpTable2(ptr, &mut size, 0) };
        if status == 122 && size <= 16 * 1024 * 1024 {
            continue;
        }
        ensure!(
            status == 0 && !buf.is_empty(),
            "Cannot verify Minecraft socket owner"
        );
        let len = buf[0] as usize;
        ensure!(
            len <= (buf.len() - 1) * 4 / size_of::<MIB_TCPROW2>(),
            "Invalid TCP table"
        );
        // SAFETY: MIB_TCPTABLE2 has one DWORD followed by len DWORD-aligned rows.
        let rows =
            unsafe { std::slice::from_raw_parts(buf[1..].as_ptr().cast::<MIB_TCPROW2>(), len) };
        let local = u32::from_ne_bytes([127, 0, 0, 1]);
        return Ok(rows.iter().any(|r| {
            r.dwOwningPid == pid
                && r.dwLocalAddr == local
                && r.dwRemoteAddr == local
                && r.dwLocalPort == u32::from(source.to_be())
                && r.dwRemotePort == u32::from(target.to_be())
        }));
    }
    bail!("Cannot verify Minecraft socket owner")
}

#[cfg(not(windows))]
pub(super) fn owns_socket(_: u32, _: u16, _: u16) -> Result<bool> {
    bail!("Foxy Connect requires Windows socket ownership verification")
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn quick_play_requires_the_owner_of_the_client_socket() -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let target = listener.local_addr()?;
        let client = TcpStream::connect(target).await?;
        let (_connection, peer) = listener.accept().await?;
        assert_eq!(client.local_addr()?, peer);
        let pid = std::process::id();
        assert!(owns_socket(pid, peer.port(), target.port())?);
        assert!(!owns_socket(
            pid.wrapping_add(1),
            peer.port(),
            target.port()
        )?);
        Ok(())
    }
}
