//! Batching Transport

use crate::{
    error::{self, Error},
    rpc, BatchTransport, RequestId, Transport,
};
use futures::{
    channel::oneshot,
    task::{Context, Poll},
    Future, FutureExt,
};
use parking_lot::Mutex;
use std::{pin::Pin, sync::Arc};

type Pending = oneshot::Sender<error::Result<rpc::Value>>;
type QueuedRequest = ((RequestId, rpc::Call), Pending);

/// Transport allowing to batch queries together.
///
/// Note: cloned instances of [Batch] share the same request queue.
/// If you want to avoid it, use [Batch::new] repeatedly instead.
#[derive(Debug, Clone)]
pub struct Batch<T> {
    transport: T,
    batch: Arc<Mutex<Vec<QueuedRequest>>>,
}

impl<T> Batch<T>
where
    T: BatchTransport,
{
    /// Creates new Batch transport given existing transport supporting batch requests.
    pub fn new(transport: T) -> Self {
        Batch {
            transport,
            batch: Default::default(),
        }
    }

    /// Sends all queued requests as a batch.
    ///
    /// Dropping the returned future before completion resolves its individual calls with [Error::Internal].
    pub fn submit_batch(&self) -> impl Future<Output = error::Result<Vec<error::Result<rpc::Value>>>> + use<T> {
        let batch = std::mem::take(&mut *self.batch.lock());
        let (requests, senders): (Vec<_>, Vec<_>) = batch.into_iter().unzip();
        let batch = self.transport.send_batch(requests);

        async move {
            let res = batch.await;
            for (idx, sender) in senders.into_iter().enumerate() {
                let result = match &res {
                    Ok(results) => results.get(idx).cloned().unwrap_or(Err(Error::Internal)),
                    Err(err) => Err(err.clone()),
                };
                let _ = sender.send(result);
            }
            res
        }
    }
}

impl<T> Transport for Batch<T>
where
    T: BatchTransport,
{
    type Out = SingleResult;

    fn prepare(&self, method: &str, params: Vec<rpc::Value>) -> (RequestId, rpc::Call) {
        self.transport.prepare(method, params)
    }

    fn send(&self, id: RequestId, request: rpc::Call) -> Self::Out {
        let (tx, rx) = oneshot::channel();
        self.batch.lock().push(((id, request), tx));

        SingleResult(rx)
    }
}

/// Result of calling a single method that will be part of the batch.
/// Converts `oneshot::Receiver` error into `Error::Internal`
pub struct SingleResult(oneshot::Receiver<error::Result<rpc::Value>>);

impl Future for SingleResult {
    type Output = error::Result<rpc::Value>;

    fn poll(mut self: Pin<&mut Self>, ctx: &mut Context) -> Poll<Self::Output> {
        Poll::Ready(ready!(self.0.poll_unpin(ctx)).map_err(|_| Error::Internal)?)
    }
}
