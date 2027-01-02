//! A counting global allocator and the criterion measurements that read it, for the
//! `html_parser` and `tokenizer_memory` benchmarks. It counts for the whole benchmark binary.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};

use criterion::measurement::{Measurement, ValueFormatter};
use criterion::Throughput;

/// Total allocation calls (monotonically increasing; never decremented).
static ALLOC_OPS: AtomicU64 = AtomicU64::new(0);
/// Total bytes allocated (including realloc growth; never decremented).
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
/// Bytes allocated and not freed yet.
static LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
/// Highest `LIVE_BYTES` since the last `AllocPeak::start`.
static PEAK_BYTES: AtomicU64 = AtomicU64::new(0);

fn grow_live(bytes: usize) {
    let live = LIVE_BYTES.fetch_add(bytes as u64, Ordering::Relaxed) + bytes as u64;
    PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
}

fn shrink_live(bytes: usize) {
    LIVE_BYTES.fetch_sub(bytes as u64, Ordering::Relaxed);
}

struct CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_OPS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        grow_live(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        shrink_live(layout.size());
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOC_OPS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        grow_live(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() {
            ALLOC_OPS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add((new_size - layout.size()) as u64, Ordering::Relaxed);
            grow_live(new_size - layout.size());
        } else {
            shrink_live(layout.size() - new_size);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

struct CountFormatter(&'static str);
impl ValueFormatter for CountFormatter {
    fn scale_values(&self, _typical: f64, _values: &mut [f64]) -> &'static str {
        self.0
    }
    fn scale_throughputs(&self, _typical: f64, _throughput: &Throughput, _values: &mut [f64]) -> &'static str {
        self.0
    }
    fn scale_for_machines(&self, _values: &mut [f64]) -> &'static str {
        self.0
    }
}

/// Allocation calls
pub struct AllocOps;
impl Measurement for AllocOps {
    type Intermediate = u64;
    type Value = u64;
    fn start(&self) -> u64 {
        ALLOC_OPS.load(Ordering::SeqCst)
    }
    fn end(&self, i: u64) -> u64 {
        ALLOC_OPS.load(Ordering::SeqCst).saturating_sub(i)
    }
    fn add(&self, a: &u64, b: &u64) -> u64 {
        a + b
    }
    fn zero(&self) -> u64 {
        0
    }
    fn to_f64(&self, v: &u64) -> f64 {
        *v as f64
    }
    fn formatter(&self) -> &dyn ValueFormatter {
        &CountFormatter("alloc-ops")
    }
}

/// Bytes allocated in total, freed or not
pub struct AllocBytes;
impl Measurement for AllocBytes {
    type Intermediate = u64;
    type Value = u64;
    fn start(&self) -> u64 {
        ALLOC_BYTES.load(Ordering::SeqCst)
    }
    fn end(&self, i: u64) -> u64 {
        ALLOC_BYTES.load(Ordering::SeqCst).saturating_sub(i)
    }
    fn add(&self, a: &u64, b: &u64) -> u64 {
        a + b
    }
    fn zero(&self) -> u64 {
        0
    }
    fn to_f64(&self, v: &u64) -> f64 {
        *v as f64
    }
    fn formatter(&self) -> &dyn ValueFormatter {
        &CountFormatter("alloc-bytes")
    }
}

/// The most bytes in use at once, above what was in use at the start. Only right for one
/// iteration at a time (`BatchSize::PerIteration`).
pub struct AllocPeak;
impl Measurement for AllocPeak {
    type Intermediate = u64;
    type Value = u64;
    fn start(&self) -> u64 {
        let live = LIVE_BYTES.load(Ordering::SeqCst);
        PEAK_BYTES.store(live, Ordering::SeqCst);
        live
    }
    fn end(&self, i: u64) -> u64 {
        PEAK_BYTES.load(Ordering::SeqCst).saturating_sub(i)
    }
    fn add(&self, a: &u64, b: &u64) -> u64 {
        a + b
    }
    fn zero(&self) -> u64 {
        0
    }
    fn to_f64(&self, v: &u64) -> f64 {
        *v as f64
    }
    fn formatter(&self) -> &dyn ValueFormatter {
        &CountFormatter("peak-bytes")
    }
}

/// Bytes still in use at the end, above what was in use at the start: what the routine returns.
/// Needs `iter_batched`, which drops the returned value after the measurement.
#[allow(dead_code)] // tokenizer_memory does not use it
pub struct AllocKept;
impl Measurement for AllocKept {
    type Intermediate = u64;
    type Value = u64;
    fn start(&self) -> u64 {
        LIVE_BYTES.load(Ordering::SeqCst)
    }
    fn end(&self, i: u64) -> u64 {
        LIVE_BYTES.load(Ordering::SeqCst).saturating_sub(i)
    }
    fn add(&self, a: &u64, b: &u64) -> u64 {
        a + b
    }
    fn zero(&self) -> u64 {
        0
    }
    fn to_f64(&self, v: &u64) -> f64 {
        *v as f64
    }
    fn formatter(&self) -> &dyn ValueFormatter {
        &CountFormatter("kept-bytes")
    }
}
