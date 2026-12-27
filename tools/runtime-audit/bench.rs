use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::VecDeque,
    hint::black_box,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Instant,
};
struct Count;
static ALLOCS: AtomicU64 = AtomicU64::new(0);
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        unsafe { System.realloc(p, l, n) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static A: Count = Count;
fn old(device: Option<&str>, cached: &mut Option<String>) {
    let device = device.map(|d| d.trim().to_ascii_lowercase());
    if device == *cached {
        return;
    }
    *cached = device;
}
fn new(device: Option<&str>, cached: &mut Option<String>) {
    let device = device.map(str::trim);
    if match (device, cached.as_deref()) {
        (Some(name), Some(old)) => name.eq_ignore_ascii_case(old),
        (None, None) => true,
        _ => false,
    } {
        return;
    }
    *cached = device.map(str::to_ascii_lowercase);
}
fn split(src: &[u8], left: &mut [u8], right: &mut [u8], w: usize, h: usize) {
    let row = w * 4;
    let stride = row * 2;
    for y in 0..h {
        let s = y * stride;
        let d = y * row;
        left[d..d + row].copy_from_slice(&src[s..s + row]);
        right[d..d + row].copy_from_slice(&src[s + row..s + 2 * row]);
    }
}
// Standalone model of the new bounded, uniquely-owned eye-buffer pool.
#[derive(Default)]
struct Pool(Mutex<Vec<Vec<u8>>>);
struct Eye(Vec<u8>, Arc<Pool>);
impl Pool {
    fn acquire(self: &Arc<Self>) -> Eye {
        Eye(
            self.0
                .try_lock()
                .ok()
                .and_then(|mut free| free.pop())
                .unwrap_or_default(),
            Arc::clone(self),
        )
    }
}
impl Drop for Eye {
    fn drop(&mut self) {
        if !self.0.is_empty()
            && let Ok(mut free) = self.1.0.try_lock()
            && free.len() < 2
        {
            free.push(std::mem::take(&mut self.0));
        }
    }
}
fn main() {
    for (name, f) in [
        ("old", old as fn(Option<&str>, &mut Option<String>)),
        ("new", new),
    ] {
        let mut cache = Some("pico 4 ultra".to_owned());
        let t = Instant::now();
        let a = ALLOCS.load(Relaxed);
        for _ in 0..1_000_000 {
            f(black_box(Some(" PICO 4 Ultra ")), black_box(&mut cache));
        }
        let d = t.elapsed();
        let alloc = ALLOCS.load(Relaxed) - a;
        println!(
            "name_{name}: {alloc} alloc/realloc, {:.2}ns/op",
            d.as_nanos() as f64 / 1e6
        );
    }
    let mut cache = None;
    for v in [
        None,
        Some(" pIcO 4 Ultra\t"),
        Some("PICO 4 ULTRA"),
        Some("a9210"),
        Some("ßA"),
        Some("ßa"),
        None,
    ] {
        let mut old_cache = cache.clone();
        old(v, &mut old_cache);
        new(v, &mut cache);
        assert_eq!(old_cache, cache);
    }
    let logs: VecDeque<String> = (0..250)
        .map(|i| format!("{i:03}: sample log line {}", "x".repeat(110)))
        .collect();
    let a = ALLOCS.load(Relaxed);
    let t = Instant::now();
    for _ in 0..1000 {
        black_box(black_box(&logs).clone());
    }
    let d = t.elapsed();
    let n = ALLOCS.load(Relaxed) - a;
    println!(
        "synthetic 250-entry log snapshot: {n} allocations/1000 clones, {:.1}us/clone",
        d.as_micros() as f64 / 1000.0
    );
    let shared = Arc::new(logs);
    let a = ALLOCS.load(Relaxed);
    let t = Instant::now();
    for _ in 0..1000 {
        black_box(black_box(&shared).clone());
    }
    let d = t.elapsed();
    let n = ALLOCS.load(Relaxed) - a;
    println!(
        "Arc/COW 250-entry log snapshot: {n} allocations/1000 clones, {:.3}us/clone",
        d.as_nanos() as f64 / 1e6
    );
    let w = 2160;
    let h = 2160;
    let size = w * h * 4;
    let data = vec![23u8; size * 2];
    let mut left = vec![0u8; size];
    let mut right = vec![0u8; size];
    split(&data, &mut left, &mut right, w, h);
    let pool = Arc::new(Pool::default());
    {
        let mut l = pool.acquire();
        let mut r = pool.acquire();
        l.0.resize(size, 0);
        r.0.resize(size, 0);
        split(&data, &mut l.0, &mut r.0, w, h);
    }
    for mode in [
        "fresh",
        "direct-reuse",
        "owned-pool",
        "fresh",
        "direct-reuse",
        "owned-pool",
    ] {
        let t = Instant::now();
        let a = ALLOCS.load(Relaxed);
        for _ in 0..12 {
            match mode {
                "direct-reuse" => {
                    split(black_box(&data), &mut left, &mut right, w, h);
                    black_box((&left, &right));
                }
                "owned-pool" => {
                    let mut l = pool.acquire();
                    let mut r = pool.acquire();
                    l.0.resize(size, 0);
                    r.0.resize(size, 0);
                    split(black_box(&data), &mut l.0, &mut r.0, w, h);
                    black_box((&l.0, &r.0));
                }
                _ => {
                    let mut l = Vec::new();
                    let mut r = Vec::new();
                    l.resize(size, 0);
                    r.resize(size, 0);
                    split(black_box(&data), &mut l, &mut r, w, h);
                    black_box((&l, &r));
                }
            }
        }
        let d = t.elapsed();
        let n = ALLOCS.load(Relaxed) - a;
        println!(
            "SHM rgba rows, mode={mode}, {n} alloc/realloc over 12 stereo frames, {:.3}ms/frame",
            d.as_secs_f64() * 1000. / 12.
        );
    }
}
