use super::ClientWebSocketError;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::sync::Arc;
use std::time::Duration;
use std::{future::Future, io};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::{TcpStream, lookup_host};
use tokio_rustls::TlsConnector;
use url::Url;

mod handshake;
pub use handshake::WebSocketHandshake;
pub(super) use handshake::{HandshakeFailure, HandshakeIo, HandshakeStage};

pub(super) trait Socket: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Socket for T {}
type OpenedWebSocketTransport = (Box<dyn Socket>, bool, Option<String>);

pub(super) async fn io_timeout<T>(
    timeout: Duration,
    io: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::time::timeout(timeout, io)
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
}

async fn connect_tcp(
    endpoint: &Url,
    timeout: Duration,
) -> Result<(TcpStream, &str, u16), ClientWebSocketError> {
    let failure = || ClientWebSocketError::new(503, "native upstream websocket connection failed");
    let (host, port) = endpoint_address(endpoint)?;
    let dns_failure = || failure().with_handshake_failure(HandshakeFailure::Dns);
    let addresses = lookup_host((host, port)).await.map_err(|_| dns_failure())?;
    let mut last_failure = dns_failure();
    for address in addresses {
        match io_timeout(timeout, TcpStream::connect(address)).await {
            Ok(tcp) => return Ok((tcp, host, port)),
            Err(error) => last_failure = failure().with_handshake_io(error),
        }
    }
    Err(last_failure)
}

async fn tls_stream(
    stream: Box<dyn Socket>,
    host: &str,
    timeout: Duration,
    handshake_error: &'static str,
) -> Result<Box<dyn Socket>, ClientWebSocketError> {
    let loaded = tokio::task::spawn_blocking(rustls_native_certs::load_native_certs)
        .await
        .map_err(|_| {
            ClientWebSocketError::new(503, "native upstream websocket TLS setup failed")
        })?;
    let mut roots = rustls::RootCertStore::empty();
    for certificate in loaded.certs {
        let _ = roots.add(certificate);
    }
    if roots.is_empty() {
        return Err(ClientWebSocketError::new(
            503,
            "native upstream websocket TLS verification failed",
        )
        .with_handshake_failure(HandshakeFailure::Certificate));
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(|_| {
        ClientWebSocketError::new(502, "native upstream websocket endpoint is invalid")
    })?;
    let connector = TlsConnector::from(Arc::new(config));
    let mut stream = connector
        .connect(server_name, HandshakeIo::new(stream, timeout))
        .await
        .map_err(|error| {
            ClientWebSocketError::new(503, handshake_error).with_handshake_io(error)
        })?;
    stream.get_mut().0.finish();
    Ok(Box::new(stream))
}

pub(super) async fn read_http_head(
    stream: &mut (impl AsyncRead + Unpin),
) -> Result<Vec<u8>, ClientWebSocketError> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= 64 * 1024 {
            return Err(ClientWebSocketError::new(
                502,
                "native websocket handshake is too large",
            ));
        }
        let byte = stream.read_u8().await.map_err(|error| {
            ClientWebSocketError::new(503, "native upstream websocket handshake failed")
                .with_handshake_io(error)
        })?;
        head.push(byte);
    }
    Ok(head)
}

pub(super) fn http_response_status(line: &str) -> Option<u16> {
    let mut parts = line.split_whitespace();
    if !matches!(parts.next(), Some("HTTP/1.0" | "HTTP/1.1")) {
        return None;
    }
    let status = parts.next()?;
    if status.len() != 3 || !status.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    status
        .parse()
        .ok()
        .filter(|status| (100..=599).contains(status))
}

fn proxy_authorization(proxy: &Url) -> Option<String> {
    let username = proxy.username();
    let password = proxy.password();
    (!username.is_empty() || password.is_some()).then(|| {
        format!(
            "Basic {}",
            STANDARD.encode(format!("{username}:{}", password.unwrap_or_default()))
        )
    })
}

async fn socks_connect(
    stream: &mut dyn Socket,
    proxy: &Url,
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<(), ClientWebSocketError> {
    let mut stream = HandshakeIo::new(stream, timeout);
    let proxy_io = |error| {
        ClientWebSocketError::new(503, "native websocket proxy failed").with_handshake_io(error)
    };
    let rejected = |message| {
        ClientWebSocketError::new(503, message)
            .with_handshake_failure(HandshakeFailure::ProxyRejected)
    };
    let credential = (!proxy.username().is_empty() || proxy.password().is_some())
        .then(|| (proxy.username(), proxy.password().unwrap_or_default()));
    let methods: &[u8] = if credential.is_some() { &[0, 2] } else { &[0] };
    stream
        .write_flushed(&[&[5, methods.len() as u8], methods].concat())
        .await
        .map_err(proxy_io)?;
    let mut selected = [0_u8; 2];
    stream.read_exact(&mut selected).await.map_err(proxy_io)?;
    if selected[0] != 5 || selected[1] == 255 {
        return Err(rejected("native websocket proxy rejected authentication"));
    }
    if selected[1] == 2 {
        let (username, password) =
            credential.ok_or_else(|| rejected("native websocket proxy rejected authentication"))?;
        if username.len() > 255 || password.len() > 255 {
            return Err(ClientWebSocketError::new(
                502,
                "native websocket proxy credential is invalid",
            ));
        }
        let mut request = vec![1, username.len() as u8];
        request.extend_from_slice(username.as_bytes());
        request.push(password.len() as u8);
        request.extend_from_slice(password.as_bytes());
        stream.write_flushed(&request).await.map_err(proxy_io)?;
        let mut response = [0_u8; 2];
        stream.read_exact(&mut response).await.map_err(proxy_io)?;
        if response != [1, 0] {
            return Err(rejected("native websocket proxy rejected authentication"));
        }
    } else if selected[1] != 0 {
        return Err(ClientWebSocketError::new(
            503,
            "native websocket proxy selected an unsupported method",
        ));
    }
    if host.len() > 255 {
        return Err(ClientWebSocketError::new(
            502,
            "native upstream websocket endpoint is invalid",
        ));
    }
    let mut request = vec![5, 1, 0, 3, host.len() as u8];
    request.extend_from_slice(host.as_bytes());
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_flushed(&request).await.map_err(proxy_io)?;
    let mut response = [0_u8; 4];
    stream.read_exact(&mut response).await.map_err(proxy_io)?;
    if response[0] != 5 || response[1] != 0 {
        return Err(rejected("native websocket proxy rejected the connection"));
    }
    let address_bytes = match response[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut length = [0_u8; 1];
            stream.read_exact(&mut length).await.map_err(proxy_io)?;
            usize::from(length[0])
        }
        _ => {
            return Err(ClientWebSocketError::new(
                503,
                "native websocket proxy returned an invalid response",
            ));
        }
    };
    let mut ignored = vec![0_u8; address_bytes + 2];
    stream
        .read_exact(&mut ignored)
        .await
        .map(|_| ())
        .map_err(proxy_io)
}

pub(super) async fn websocket_connection(
    target: &Url,
    proxy: Option<&Url>,
    timeout: Duration,
    handshake: &mut WebSocketHandshake,
) -> Result<OpenedWebSocketTransport, ClientWebSocketError> {
    let (mut stream, host): (Box<dyn Socket>, &str) = if let Some(proxy) = proxy {
        let (tcp, proxy_host, _) = handshake
            .measure(HandshakeStage::ProxyTcp, connect_tcp(proxy, timeout))
            .await?;
        let mut stream: Box<dyn Socket> = Box::new(tcp);
        if proxy.scheme() == "https" {
            stream = handshake
                .measure(
                    HandshakeStage::ProxyTls,
                    tls_stream(stream, proxy_host, timeout, "native websocket proxy failed"),
                )
                .await?;
        }
        let (host, port) = endpoint_address(target)?;
        if matches!(proxy.scheme(), "socks5" | "socks5h") {
            handshake
                .measure(
                    HandshakeStage::ProxyConnect,
                    socks_connect(stream.as_mut(), proxy, host, port, timeout),
                )
                .await?;
        } else {
            let authorization = proxy_authorization(proxy);
            if target.scheme() == "ws" {
                return Ok((stream, true, authorization));
            }
            handshake
                .measure(
                    HandshakeStage::ProxyConnect,
                    http_connect(
                        stream.as_mut(),
                        host,
                        port,
                        timeout,
                        authorization.as_deref(),
                    ),
                )
                .await?;
        }
        (stream, host)
    } else {
        let (tcp, host, _) = handshake
            .measure(HandshakeStage::Tcp, connect_tcp(target, timeout))
            .await?;
        (Box::new(tcp), host)
    };
    if target.scheme() == "wss" {
        stream = handshake
            .measure(
                HandshakeStage::Tls,
                tls_stream(
                    stream,
                    host,
                    timeout,
                    "native upstream websocket handshake failed",
                ),
            )
            .await?;
    }
    Ok((stream, false, None))
}

fn endpoint_address(url: &Url) -> Result<(&str, u16), ClientWebSocketError> {
    let invalid =
        || ClientWebSocketError::new(502, "native upstream websocket endpoint is invalid");
    Ok((
        url.host_str().ok_or_else(invalid)?,
        url.port_or_known_default().ok_or_else(invalid)?,
    ))
}

async fn http_connect(
    stream: &mut dyn Socket,
    host: &str,
    port: u16,
    timeout: Duration,
    authorization: Option<&str>,
) -> Result<(), ClientWebSocketError> {
    let authority = format!("{host}:{port}");
    let auth = authorization
        .map(|value| format!("Proxy-Authorization: {value}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{auth}Connection: keep-alive\r\n\r\n"
    );
    let mut handshake = HandshakeIo::new(stream, timeout);
    handshake
        .write_flushed(request.as_bytes())
        .await
        .map_err(|error| {
            ClientWebSocketError::new(503, "native websocket proxy failed").with_handshake_io(error)
        })?;
    let head = read_http_head(&mut handshake).await?;
    let status = std::str::from_utf8(&head)
        .ok()
        .and_then(|value| value.lines().next())
        .and_then(http_response_status)
        .ok_or_else(|| {
            ClientWebSocketError::new(502, "native websocket proxy returned an invalid response")
        })?;
    if status != 200 {
        return Err(ClientWebSocketError::new(
            status,
            "native websocket proxy rejected the connection",
        )
        .with_handshake_failure(HandshakeFailure::HttpRejected));
    }
    Ok(())
}
