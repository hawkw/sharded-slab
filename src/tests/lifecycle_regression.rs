use crate::{Clear, Config, Pool, Slab};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Barrier,
};
use std::thread;

struct TrackDrop {
    drops: Arc<AtomicUsize>,
    val: usize,
}

impl Drop for TrackDrop {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct TrackClear {
    clears: Option<Arc<AtomicUsize>>,
    val: usize,
}

impl Clear for TrackClear {
    fn clear(&mut self) {
        if let Some(ref c) = self.clears {
            c.fetch_add(1, Ordering::SeqCst);
        }
        self.val = 0;
    }
}

struct SmallPageConfig;
impl Config for SmallPageConfig {
    const INITIAL_PAGE_SIZE: usize = 4;
    const MAX_PAGES: usize = 4;
}

#[test]
fn deferred_slab_remove_with_multiple_guards() {
    let slab = Slab::new();
    let drops = Arc::new(AtomicUsize::new(0));
    let key = slab
        .insert(TrackDrop {
            drops: drops.clone(),
            val: 42,
        })
        .unwrap();

    let g1 = slab.get(key).unwrap();
    let g2 = slab.get(key).unwrap();
    assert_eq!(g1.val, 42);
    assert_eq!(g2.val, 42);

    // First remove marks for deferred release; second remove on already-marked
    // slot returns false.
    assert!(slab.remove(key));
    assert!(!slab.remove(key));
    assert!(slab.get(key).is_none());
    assert_eq!(drops.load(Ordering::SeqCst), 0);

    // Dropping only one of two guards must not drop the item yet.
    drop(g1);
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    assert_eq!(g2.val, 42);

    // Dropping the final guard must release and drop the item.
    drop(g2);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert!(!slab.remove(key));
    assert!(slab.get(key).is_none());
}

#[test]
fn deferred_pool_clear_and_downgrade() {
    let pool: Pool<TrackClear> = Pool::new();
    let clears = Arc::new(AtomicUsize::new(0));

    let mut guard_mut = pool.create().unwrap();
    let key = guard_mut.key();
    guard_mut.clears = Some(clears.clone());
    guard_mut.val = 77;

    // Downgrade must publish `Present` with refcount 1 so other readers see it
    // and clearing defers until the downgraded guard drops.
    let guard = guard_mut.downgrade();
    let guard2 = pool.get(key).unwrap();
    assert_eq!(guard.val, 77);
    assert_eq!(guard2.val, 77);

    assert!(pool.clear(key));
    assert!(!pool.clear(key));
    assert!(pool.get(key).is_none());
    assert_eq!(clears.load(Ordering::SeqCst), 0);

    drop(guard);
    assert_eq!(clears.load(Ordering::SeqCst), 0);
    drop(guard2);
    assert_eq!(clears.load(Ordering::SeqCst), 1);
    assert!(!pool.clear(key));
}

#[test]
fn take_rejects_uninserted_and_removed_slots() {
    let slab = Slab::new_with_config::<SmallPageConfig>();

    // Fresh VacantEntry key must not be taken or removed before insertion,
    // nor pushed onto the free list while the VacantEntry is still alive.
    let ve = slab.vacant_entry().unwrap();
    let key = ve.key();
    assert!(slab.take(key).is_none());
    assert!(!slab.remove(key));
    let other = slab.insert(99usize).unwrap();
    assert_ne!(other, key);
    ve.insert(10usize);
    assert_eq!(*slab.get(other).unwrap(), 99);
    assert_eq!(slab.take(key), Some(10));
    assert!(slab.take(key).is_none());
    assert_eq!(slab.take(other), Some(99));

    // Reused slot after remove/take must also stay in Removing until insert.
    let ve2 = slab.vacant_entry().unwrap();
    let key2 = ve2.key();
    assert!(slab.take(key2).is_none());
    assert!(!slab.remove(key2));
    let other2 = slab.insert(88usize).unwrap();
    assert_ne!(other2, key2);
    ve2.insert(20usize);
    assert_eq!(*slab.get(other2).unwrap(), 88);
    assert_eq!(*slab.get(key2).unwrap(), 20);
    assert!(slab.remove(key2));
    assert!(slab.take(key2).is_none());
    assert!(slab.remove(other2));
}

#[test]
fn take_waits_for_concurrent_guard() {
    let slab = Arc::new(Slab::new());
    let key = slab.insert(123usize).unwrap();
    let guard = slab.get(key).unwrap();
    let barrier = Arc::new(Barrier::new(2));

    let s2 = slab.clone();
    let b2 = barrier.clone();
    let handle = thread::spawn(move || {
        b2.wait();
        s2.take(key)
    });

    barrier.wait();
    thread::yield_now();
    assert_eq!(*guard, 123);
    drop(guard);

    assert_eq!(handle.join().unwrap(), Some(123));
    assert!(slab.get(key).is_none());
}

#[test]
fn remote_free_reuses_slots_across_pages() {
    // SmallPageConfig capacity = 4 + 8 + 16 + 32 = 60 slots across 4 pages.
    let slab = Arc::new(Slab::new_with_config::<SmallPageConfig>());
    let mut keys = Vec::with_capacity(60);
    for i in 0..60usize {
        keys.push(slab.insert(i).expect("fill shard"));
    }
    assert!(slab.insert(999).is_none(), "shard should be full");

    // Free all 60 slots from a remote thread so every page's TransferStack is
    // populated, then verify the owner thread pops and reuses all 60 slots.
    let s2 = slab.clone();
    let remote_keys = keys.clone();
    thread::spawn(move || {
        for k in remote_keys {
            assert!(s2.remove(k));
        }
    })
    .join()
    .unwrap();

    for i in 0..60usize {
        let k = slab
            .insert(i + 1000)
            .expect("must pop remotely freed slots");
        assert_eq!(*slab.get(k).unwrap(), i + 1000);
    }
    assert!(slab.insert(2000).is_none());
}

#[test]
fn uncontended_remove_and_clear_advance_generation() {
    let slab = Slab::new_with_config::<SmallPageConfig>();
    let k1 = slab.insert(1usize).unwrap();
    assert!(slab.remove(k1));
    let k2 = slab.insert(2usize).unwrap();
    assert_ne!(k1, k2, "reused slab slot must advance generation");
    assert!(
        slab.get(k1).is_none(),
        "stale slab key must not alias reused slot"
    );
    assert_eq!(*slab.get(k2).unwrap(), 2);

    let pool: Pool<Vec<usize>> = Pool::new();
    let p1 = pool.create_with(|v| v.push(10)).unwrap();
    assert!(pool.clear(p1));
    let p2 = pool.create_with(|v| v.push(20)).unwrap();
    assert_ne!(p1, p2, "reused pool slot must advance generation");
    assert!(
        pool.get(p1).is_none(),
        "stale pool key must not alias reused slot"
    );
    assert_eq!(pool.get(p2).unwrap()[0], 20);
}
