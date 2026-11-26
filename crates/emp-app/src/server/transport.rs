use super::test_hooks::WriteHook;
use crate::http::request::{
    REQUEST_HEAD_DEADLINE, REQUEST_READ_TIMEOUT, RequestHead, request_head_end,
};
use socket2::SockRef;
use std::{
    io,
    net::{Shutdown, TcpStream as StdStream},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll},
};
use std::{io::Read, time::Instant};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};

#[derive(Clone)]
pub(super) struct ConnectionIo {
    stream: Arc<Mutex<TcpStream>>,
    pub(super) write_hook: WriteHook,
}

impl ConnectionIo {
    pub(super) fn new(stream: TcpStream) -> Self {
        Self {
            stream: Arc::new(Mutex::new(stream)),
            write_hook: WriteHook::default(),
        }
    }

    fn stream(&self) -> MutexGuard<'_, TcpStream> {
        self.stream.lock().expect("connection transport")
    }

    pub(super) fn set_nodelay(&self) -> io::Result<()> {
        self.stream().set_nodelay(true)
    }

    pub(super) fn probe(&self) -> io::Result<StdStream> {
        SockRef::from(&*self.stream()).try_clone().map(Into::into)
    }

    fn cancel(&self) {
        let _ = SockRef::from(&*self.stream()).shutdown(Shutdown::Both);
        self.write_hook.cancel();
    }

    pub(super) async fn drive_until_cancelled<F: Future<Output = ()>>(
        self,
        cancelled: impl Future,
        drive: F,
    ) {
        tokio::pin!(drive);
        tokio::select! {
            biased;
            _ = cancelled => {
                self.cancel();
                drive.await;
            }
            () = &mut drive => {}
        }
    }
}

impl AsyncRead for ConnectionIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.stream()).poll_read(cx, buf)
    }
}

impl AsyncWrite for ConnectionIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.write_hook.write(cx, buf, |cx| {
            Pin::new(&mut *self.stream()).poll_write(cx, buf)
        })
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.stream()).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.stream()).poll_shutdown(cx)
    }
}

pub(crate) struct HttpListener(std::net::TcpListener);

impl HttpListener {
    pub(crate) fn bind(
        host: std::net::IpAddr,
        port: u16,
    ) -> io::Result<(Self, std::net::SocketAddr)> {
        let listener = std::net::TcpListener::bind((host, port))?;
        let address = listener.local_addr()?;
        Ok((Self(listener), address))
    }

    pub(crate) fn start(
        self,
        state: Arc<crate::app::ServerState>,
    ) -> io::Result<std::thread::JoinHandle<Result<(), super::ServeError>>> {
        self.0.set_nonblocking(true)?;
        let (callbacks, address) = Self::bind(std::net::Ipv4Addr::LOCALHOST.into(), 0)?;
        callbacks.0.set_nonblocking(true)?;
        let (listener, callbacks) = {
            let _entered = state.backend.transport.runtime.enter();
            (
                tokio::net::TcpListener::from_std(self.0)?,
                tokio::net::TcpListener::from_std(callbacks.0)?,
            )
        };
        assert!(
            state
                .backend
                .modules
                .registry
                .callbacks
                .set(crate::modules::callbacks::CallbackHost::new(
                    address.port().try_into().expect("bound callback port")
                ))
                .is_ok()
        );
        std::thread::Builder::new()
            .name("emp-http".into())
            .spawn(move || {
                state.backend.transport.runtime.block_on(super::serve_http(
                    listener,
                    state.clone(),
                    Some(callbacks),
                ))
            })
    }
}

/// Read once, bounded by both the per-read idle timeout and `deadline`, so a
/// peer trickling bytes cannot hold the request thread indefinitely.
fn read_before(
    stream: &mut StdStream,
    buffer: &mut [u8],
    deadline: Instant,
) -> std::io::Result<usize> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    stream.set_read_timeout(Some(remaining.min(REQUEST_READ_TIMEOUT)))?;
    match stream.read(buffer) {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            Err(io::ErrorKind::TimedOut.into())
        }
        result => result,
    }
}

fn restore_read_timeout(stream: &StdStream) {
    let _ = stream.set_read_timeout(Some(REQUEST_READ_TIMEOUT));
}

pub(crate) fn read_request_head(stream: &mut StdStream) -> Option<RequestHead> {
    let head = read_request_head_before(stream, Instant::now() + REQUEST_HEAD_DEADLINE);
    restore_read_timeout(stream);
    head
}

pub(crate) fn read_request_head_before(
    stream: &mut StdStream,
    deadline: Instant,
) -> Option<RequestHead> {
    read_request_head_with(|buffer| read_before(stream, buffer, deadline))
}

pub(crate) fn read_request_head_with(
    mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> Option<RequestHead> {
    let mut buffer = [0_u8; 1024];
    let mut request = Vec::new();
    loop {
        let count = match read(&mut buffer) {
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        if count == 0 {
            break;
        }
        let previous_len = request.len();
        request.extend_from_slice(&buffer[..count]);
        if let Some(end) = request_head_end(&request, previous_len).ok()? {
            let body_prefix = request.split_off(end);
            return Some(RequestHead {
                head: String::from_utf8(request).ok()?,
                body_prefix,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_the_request_head_resumes_after_an_interrupted_read() {
        let first = b"POST /fixture HTTP/1.1\r\nContent-Length: 4\r\n";
        let mut reads = [
            Ok(first.as_slice()),
            Err(io::ErrorKind::Interrupted),
            Ok(b"\r\nbody".as_slice()),
        ]
        .into_iter();
        let request = read_request_head_with(|buffer| {
            let bytes = reads.next().unwrap()?;
            buffer[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        })
        .unwrap();
        assert_eq!(
            request.head.as_bytes(),
            [first.as_slice(), b"\r\n"].concat()
        );
        assert_eq!(request.body_prefix, b"body");
    }
}
