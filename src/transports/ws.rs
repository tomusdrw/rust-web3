//! WebSocket Transport

use self::compat::{TcpStream, TlsStream};
use crate::{
    api::SubscriptionId,
    error::{self, TransportError},
    helpers, rpc, BatchTransport, DuplexTransport, Error, RequestId, Transport,
};
use futures::{
    channel::{mpsc, oneshot},
    task::{Context, Poll},
    AsyncRead, AsyncWrite, Future, FutureExt, Stream, StreamExt,
};
use soketto::{
    connection,
    handshake::{Client, ServerResponse},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    marker::Unpin,
    pin::Pin,
    sync::{atomic, Arc},
};
use url::Url;

impl From<soketto::handshake::Error> for Error {
    fn from(err: soketto::handshake::Error) -> Self {
        Error::Transport(TransportError::Message(format!("Handshake Error: {:?}", err)))
    }
}

impl From<connection::Error> for Error {
    fn from(err: connection::Error) -> Self {
        Error::Transport(TransportError::Message(format!("Connection Error: {:?}", err)))
    }
}

type SingleResult = error::Result<rpc::Value>;
type BatchResult = error::Result<Vec<SingleResult>>;
type Pending = oneshot::Sender<BatchResult>;
type Subscription = mpsc::UnboundedSender<rpc::Value>;

/// Stream, either plain TCP or TLS.
enum MaybeTlsStream<P, T> {
    /// Unencrypted socket stream.
    Plain(P),
    /// Encrypted socket stream.
    #[allow(dead_code)]
    Tls(T),
}

impl<P, T> AsyncRead for MaybeTlsStream<P, T>
where
    P: AsyncRead + AsyncWrite + Unpin,
    T: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context, buf: &mut [u8]) -> Poll<Result<usize, std::io::Error>> {
        match self.get_mut() {
            MaybeTlsStream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            MaybeTlsStream::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl<P, T> AsyncWrite for MaybeTlsStream<P, T>
where
    P: AsyncRead + AsyncWrite + Unpin,
    T: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context, buf: &[u8]) -> Poll<Result<usize, std::io::Error>> {
        match self.get_mut() {
            MaybeTlsStream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            MaybeTlsStream::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Result<(), std::io::Error>> {
        match self.get_mut() {
            MaybeTlsStream::Plain(s) => Pin::new(s).poll_flush(cx),
            MaybeTlsStream::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Result<(), std::io::Error>> {
        match self.get_mut() {
            MaybeTlsStream::Plain(s) => Pin::new(s).poll_close(cx),
            MaybeTlsStream::Tls(s) => Pin::new(s).poll_close(cx),
        }
    }
}

#[derive(Default)]
struct PendingRequests {
    // Each wire request is stored once, keyed by its first member.
    requests: BTreeMap<RequestId, (Vec<RequestId>, Pending)>,
    owners: BTreeMap<RequestId, RequestId>,
}

impl PendingRequests {
    fn insert(&mut self, ids: Vec<RequestId>, sender: Pending) -> Option<RequestId> {
        let Some(&owner) = ids.first() else {
            let _ = sender.send(Ok(Vec::new()));
            return None;
        };
        for (i, &id) in ids.iter().enumerate() {
            if let std::collections::btree_map::Entry::Vacant(entry) = self.owners.entry(id) {
                entry.insert(owner);
            } else {
                for registered in &ids[..i] {
                    self.owners.remove(registered);
                }
                let _ = sender.send(Err(Error::InvalidResponse(format!(
                    "duplicate pending request id {id}"
                ))));
                return None;
            }
        }
        self.requests.insert(owner, (ids, sender));
        Some(owner)
    }

    fn remove(&mut self, owner: RequestId) -> (Vec<RequestId>, Pending) {
        let (ids, sender) = self.requests.remove(&owner).expect("owner has a pending request");
        for id in &ids {
            self.owners.remove(id);
        }
        (ids, sender)
    }

    fn respond(&mut self, data: &[u8]) {
        let Ok(value) = serde_json::from_slice::<rpc::Value>(data) else {
            log::warn!("Got invalid JSON in WS response");
            return;
        };
        // Identify the waiters before decoding outputs. An incomplete or malformed
        // reply can still carry enough IDs to report an error to its caller.
        let members = value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(&value));
        let owners: BTreeSet<_> = members
            .iter()
            .filter_map(|member| RequestId::try_from(member.get("id")?.as_u64()?).ok())
            .filter_map(|id| self.owners.get(&id).copied())
            .collect();
        if owners.len() != 1 {
            log::warn!("WS response matched {} pending requests", owners.len());
            for owner in owners {
                let (_, sender) = self.remove(owner);
                let _ = sender.send(Err(Error::InvalidResponse(
                    "response mixes independent requests".into(),
                )));
            }
            return;
        }
        let (ids, sender) = self.remove(*owners.first().unwrap());
        let result = serde_json::from_value::<rpc::Response>(value)
            .map_err(|err| Error::InvalidResponse(err.to_string()))
            .and_then(|response| {
                let outputs = match response {
                    rpc::Response::Single(output) => vec![output],
                    rpc::Response::Batch(outputs) => outputs,
                };
                super::response::handle_batch_response(&ids, outputs)
            });
        let _ = sender.send(result);
    }
}

struct WsServerTask {
    pending: PendingRequests,
    subscriptions: BTreeMap<SubscriptionId, Subscription>,
    sender: connection::Sender<MaybeTlsStream<TcpStream, TlsStream>>,
    receiver: connection::Receiver<MaybeTlsStream<TcpStream, TlsStream>>,
}

impl WsServerTask {
    /// Create new WebSocket transport.
    pub async fn new(url: &str) -> error::Result<Self> {
        let url = Url::parse(url)?;

        let scheme = match url.scheme() {
            s if s == "ws" || s == "wss" => s,
            s => {
                return Err(error::Error::Transport(TransportError::Message(format!(
                    "Wrong scheme: {}",
                    s
                ))))
            }
        };

        let host = match url.host_str() {
            Some(s) => s,
            None => {
                return Err(error::Error::Transport(TransportError::Message(
                    "Wrong host name".to_string(),
                )))
            }
        };

        let port = url.port().unwrap_or(if scheme == "ws" { 80 } else { 443 });

        let addrs = format!("{}:{}", host, port);

        log::trace!("Connecting TcpStream with address: {}", addrs);
        let stream = compat::raw_tcp_stream(addrs).await?;
        stream.set_nodelay(true)?;
        let socket = if scheme == "wss" {
            #[cfg(any(feature = "ws-tls-tokio", feature = "ws-tls-async-std"))]
            {
                let stream = async_native_tls::connect(host, compat::compat(stream)).await?;
                MaybeTlsStream::Tls(stream)
            }
            #[cfg(all(
                feature = "ws-rustls-tokio",
                not(feature = "ws-tls-tokio"),
                not(feature = "ws-tls-async-std")
            ))]
            {
                let stream = tokio_rustls_connect(host, stream).await?;
                MaybeTlsStream::Tls(compat::compat(stream))
            }
            #[cfg(not(any(feature = "ws-tls-tokio", feature = "ws-tls-async-std", feature = "ws-rustls-tokio")))]
            panic!("The library was compiled without TLS support. Enable ws-tls-tokio, ws-rustls-tokio or ws-tls-async-std feature.");
        } else {
            let stream = compat::compat(stream);
            MaybeTlsStream::Plain(stream)
        };

        let resource = match url.query() {
            Some(q) => format!("{}?{}", url.path(), q),
            None => url.path().to_owned(),
        };

        log::trace!(
            "Connecting websocket client with host: {} and resource: {}",
            host,
            resource
        );
        let mut client = Client::new(socket, host, &resource);
        let maybe_encoded = url.password().map(|password| {
            use headers::authorization::{Authorization, Credentials};
            Authorization::basic(url.username(), password)
                .0
                .encode()
                .as_bytes()
                .to_vec()
        });

        let headers = maybe_encoded.as_ref().map(|head| {
            [soketto::handshake::client::Header {
                name: "Authorization",
                value: head,
            }]
        });

        if let Some(ref head) = headers {
            client.set_headers(head);
        }
        let handshake = client.handshake();
        let (sender, receiver) = match handshake.await? {
            ServerResponse::Accepted { .. } => client.into_builder().finish(),
            ServerResponse::Redirect { status_code, .. } => {
                return Err(error::Error::Transport(TransportError::Code(status_code)))
            }
            ServerResponse::Rejected { status_code } => {
                return Err(error::Error::Transport(TransportError::Code(status_code)))
            }
        };

        Ok(Self {
            pending: Default::default(),
            subscriptions: Default::default(),
            sender,
            receiver,
        })
    }

    async fn into_task(self, requests: mpsc::UnboundedReceiver<TransportMessage>) {
        let Self {
            receiver,
            mut sender,
            mut pending,
            mut subscriptions,
        } = self;

        let receiver = as_data_stream(receiver).fuse();
        let requests = requests.fuse();
        pin_mut!(receiver);
        pin_mut!(requests);
        loop {
            select! {
                msg = requests.next() => match msg {
                    Some(TransportMessage::Request { ids, request, sender: tx }) => {
                        if let Some(owner) = pending.insert(ids, tx) {
                            let res = sender.send_text(request).await;
                            let res2 = sender.flush().await;
                            if let Err(e) = res.and(res2) {
                                log::error!("WS connection error: {:?}", e);
                                let (_, tx) = pending.remove(owner);
                                let _ = tx.send(Err(e.into()));
                            }
                        }
                    }
                    Some(TransportMessage::Subscribe { id, sink }) => {
                        if subscriptions.insert(id.clone(), sink).is_some() {
                            log::warn!("Replacing already-registered subscription with id {:?}", id);
                        }
                    }
                    Some(TransportMessage::Unsubscribe { id }) => {
                        if subscriptions.remove(&id).is_none() {
                            log::warn!("Unsubscribing from non-existent subscription with id {:?}", id);
                        }
                    }
                    None => {}
                },
                res = receiver.next() => match res {
                    Some(Ok(data)) => {
                        handle_message(&data, &subscriptions, &mut pending);
                    },
                    Some(Err(e)) => {
                        log::error!("WS connection error: {:?}", e);
                        break;
                    },
                    None => break,
                },
                complete => break,
            }
        }
    }
}

#[cfg(feature = "ws-rustls-tokio")]
async fn tokio_rustls_connect(
    host: &str,
    stream: tokio::net::TcpStream,
) -> error::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
    use rustls_pki_types::ServerName;
    use std::convert::TryFrom;
    use tokio_rustls::rustls::{ClientConfig, RootCertStore};

    let client_conf = ClientConfig::builder()
        .with_root_certificates({
            let mut root_cert_store = RootCertStore::empty();
            root_cert_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            root_cert_store
        })
        .with_no_client_auth();

    let dnsname = ServerName::try_from(host)
        .map_err(|err| error::Error::Transport(TransportError::Message(format!("Invalid host: {err}"))))?
        .to_owned();

    Ok(tokio_rustls::TlsConnector::from(Arc::new(client_conf))
        .connect(dnsname, stream)
        .await?)
}

fn as_data_stream<T: Unpin + futures::AsyncRead + futures::AsyncWrite>(
    receiver: soketto::connection::Receiver<T>,
) -> impl Stream<Item = Result<Vec<u8>, soketto::connection::Error>> {
    futures::stream::unfold(receiver, |mut receiver| async move {
        let mut data = Vec::new();
        Some(match receiver.receive_data(&mut data).await {
            Ok(_) => (Ok(data), receiver),
            Err(e) => (Err(e), receiver),
        })
    })
}

fn handle_message(data: &[u8], subscriptions: &BTreeMap<SubscriptionId, Subscription>, pending: &mut PendingRequests) {
    log::trace!("Message received: {:?}", data);
    if let Ok(notification) = helpers::to_notification_from_slice(data) {
        if let rpc::Params::Map(params) = notification.params {
            let id = params.get("subscription");
            let result = params.get("result");

            if let (Some(&rpc::Value::String(ref id)), Some(result)) = (id, result) {
                let id: SubscriptionId = id.clone().into();
                if let Some(stream) = subscriptions.get(&id) {
                    if let Err(e) = stream.unbounded_send(result.clone()) {
                        log::error!("Error sending notification: {:?} (id: {:?}", e, id);
                    }
                } else {
                    log::warn!("Got notification for unknown subscription (id: {:?})", id);
                }
            } else {
                log::error!("Got unsupported notification (id: {:?})", id);
            }
        }
    } else {
        pending.respond(data);
    }
}

enum TransportMessage {
    Request {
        ids: Vec<RequestId>,
        request: String,
        sender: oneshot::Sender<BatchResult>,
    },
    Subscribe {
        id: SubscriptionId,
        sink: mpsc::UnboundedSender<rpc::Value>,
    },
    Unsubscribe {
        id: SubscriptionId,
    },
}

/// WebSocket transport
#[derive(Clone)]
pub struct WebSocket {
    id: Arc<atomic::AtomicUsize>,
    requests: mpsc::UnboundedSender<TransportMessage>,
}

impl fmt::Debug for WebSocket {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        fmt.debug_struct("WebSocket").field("id", &self.id).finish()
    }
}

impl WebSocket {
    /// Create new WebSocket transport.
    pub async fn new(url: &str) -> error::Result<Self> {
        let id = Arc::new(atomic::AtomicUsize::new(1));
        let task = WsServerTask::new(url).await?;
        // TODO [ToDr] Not unbounded?
        let (sink, stream) = mpsc::unbounded();
        // Spawn background task for the transport.
        #[cfg(feature = "ws-tokio")]
        tokio::spawn(task.into_task(stream));
        #[cfg(all(feature = "ws-async-std", not(feature = "ws-tokio")))]
        async_global_executor::spawn(task.into_task(stream)).detach();

        Ok(Self { id, requests: sink })
    }

    fn send(&self, msg: TransportMessage) -> error::Result {
        self.requests.unbounded_send(msg).map_err(dropped_err)
    }

    fn send_request(
        &self,
        ids: Vec<RequestId>,
        request: rpc::Request,
    ) -> error::Result<oneshot::Receiver<BatchResult>> {
        let request = helpers::to_string(&request);
        log::debug!("[{:?}] Calling: {}", ids, request);
        let (sender, receiver) = oneshot::channel();
        self.send(TransportMessage::Request { ids, request, sender })?;
        Ok(receiver)
    }
}

fn dropped_err<T>(_: T) -> error::Error {
    Error::Transport(TransportError::Message(
        "Cannot send request. Internal task finished.".into(),
    ))
}

fn batch_to_single(response: BatchResult) -> SingleResult {
    match response?.into_iter().next() {
        Some(res) => res,
        None => Err(Error::InvalidResponse("Expected single, got batch.".into())),
    }
}

fn batch_to_batch(res: BatchResult) -> BatchResult {
    res
}

enum ResponseState {
    Receiver(Option<error::Result<oneshot::Receiver<BatchResult>>>),
    Waiting(oneshot::Receiver<BatchResult>),
}

/// A WS response wrapper.
pub struct Response<R, T> {
    extract: T,
    state: ResponseState,
    _data: std::marker::PhantomData<R>,
}

impl<R, T> Response<R, T> {
    fn new(response: error::Result<oneshot::Receiver<BatchResult>>, extract: T) -> Self {
        Self {
            extract,
            state: ResponseState::Receiver(Some(response)),
            _data: Default::default(),
        }
    }
}

impl<R, T> Future for Response<R, T>
where
    R: Unpin + 'static,
    T: Fn(BatchResult) -> error::Result<R> + Unpin + 'static,
{
    type Output = error::Result<R>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        loop {
            match self.state {
                ResponseState::Receiver(ref mut res) => {
                    let receiver = res.take().expect("Receiver state is active only once; qed")?;
                    self.state = ResponseState::Waiting(receiver)
                }
                ResponseState::Waiting(ref mut future) => {
                    let response = ready!(future.poll_unpin(cx)).map_err(dropped_err)?;
                    return Poll::Ready((self.extract)(response));
                }
            }
        }
    }
}

impl Transport for WebSocket {
    type Out = Response<rpc::Value, fn(BatchResult) -> SingleResult>;

    fn prepare(&self, method: &str, params: Vec<rpc::Value>) -> (RequestId, rpc::Call) {
        let id = self.id.fetch_add(1, atomic::Ordering::AcqRel);
        let request = helpers::build_request(id, method, params);

        (id, request)
    }

    fn send(&self, id: RequestId, request: rpc::Call) -> Self::Out {
        let response = self.send_request(vec![id], rpc::Request::Single(request));
        Response::new(response, batch_to_single)
    }
}

impl BatchTransport for WebSocket {
    type Batch = Response<Vec<SingleResult>, fn(BatchResult) -> BatchResult>;

    fn send_batch<T>(&self, requests: T) -> Self::Batch
    where
        T: IntoIterator<Item = (RequestId, rpc::Call)>,
    {
        let (ids, calls) = requests.into_iter().unzip();
        let response = self.send_request(ids, rpc::Request::Batch(calls));
        Response::new(response, batch_to_batch)
    }
}

impl DuplexTransport for WebSocket {
    type NotificationStream = mpsc::UnboundedReceiver<rpc::Value>;

    fn subscribe(&self, id: SubscriptionId) -> error::Result<Self::NotificationStream> {
        // TODO [ToDr] Not unbounded?
        let (sink, stream) = mpsc::unbounded();
        self.send(TransportMessage::Subscribe { id, sink })?;
        Ok(stream)
    }

    fn unsubscribe(&self, id: SubscriptionId) -> error::Result {
        self.send(TransportMessage::Unsubscribe { id })
    }
}

/// Compatibility layer between async-std and tokio
#[cfg(all(feature = "ws-async-std", not(feature = "ws-tokio")))]
#[doc(hidden)]
pub mod compat {
    pub use async_net::{TcpListener, TcpStream};
    /// TLS stream type for async-std runtime.
    #[cfg(feature = "ws-tls-async-std")]
    pub type TlsStream = async_native_tls::TlsStream<TcpStream>;
    /// Dummy TLS stream type.
    #[cfg(not(feature = "ws-tls-async-std"))]
    pub type TlsStream = TcpStream;

    /// Create new TcpStream object.
    pub async fn raw_tcp_stream(addrs: String) -> std::io::Result<TcpStream> {
        TcpStream::connect(addrs).await
    }

    /// Wrap given argument into compatibility layer.
    #[inline(always)]
    pub fn compat<T>(t: T) -> T {
        t
    }
}

/// Compatibility layer between async-std and tokio
#[cfg(feature = "ws-tokio")]
pub mod compat {
    use std::io;
    use tokio::io::AsyncRead;
    use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};

    /// async-std compatible TcpStream.
    pub type TcpStream = Compat<tokio::net::TcpStream>;
    /// async-std compatible TcpListener.
    pub type TcpListener = tokio::net::TcpListener;
    /// TLS stream type for tokio runtime.
    #[cfg(any(feature = "ws-tls-tokio", feature = "ws-tls-async-std"))]
    pub type TlsStream = async_native_tls::TlsStream<TcpStream>;
    /// Rustls TLS stream type for tokio runtime.
    #[cfg(all(
        feature = "ws-rustls-tokio",
        not(any(feature = "ws-tls-tokio", feature = "ws-tls-async-std"))
    ))]
    pub type TlsStream = Compat<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>;
    /// Dummy TLS stream type.
    #[cfg(all(
        not(any(feature = "ws-tls-tokio", feature = "ws-tls-async-std")),
        not(feature = "ws-rustls-tokio")
    ))]
    pub type TlsStream = TcpStream;

    /// Create new TcpStream object.
    pub async fn raw_tcp_stream(addrs: String) -> io::Result<tokio::net::TcpStream> {
        tokio::net::TcpStream::connect(addrs).await
    }

    /// Wrap given argument into compatibility layer.
    pub fn compat<T: AsyncRead>(t: T) -> Compat<T> {
        TokioAsyncReadCompatExt::compat(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{rpc, Transport};
    use futures::io::{BufReader, BufWriter};
    use soketto::handshake;

    #[test]
    fn mixed_reply_fails_only_the_submissions_it_identifies() {
        let mut pending = PendingRequests::default();
        let (first_tx, mut first) = oneshot::channel();
        let (second_tx, mut second) = oneshot::channel();
        let (other_tx, mut other) = oneshot::channel();
        pending.insert(vec![1, 2], first_tx);
        pending.insert(vec![3, 4], second_tx);
        pending.insert(vec![5], other_tx);

        pending.respond(br#"[{"jsonrpc":"2.0","id":2,"result":"a"},{"jsonrpc":"2.0","id":3,"result":"b"}]"#);
        assert!(matches!(first.try_recv(), Ok(Some(Err(Error::InvalidResponse(_))))));
        assert!(matches!(second.try_recv(), Ok(Some(Err(Error::InvalidResponse(_))))));
        assert!(other.try_recv().unwrap().is_none());

        pending.respond(br#"{"jsonrpc":"2.0","id":5,"result":"ok"}"#);
        assert_eq!(other.try_recv().unwrap().unwrap().unwrap(), vec![Ok("ok".into())]);
    }

    #[test]
    fn incomplete_batch_resolves_its_waiter_and_releases_all_ids() {
        let mut pending = PendingRequests::default();
        let (batch_tx, mut batch) = oneshot::channel();
        let (single_tx, mut single) = oneshot::channel();
        pending.insert(vec![1, 3], batch_tx);
        pending.insert(vec![2], single_tx);

        pending.respond(br#"[{"jsonrpc":"2.0","id":3,"result":true}]"#);
        assert!(matches!(batch.try_recv(), Ok(Some(Err(Error::InvalidResponse(_))))));
        assert!(single.try_recv().unwrap().is_none());

        // Reusing both IDs also checks that the missing member was cleaned up.
        let (retry_tx, mut retry) = oneshot::channel();
        assert_eq!(pending.insert(vec![3, 1], retry_tx), Some(3));
        pending.respond(br#"[{"jsonrpc":"2.0","id":1,"result":1},{"jsonrpc":"2.0","id":3,"result":3}]"#);
        assert_eq!(
            retry.try_recv().unwrap().unwrap().unwrap(),
            vec![Ok(3.into()), Ok(1.into())]
        );
        pending.respond(br#"{"jsonrpc":"2.0","id":2,"result":2}"#);
        assert_eq!(single.try_recv().unwrap().unwrap().unwrap(), vec![Ok(2.into())]);
    }

    #[test]
    fn bounds_matching() {
        fn async_rw<T: AsyncRead + AsyncWrite>() {}

        async_rw::<TcpStream>();
        async_rw::<MaybeTlsStream<TcpStream, TlsStream>>();
    }

    #[tokio::test]
    async fn should_send_a_request() {
        let _ = env_logger::try_init();
        // given
        let listener = compat::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        println!("Starting the server.");
        tokio::spawn(server(listener));

        let endpoint = format!("ws://{addr}");
        let ws = WebSocket::new(&endpoint).await.unwrap();

        // when
        let res = ws.execute("eth_accounts", vec![rpc::Value::String("1".into())]);

        // then
        assert_eq!(res.await, Ok(rpc::Value::String("x".into())));
    }

    async fn server(listener: compat::TcpListener) {
        while let Ok((socket, _)) = listener.accept().await {
            let socket = compat::compat(socket);
            let mut server = handshake::Server::new(BufReader::new(BufWriter::new(socket)));
            let key = {
                let req = server.receive_request().await.unwrap();
                req.key()
            };
            let accept = handshake::server::Response::Accept { key, protocol: None };
            server.send_response(&accept).await.unwrap();
            let (mut sender, mut receiver) = server.into_builder().finish();
            loop {
                let mut data = Vec::new();
                match receiver.receive_data(&mut data).await {
                    Ok(data_type) if data_type.is_text() => {
                        assert_eq!(
                            std::str::from_utf8(&data),
                            Ok(r#"{"jsonrpc":"2.0","method":"eth_accounts","params":["1"],"id":1}"#)
                        );
                        sender
                            .send_text(r#"{"jsonrpc":"2.0","id":1,"result":"x"}"#)
                            .await
                            .unwrap();
                        sender.flush().await.unwrap();
                    }
                    Err(soketto::connection::Error::Closed) => break,
                    e => panic!("Unexpected data: {:?}", e),
                }
            }
        }
    }
}
