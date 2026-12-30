//! A fresh endpoint per accepted invitation. The caller never supplies a dial target.
use super::{rpc, transport, Invitation, Social};
use crate::{
    game::server_host::{self, PlayerServer},
    Preferences,
};
use anyhow::{bail, ensure, Context, Result};
use iroh::{
    endpoint::{presets, Connection, RecvStream, SendStream},
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl,
};
use serde::Deserialize;
use serde_json::json;
use std::{future::IntoFuture, time::Duration};
use tauri::{AppHandle, Emitter};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};
use uuid::Uuid;

const ALPN: &[u8] = b"foxy-minecraft/1";
const STARTUP: Duration = Duration::from_secs(360);

pub(crate) enum Channel {
    Dedicated(transport::Tunnel),
    Peer(Box<Session>),
}

pub(crate) struct Session {
    _endpoint: Endpoint,
    connection: Connection,
    side: Side,
    send: SendStream,
    recv: RecvStream,
}
enum Side {
    Host(PlayerServer, String),
    Guest(TcpListener),
}

#[derive(Deserialize)]
struct Route {
    node: EndpointId,
    relay: RelayUrl,
    nickname: String,
    loader: String,
    id: Uuid,
    host: bool,
}

async fn endpoint(host: bool) -> Result<Endpoint> {
    let mut builder = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Default);
    if host {
        builder = builder.alpns(vec![ALPN.to_vec()]);
    }
    let ep = builder.bind().await?;
    timeout(Duration::from_secs(35), ep.online())
        .await
        .context("Foxy Connect: relay unavailable")?;
    Ok(ep)
}

async fn exchange(inv: Invitation, s: &Social, p: &Preferences, ep: &Endpoint) -> Result<Route> {
    let addr = ep.addr();
    let relay = addr.relay_urls().next().context("Missing home relay")?;
    let request = json!({"room_ref":inv.room,"invitation_ref":inv.id,"profile_ref":inv.profile,
        "node_id":ep.id().to_string(),"via":relay.to_string(),"player_name":p.nickname,"game_loader":p.loader});
    loop {
        let response = rpc(s, "foxy_peer_route", request.clone())
            .await
            .map_err(anyhow::Error::msg)?;
        let value: serde_json::Value = serde_json::from_slice(&response)?;
        if value != json!({}) {
            let r: Route = serde_json::from_value(value)?;
            ensure!(
                r.node != ep.id()
                    && Some(r.host) == inv.hosting
                    && RelayMode::Default.relay_map().contains(&r.relay),
                "Invalid peer route"
            );
            ensure!(
                !r.nickname.eq_ignore_ascii_case(&p.nickname),
                "Choose different player names"
            );
            ensure!(
                r.loader == p.loader,
                "Select the same Minecraft loader as your friend"
            );
            return Ok(r);
        }
        sleep(Duration::from_secs(3)).await;
    }
}

async fn accept(ep: &Endpoint, expected: EndpointId) -> Result<Connection> {
    loop {
        let incoming = ep.accept().await.context("Endpoint closed")?;
        if let Ok(Ok(conn)) = timeout(Duration::from_secs(6), incoming.into_future()).await {
            if conn.remote_id() == expected {
                return Ok(conn);
            }
            conn.close(1u32.into(), b"uninvited");
        }
    }
}

pub(super) async fn open(
    inv: Invitation,
    app: &AppHandle,
    s: &Social,
    p: &Preferences,
    host: bool,
    owner: Uuid,
) -> Result<Session> {
    let ep = endpoint(host).await?;
    let peer = exchange(inv, s, p, &ep).await?;
    let (connection, side, send, recv) = if host {
        let conn = accept(&ep, peer.node).await?;
        let (mut tx, mut rx) = conn.accept_bi().await?;
        let mut nonce = [0; 16];
        rx.read_exact(&mut nonce).await?;
        ensure!(nonce == *inv.id.as_bytes(), "Invalid invitation");
        app.emit("game:log", "Foxy Connect · Starting the world on this PC")?;
        let server = tokio::select! {
            server = server_host::start_private(app, p, owner, peer.id, peer.nickname.clone()) => server?,
            _ = conn.closed() => bail!("Guest disconnected during startup"),
        };
        tx.write_all(&[1]).await?;
        (conn, Side::Host(server, peer.nickname), tx, rx)
    } else {
        let addr = EndpointAddr::new(peer.node).with_relay_url(peer.relay);
        let conn = ep.connect(addr, ALPN).await?;
        let (mut tx, mut rx) = conn.open_bi().await?;
        tx.write_all(inv.id.as_bytes()).await?;
        let mut ready = [0];
        rx.read_exact(&mut ready).await?;
        ensure!(ready == [1], "Host not ready");
        (
            conn,
            Side::Guest(TcpListener::bind(("127.0.0.1", 0)).await?),
            tx,
            rx,
        )
    };
    Ok(Session {
        _endpoint: ep,
        connection,
        side,
        send,
        recv,
    })
}

impl Channel {
    pub(crate) fn address(&self) -> Result<String> {
        match self {
            Self::Dedicated(t) => t.address(),
            Self::Peer(s) => match &s.side {
                Side::Host(server, _) => Ok(format!("127.0.0.1:{}", server.port)),
                Side::Guest(listener) => Ok(listener.local_addr()?.to_string()),
            },
        }
    }
    pub(crate) async fn forward(self, pid: u32) -> Result<()> {
        match self {
            Self::Dedicated(t) => t.forward(pid).await,
            Self::Peer(s) => s.forward(pid).await,
        }
    }
}

impl Session {
    async fn forward(mut self, pid: u32) -> Result<()> {
        let mut socket = match &self.side {
            Side::Guest(listener) => tokio::select! {
                result=timeout(STARTUP,transport::accept_game(listener,pid))=>result??,
                _=self.connection.closed()=>bail!("Host disconnected"),
            },
            Side::Host(server, name) => {
                let login = timeout(STARTUP, login_packets(&mut self.recv, name)).await??;
                let mut socket = TcpStream::connect(("127.0.0.1", server.port)).await?;
                ensure!(
                    transport::owns_socket(server.pid, server.port, socket.local_addr()?.port())?,
                    "Wrong server process"
                );
                socket.write_all(&login).await?;
                socket
            }
        };
        socket.set_nodelay(true)?;
        let (mut read, mut write) = socket.split();
        tokio::select! {
            result = tokio::io::copy(&mut read, &mut self.send) => {
                result?;
                self.send.finish()?;
            }
            result = tokio::io::copy(&mut self.recv, &mut write) => {
                result?;
                write.shutdown().await?;
            }
        }
        Ok(())
    }
}

// Only a 1.21.1 login for the invited friend's exact name can reach the offline
// server. Check both initial frames before connecting, never trust a guest-supplied host.
async fn frame(input: &mut (impl AsyncRead + Unpin), bytes: &mut Vec<u8>) -> Result<usize> {
    let mut size = 0usize;
    for shift in [0, 7] {
        let b = input.read_u8().await?;
        bytes.push(b);
        size |= ((b & 127) as usize) << shift;
        if b < 128 {
            ensure!(
                (1..=1024).contains(&size),
                "Invalid Minecraft packet length"
            );
            let at = bytes.len();
            bytes.resize(at + size, 0);
            input.read_exact(&mut bytes[at..]).await?;
            return Ok(at);
        }
    }
    bail!("Invalid Minecraft length")
}

async fn login_packets(input: &mut (impl AsyncRead + Unpin), name: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let start = frame(input, &mut bytes).await?;
    let h = &bytes[start..];
    // Packet 0, protocol 767, one-byte host length, two-byte port and login intention 2.
    ensure!(
        h.len() >= 8
            && h.starts_with(&[0, 0xff, 5])
            && h[3] < 128
            && h.len() == 7 + h[3] as usize
            && h.last() == Some(&2),
        "Expected Minecraft 1.21.1 login"
    );
    let address = &h[4..h.len() - 3];
    ensure!(
        address.split(|c| *c == 0).next() == Some(b"127.0.0.1".as_slice()),
        "Invalid Quick Play address"
    );
    let start = frame(input, &mut bytes).await?;
    let login = &bytes[start..];
    ensure!(
        login.len() == 18 + name.len()
            && login[0] == 0
            && login[1] as usize == name.len()
            && &login[2..2 + name.len()] == name.as_bytes(),
        "Wrong player name"
    );
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn login(name: &str) -> Vec<u8> {
        let mut buf = vec![16, 0, 0xff, 5, 9];
        buf.extend_from_slice(b"127.0.0.1");
        buf.extend_from_slice(&[0x63, 0xdd, 2, 18 + name.len() as u8, 0, name.len() as u8]);
        buf.extend_from_slice(name.as_bytes());
        buf.extend_from_slice(&[0; 16]);
        buf
    }
    #[tokio::test]
    async fn accepts_only_the_expected_login() -> Result<()> {
        let valid = login("Friend");
        assert_eq!(login_packets(&mut valid.as_slice(), "Friend").await?, valid);
        assert!(login_packets(&mut valid.as_slice(), "Host").await.is_err());
        for index in [0usize, 1, 2, 4, 5, 16, 17, 18, 19] {
            let mut bad = valid.clone();
            bad[index] ^= 1;
            assert!(login_packets(&mut bad.as_slice(), "Friend").await.is_err());
        }
        for length in 0..valid.len() {
            assert!(login_packets(&mut &valid[..length], "Friend")
                .await
                .is_err());
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "uses the public iroh relay service"]
    async fn two_peer_relay() -> Result<()> {
        let (host, guest) = tokio::try_join!(endpoint(true), endpoint(false))?;
        let value = json!({"node":host.id().to_string(),"id":Uuid::new_v4(),"host":false,
            "nickname":"Alex","loader":"neoforge","relay":host.addr().relay_urls().next().unwrap().to_string()});
        let route: Route = serde_json::from_value(value)?;
        ensure!(
            RelayMode::Default.relay_map().contains(&route.relay),
            "Unrecognized relay"
        );
        let target = EndpointAddr::new(route.node).with_relay_url(route.relay);
        let server = async {
            let connection = accept(&host, guest.id()).await?;
            let (mut tx, mut rx) = connection.accept_bi().await?;
            let packet = login_packets(&mut rx, "Friend").await?;
            tx.write_all(&packet).await?;
            tx.finish()?;
            connection.closed().await;
            Ok::<(), anyhow::Error>(())
        };
        let client = async {
            let connection = guest.connect(target, ALPN).await?;
            let (mut tx, mut rx) = connection.open_bi().await?;
            let packet = login("Friend");
            tx.write_all(&packet).await?;
            ensure!(rx.read_to_end(1024).await? == packet, "Wrong response");
            connection.close(0u32.into(), b"done");
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(45), async {
            tokio::try_join!(server, client)
        })
        .await??;
        Ok(())
    }

    // Run explicitly with a Java 21 binary and an already configured vanilla
    // 1.21.1 installation. Never access an existing world or change its settings.
    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "needs FOXY_TEST_JAVA, FOXY_TEST_SERVER and the iroh network"]
    async fn player_hosted_world() -> Result<()> {
        use std::{fs, path::PathBuf, process::Stdio};
        use tokio::{
            io::{AsyncBufReadExt, BufReader},
            process::Command,
        };
        let dir = tempfile::tempdir()?;
        let source = PathBuf::from(std::env::var("FOXY_TEST_SERVER")?);
        ensure!(
            fs::read_to_string(source.join("eula.txt"))?
                .lines()
                .any(|l| l.trim() == "eula=true"),
            "Existing accepted EULA required"
        );
        fs::copy(source.join("eula.txt"), dir.path().join("eula.txt"))?;
        let port = TcpListener::bind(("127.0.0.1", 0))
            .await?
            .local_addr()?
            .port();
        let settings=server_host::local_properties(port)+"network-compression-threshold=-1\nview-distance=2\nsimulation-distance=2\nlevel-type=minecraft:flat\n";
        fs::write(dir.path().join("server.properties"), settings)?;
        server_host::whitelist(dir.path(), &["HostTest".to_string(), "Friend".to_string()])?;
        let mut java = Command::new(std::env::var("FOXY_TEST_JAVA")?)
            .current_dir(dir.path())
            .args(["-Xmx1G", "-jar"])
            .arg(source.join("server.jar"))
            .arg("nogui")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let pid = java.id().context("Java PID")?;
        let mut console = java.stdin.take().unwrap();
        let mut lines = BufReader::new(java.stdout.take().unwrap()).lines();
        timeout(Duration::from_secs(120), async {
            while let Some(line) = lines.next_line().await? {
                if line.contains("Done (") {
                    return Ok(());
                }
            }
            bail!("Server failed to start")
        })
        .await??;
        async fn join(port: u16, name: &str) -> Result<TcpStream> {
            let mut client = TcpStream::connect(("127.0.0.1", port)).await?;
            client.write_all(&login(name)).await?;
            let mut bytes = Vec::new();
            let start = frame(&mut client, &mut bytes).await?;
            ensure!(
                bytes[start] == 2,
                "Login failed for {name}: {:?}",
                String::from_utf8_lossy(&bytes[start..])
            );
            client.write_all(&[1, 3]).await?;
            loop {
                let mut len = 0usize;
                for shift in [0, 7, 14] {
                    let b = client.read_u8().await?;
                    len |= ((b & 127) as usize) << shift;
                    if b < 128 {
                        break;
                    }
                }
                ensure!(len > 0 && len < 2097152, "Invalid configuration length");
                bytes.resize(len, 0);
                client.read_exact(&mut bytes).await?;
                match bytes[0] {
                    14 => client.write_all(&[2, 7, 0]).await?,
                    3 => {
                        client.write_all(&[1, 3]).await?;
                        break;
                    }
                    2 => bail!("Configuration disconnected"),
                    _ => {}
                }
            }
            Ok(client)
        }
        let (host, guest) = tokio::try_join!(endpoint(true), endpoint(false))?;
        let addr = EndpointAddr::new(host.id())
            .with_relay_url(host.addr().relay_urls().next().unwrap().clone());
        let (h, g) = tokio::join!(accept(&host, guest.id()), guest.connect(addr, ALPN));
        let (h, g) = (h?, g?);
        let (mut tx, rx) = g.open_bi().await?;
        tx.write_all(&[1]).await?;
        let (send, mut recv) = h.accept_bi().await?;
        recv.read_exact(&mut [0]).await?;
        let (stop, _rx) = tokio::sync::oneshot::channel();
        let local = TcpListener::bind(("127.0.0.1", 0)).await?;
        let local_port = local.local_addr()?.port();
        let hs = Session {
            _endpoint: host,
            connection: h,
            side: Side::Host(
                PlayerServer {
                    port,
                    pid,
                    _stop: stop,
                },
                "Friend".into(),
            ),
            send,
            recv,
        };
        let gs = Session {
            _endpoint: guest,
            connection: g,
            side: Side::Guest(local),
            send: tx,
            recv: rx,
        };
        let connect = async {
            let (_a, _b) = tokio::try_join!(join(port, "HostTest"), join(local_port, "Friend"))?;
            sleep(Duration::from_secs(3)).await;
            console.write_all(b"list\n").await?;
            while let Some(line) = lines.next_line().await? {
                if line.contains("players online")
                    && line.contains("HostTest")
                    && line.contains("Friend")
                {
                    println!("{line}");
                    return Ok(());
                }
            }
            bail!("Server exited")
        };
        tokio::select! {
            result=timeout(Duration::from_secs(45),connect)=>result??,
            result=hs.forward(std::process::id())=>{result?;bail!("Host closed")},
            result=gs.forward(std::process::id())=>{result?;bail!("Guest closed")},
        }
        console.write_all(b"stop\n").await?;
        timeout(Duration::from_secs(30), java.wait()).await??;
        Ok(())
    }
}
