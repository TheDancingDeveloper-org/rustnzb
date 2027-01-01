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
/// How long one address may take to accept before the next one is tried. The
/// last address is bounded only by the caller's connect timeout. Without this
/// a rotated-in address that drops packets would use up that whole timeout.
const ADDRESS_TIMEOUT: Duration = Duration::from_secs(5);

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
    connect_any(&addresses, ADDRESS_TIMEOUT, TcpStream::connect).await
}

/// Try `addresses` in order and return the first connection.
async fn connect_any<T, F>(
    addresses: &[SocketAddr],
    per_address: Duration,
    connect: impl Fn(SocketAddr) -> F,
) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    let mut last_error = None;
    for (index, &address) in addresses.iter().enumerate() {
        let attempt = connect(address);
        let result = if index + 1 == addresses.len() {
            attempt.await
        } else {
            tokio::time::timeout(per_address, attempt)
                .await
                .unwrap_or_else(|_| {
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("no answer from {address}"),
                    ))
                })
        };
        match result {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "no addresses to connect to",
        )
    }))
}

#[derive(Clone)]
struct CachedError {
    kind: io::ErrorKind,
    message: String,
}

/// The addresses of one host, in the order the resolver gave them.
struct AddressSet {
    addresses: Vec<SocketAddr>,
    next: AtomicUsize,
}

impl AddressSet {
    /// The addresses to try, starting one further each time. Only addresses of
    /// the family the resolver prefers take turns; the other family stays a
    /// fallback, so connections to one host don't mix IPv4 and IPv6.
    fn take(&self) -> Vec<SocketAddr> {
        let prefers_ipv4 = self.addresses.first().is_some_and(SocketAddr::is_ipv4);
        let (mut result, fallback): (Vec<_>, Vec<_>) = self
            .addresses
            .iter()
            .copied()
            .partition(|address| address.is_ipv4() == prefers_ipv4);
        let start = self.next.fetch_add(1, Ordering::Relaxed) % result.len().max(1);
        result.rotate_left(start);
        result.extend(fallback);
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
    /// The last addresses found, used while a refresh fails.
    last_good: Option<Arc<AddressSet>>,
    in_flight: Option<watch::Receiver<Option<CachedResult>>>,
}

impl Slot {
    /// The lookup still running for this slot. One whose task died without an
    /// answer (its runtime shut down) has a closed channel and is not running.
    fn running(&self) -> Option<&watch::Receiver<Option<CachedResult>>> {
        self.in_flight
            .as_ref()
            .filter(|receiver| receiver.has_changed().is_ok())
    }

    fn fresh(&self) -> Option<&CacheEntry> {
        self.cache
            .as_ref()
            .filter(|entry| entry.expires > Instant::now())
    }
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
        if !slots.contains_key(key) {
            // A new host: forget hosts no longer in use, so editing servers
            // does not grow the map for the life of the process.
            slots.retain(|_, slot| {
                Arc::strong_count(slot) > 1
                    || slot
                        .try_lock()
                        .is_ok_and(|slot| slot.fresh().is_some() || slot.running().is_some())
            });
        }
        slots
            .entry(key.to_owned())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Slot {
                    cache: None,
                    last_good: None,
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
            if let Some(entry) = state.fresh() {
                return entry.result.clone().into_io();
            }
            state.cache = None;
            if let Some(in_flight) = state.running() {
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
                    // All waiting workers share this answer, so one failed
                    // refresh would count as a failure for each of them.
                    let result = match (result, &state.last_good) {
                        (CachedResult::Failed(_), Some(known)) => {
                            CachedResult::Resolved(Arc::clone(known))
                        }
                        (result, _) => result,
                    };
                    if let CachedResult::Resolved(addresses) = &result {
                        state.last_good = Some(Arc::clone(addresses));
                    }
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
    async fn failed_refresh_keeps_the_last_addresses() {
        let cache = AddressCache::new(Duration::ZERO, Duration::from_secs(60));
        let calls = Arc::new(AtomicUsize::new(0));
        let addresses: Vec<SocketAddr> = vec!["192.0.2.1:563".parse().unwrap()];
        let answers = [
            Ok(addresses.clone()),
            Err(io::Error::other("resolver unavailable")),
            Ok(vec!["192.0.2.9:563".parse().unwrap()]),
        ];
        for answer in answers {
            let resolved = cache
                .resolve("news.example:563", lookup(Arc::clone(&calls), answer))
                .await;
            assert_eq!(resolved.unwrap(), addresses);
        }
        // The third call still used the answer kept for the failure TTL.
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn only_the_preferred_address_family_takes_turns() {
        let [a, b, other]: [SocketAddr; 3] =
            ["[2001:db8::1]:563", "[2001:db8::2]:563", "192.0.2.1:563"]
                .map(|address| address.parse().unwrap());
        let set = AddressSet {
            addresses: vec![a, other, b],
            next: AtomicUsize::new(0),
        };
        assert_eq!(set.take(), [a, b, other]);
        assert_eq!(set.take(), [b, a, other]);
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

    #[test]
    fn lookup_lost_with_its_runtime_is_started_again() {
        let cache = Arc::new(AddressCache::new(
            Duration::from_secs(60),
            Duration::from_secs(1),
        ));
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };

        let first = runtime();
        first.block_on(async {
            let (started_tx, started_rx) = oneshot::channel();
            let cache = Arc::clone(&cache);
            tokio::spawn(async move {
                cache
                    .resolve("news.example:563", async move {
                        let _ = started_tx.send(());
                        std::future::pending().await
                    })
                    .await
            });
            started_rx.await.unwrap();
        });
        drop(first);

        let addresses: Vec<SocketAddr> = vec!["192.0.2.1:563".parse().unwrap()];
        let answer = addresses.clone();
        let resolved = runtime()
            .block_on(cache.resolve("news.example:563", async move { Ok(answer) }))
            .unwrap();
        assert_eq!(resolved, addresses);
    }

    #[tokio::test]
    async fn expired_hosts_are_dropped_when_a_new_one_is_added() {
        let cache = AddressCache::new(Duration::ZERO, Duration::ZERO);
        for host in ["a.example:563", "b.example:563", "c.example:563"] {
            cache
                .resolve(host, async { Ok(vec!["192.0.2.1:563".parse().unwrap()]) })
                .await
                .unwrap();
        }
        let slots = cache.slots.lock().await;
        assert_eq!(slots.keys().collect::<Vec<_>>(), ["c.example:563"]);
    }

    #[tokio::test]
    async fn current_hosts_are_kept_when_a_new_one_is_added() {
        let cache = AddressCache::new(Duration::from_secs(60), Duration::ZERO);
        for host in ["a.example:563", "b.example:563"] {
            cache
                .resolve(host, async { Ok(vec!["192.0.2.1:563".parse().unwrap()]) })
                .await
                .unwrap();
        }
        assert_eq!(cache.slots.lock().await.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_first_address_does_not_block_a_reachable_one() {
        let stalled: SocketAddr = "192.0.2.1:563".parse().unwrap();
        let reachable: SocketAddr = "192.0.2.2:563".parse().unwrap();
        let connected = connect_any(
            &[stalled, reachable],
            ADDRESS_TIMEOUT,
            |address| async move {
                if address == stalled {
                    std::future::pending::<()>().await;
                }
                Ok(address)
            },
        )
        .await
        .unwrap();
        assert_eq!(connected, reachable);
    }

    #[tokio::test(start_paused = true)]
    async fn only_address_may_take_longer_than_the_per_address_limit() {
        let address: SocketAddr = "192.0.2.1:563".parse().unwrap();
        let connected = connect_any(&[address], ADDRESS_TIMEOUT, |address| async move {
            tokio::time::sleep(ADDRESS_TIMEOUT * 2).await;
            Ok(address)
        })
        .await;
        assert_eq!(connected.unwrap(), address);
    }
}
