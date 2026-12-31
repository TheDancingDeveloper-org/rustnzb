//! Cached, single-flight hostname resolution for direct NNTP connections.
//!
//! A pool reconnect used to ask the operating system to resolve the provider
//! hostname once per worker. A full pool can issue hundreds of A and AAAA
//! lookups together. Cache successful answers and let concurrent callers share
//! one resolution instead. The lookup runs in its own task, so one caller
//! timing out cannot restart it while other workers are queued behind it.
//! Brief negative caching prevents a DNS outage from serializing one timeout
//! per worker.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use tokio::net::{TcpStream, lookup_host};
use tokio::sync::{Mutex, watch};

// Reuse positive answers for a minute so provider DNS changes are eventually
// picked up without re-resolving on every reconnect. Failures are cached only
// long enough to keep a bad resolver from serializing one timeout per worker.
const CACHE_TTL: Duration = Duration::from_secs(60);
const FAILURE_TTL: Duration = Duration::from_secs(2);

static CACHE: LazyLock<AddressCache> = LazyLock::new(|| AddressCache::new(CACHE_TTL, FAILURE_TTL));

pub(crate) async fn connect(addr: &str) -> io::Result<TcpStream> {
    let target = addr.to_owned();
    let label = addr.to_owned();
    let addresses = CACHE
        .resolve(addr, async move {
            let mut resolved = lookup_host(target).await?;
            let Some(first) = resolved.next() else {
                return Err(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!("DNS lookup for {label} returned no addresses"),
                ));
            };
            let mut addresses = Vec::with_capacity(resolved.size_hint().0.saturating_add(1));
            addresses.push(first);
            addresses.extend(resolved);
            Ok(addresses)
        })
        .await?;
    TcpStream::connect(addresses.as_slice()).await
}

#[derive(Clone)]
struct CachedError {
    kind: io::ErrorKind,
    message: String,
}

struct AddressSet {
    addresses: Vec<SocketAddr>,
    next: AtomicUsize,
}

impl AddressSet {
    fn take(&self) -> Vec<SocketAddr> {
        let len = self.addresses.len();
        let start = self.next.fetch_add(1, Ordering::Relaxed) % len;
        let mut result = self.addresses.clone();
        result.rotate_left(start);
        result
    }
}

#[derive(Clone)]
enum CachedResult {
    Resolved(Arc<AddressSet>),
    Failed(CachedError),
}

impl CachedResult {
    fn into_io(self) -> io::Result<Vec<SocketAddr>> {
        match self {
            Self::Resolved(addresses) => Ok(addresses.take()),
            Self::Failed(error) => Err(io::Error::new(error.kind, error.message)),
        }
    }
}

struct CacheEntry {
    expires: Instant,
    result: CachedResult,
}

struct Slot {
    cache: Option<CacheEntry>,
    in_flight: Option<watch::Receiver<Option<CachedResult>>>,
}

struct AddressCache {
    ttl: Duration,
    failure_ttl: Duration,
    slots: Mutex<HashMap<String, Arc<Mutex<Slot>>>>,
}

impl AddressCache {
    fn new(ttl: Duration, failure_ttl: Duration) -> Self {
        Self {
            ttl,
            failure_ttl,
            slots: Mutex::new(HashMap::new()),
        }
    }

    async fn slot(&self, key: &str) -> Arc<Mutex<Slot>> {
        let mut slots = self.slots.lock().await;
        slots
            .entry(key.to_owned())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Slot {
                    cache: None,
                    in_flight: None,
                }))
            })
            .clone()
    }

    async fn resolve<F>(&self, key: &str, lookup: F) -> io::Result<Vec<SocketAddr>>
    where
        F: Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'static,
    {
        let slot = self.slot(key).await;
        let receiver = {
            let mut state = slot.lock().await;
            if let Some(entry) = state.cache.as_ref()
                && entry.expires > Instant::now()
            {
                return entry.result.clone().into_io();
            }
            state.cache = None;
            if let Some(in_flight) = state.in_flight.as_ref() {
                in_flight.clone()
            } else {
                let (sender, receiver) = watch::channel::<Option<CachedResult>>(None);
                let (ttl, failure_ttl) = (self.ttl, self.failure_ttl);
                let lookup_key = key.to_owned();
                let task_slot = Arc::clone(&slot);
                tokio::spawn(async move {
                    let (result, ttl) = match lookup.await {
                        Ok(addresses) if !addresses.is_empty() => (
                            CachedResult::Resolved(Arc::new(AddressSet {
                                addresses,
                                next: AtomicUsize::new(0),
                            })),
                            ttl,
                        ),
                        Ok(_) => (
                            CachedResult::Failed(CachedError {
                                kind: io::ErrorKind::AddrNotAvailable,
                                message: format!(
                                    "DNS lookup for {lookup_key} returned no addresses"
                                ),
                            }),
                            failure_ttl,
                        ),
                        Err(error) => (
                            CachedResult::Failed(CachedError {
                                kind: error.kind(),
                                message: error.to_string(),
                            }),
                            failure_ttl,
                        ),
                    };
                    let mut state = task_slot.lock().await;
                    state.cache = Some(CacheEntry {
                        expires: Instant::now() + ttl,
                        result: result.clone(),
                    });
                    state.in_flight = None;
                    let _ = sender.send(Some(result));
                });
                state.in_flight = Some(receiver.clone());
                receiver
            }
        };
        wait_for(receiver).await
    }
}

async fn wait_for(
    mut receiver: watch::Receiver<Option<CachedResult>>,
) -> io::Result<Vec<SocketAddr>> {
    loop {
        if let Some(result) = receiver.borrow_and_update().clone() {
            return result.into_io();
        }
        if receiver.changed().await.is_err() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "DNS lookup task stopped before returning a result",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::{Notify, oneshot};

    async fn lookup(
        calls: Arc<AtomicUsize>,
        result: io::Result<Vec<SocketAddr>>,
    ) -> io::Result<Vec<SocketAddr>> {
        calls.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        result
    }

    #[tokio::test]
    async fn concurrent_lookups_share_one_resolution_and_rotate_addresses() {
        let cache = AddressCache::new(Duration::from_secs(60), Duration::from_secs(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let addresses: Vec<SocketAddr> = ["192.0.2.1:563", "192.0.2.2:563"]
            .into_iter()
            .map(|address| address.parse().unwrap())
            .collect();

        let (first, second) = tokio::join!(
            cache.resolve(
                "news.example:563",
                lookup(Arc::clone(&calls), Ok(addresses.clone()))
            ),
            cache.resolve(
                "news.example:563",
                lookup(Arc::clone(&calls), Ok(addresses.clone()))
            ),
        );

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let first = first.unwrap();
        let second = second.unwrap();
        assert!(first == addresses || first == vec![addresses[1], addresses[0]]);
        assert!(second == addresses || second == vec![addresses[1], addresses[0]]);
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn failed_lookup_is_shared_briefly() {
        let cache = AddressCache::new(Duration::from_secs(60), Duration::from_secs(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let failure = || io::Error::new(io::ErrorKind::ConnectionRefused, "resolver unavailable");

        let (first, second) = tokio::join!(
            cache.resolve(
                "news.example:563",
                lookup(Arc::clone(&calls), Err(failure()))
            ),
            cache.resolve(
                "news.example:563",
                lookup(Arc::clone(&calls), Err(failure()))
            ),
        );

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(first.unwrap_err().kind(), io::ErrorKind::ConnectionRefused);
        assert_eq!(second.unwrap_err().kind(), io::ErrorKind::ConnectionRefused);
    }

    #[tokio::test]
    async fn expired_answer_is_resolved_again() {
        let cache = AddressCache::new(Duration::ZERO, Duration::from_secs(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let addresses: Vec<SocketAddr> = ["192.0.2.1:563".parse().unwrap()].into();

        cache
            .resolve(
                "news.example:563",
                lookup(Arc::clone(&calls), Ok(addresses.clone())),
            )
            .await
            .unwrap();
        cache
            .resolve(
                "news.example:563",
                lookup(Arc::clone(&calls), Ok(addresses.clone())),
            )
            .await
            .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cancelled_caller_does_not_restart_the_shared_lookup() {
        let cache = Arc::new(AddressCache::new(
            Duration::from_secs(60),
            Duration::from_secs(1),
        ));
        let calls = Arc::new(AtomicUsize::new(0));
        let addresses: Vec<SocketAddr> = ["192.0.2.1:563".parse().unwrap()].into();
        let gate = Arc::new(Notify::new());
        let (started_tx, started_rx) = oneshot::channel();

        let first = {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let gate = Arc::clone(&gate);
            let addresses = addresses.clone();
            tokio::spawn(async move {
                cache
                    .resolve("news.example:563", async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let _ = started_tx.send(());
                        gate.notified().await;
                        Ok(addresses)
                    })
                    .await
            })
        };
        started_rx.await.unwrap();
        first.abort();

        let second = {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let addresses = addresses.clone();
            tokio::spawn(async move {
                cache
                    .resolve("news.example:563", async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok(addresses)
                    })
                    .await
            })
        };
        tokio::task::yield_now().await;
        gate.notify_one();

        let result = second.await.unwrap().unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(result, addresses);
    }
}
