//! Non-yielding text measurement for the Luau GUI layout pass.
//! Uses the same real local-font backend as asynchronous TextService requests.
//! Cache entries contain only requests and two numbers, never loaded font data.

use crate::engine_services::{TextRequest, TextServiceBackend};
use std::{
    cell::{OnceCell, RefCell},
    collections::VecDeque,
    rc::Rc,
    sync::Arc,
};

const MAX_REQUEST: usize = 64 * 1024;
const MAX_CACHE_BYTES: usize = 512 * 1024;
const MAX_CACHE_ENTRIES: usize = 128;

#[derive(Default)]
struct Measurements {
    entries: VecDeque<(Box<[u8]>, [f64; 2])>,
    bytes: usize,
}

impl Measurements {
    const fn entry_bytes(key_len: usize) -> usize {
        key_len + std::mem::size_of::<[f64; 2]>()
    }

    fn get(&mut self, key: &[u8]) -> Option<[f64; 2]> {
        let index = self
            .entries
            .iter()
            .position(|(stored, _)| stored.as_ref() == key)?;
        let last = self.entries.len() - 1;
        if index == last {
            return Some(self.entries[last].1);
        }
        let entry = self.entries.remove(index)?;
        let value = entry.1;
        self.entries.push_back(entry);
        Some(value)
    }

    fn insert(&mut self, key: &[u8], value: [f64; 2]) {
        let size = Self::entry_bytes(key.len());
        if size > MAX_CACHE_BYTES {
            return;
        }
        if let Some(index) = self
            .entries
            .iter()
            .position(|(stored, _)| stored.as_ref() == key)
        {
            let (stored_key, _) = self.entries.remove(index).expect("checked index");
            self.entries.push_back((stored_key, value));
            return;
        }
        while self.entries.len() >= MAX_CACHE_ENTRIES || self.bytes + size > MAX_CACHE_BYTES {
            let Some((old, _)) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= Self::entry_bytes(old.len());
        }
        self.entries.push_back((Box::from(key), value));
        self.bytes += size;
        if self.entries.capacity() > 32
            && self.entries.capacity() > self.entries.len().saturating_mul(4)
        {
            self.entries
                .shrink_to(self.entries.len().saturating_mul(2).max(16));
        }
    }
}

/// One bounded measurement cache per runtime, shared with its synchronous
/// Actor work. The provider is also used by that runtime's async text queue.
pub(crate) struct Context {
    backend: Option<Arc<dyn TextServiceBackend>>,
    measurements: RefCell<Measurements>,
}

impl Context {
    pub(crate) fn new(backend: Option<Arc<dyn TextServiceBackend>>) -> Rc<Self> {
        Rc::new(Self {
            backend,
            measurements: RefCell::new(Measurements::default()),
        })
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Rc<Context>>> = const { RefCell::new(None) };
    static DEFAULT: OnceCell<Rc<Context>> = const { OnceCell::new() };
}

pub(crate) struct Scope(Option<Rc<Context>>);
impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.with(|current| {
            current.replace(self.0.take());
        });
    }
}

pub(crate) fn enter(context: &Rc<Context>) -> Scope {
    Scope(CURRENT.with(|current| current.replace(Some(context.clone()))))
}

fn lookup_cached(raw: &[u8]) -> Option<[f64; 2]> {
    let from_current = CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .map(|ctx| ctx.measurements.borrow_mut().get(raw))
    });
    match from_current {
        Some(result) => result,
        None => DEFAULT.with(|default| {
            default
                .get()
                .and_then(|ctx| ctx.measurements.borrow_mut().get(raw))
        }),
    }
}

pub(crate) fn measure(raw: &[u8]) -> Result<[f64; 2], String> {
    if raw.is_empty() || raw.len() > MAX_REQUEST {
        return Err("Invalid text measurement request".into());
    }
    if let Some(value) = lookup_cached(raw) {
        return Ok(value);
    }
    let payload = serde_json::from_slice(raw).map_err(|_| "Invalid text measurement request")?;
    let request = TextRequest::parse(&payload).map_err(str::to_owned)?;
    if !matches!(request, TextRequest::Bounds { .. }) {
        return Err("Text measurement requires a bounds request".into());
    }
    let context = CURRENT
        .with(|current| current.borrow().clone())
        .unwrap_or_else(|| {
            DEFAULT.with(|default| {
                default
                    .get_or_init(|| {
                        Context::new(Some(Arc::new(
                            crate::engine_services::local_text::LocalTextBackend::default(),
                        )))
                    })
                    .clone()
            })
        });
    let backend = context
        .backend
        .as_ref()
        .ok_or("A local font backend is not configured for this runtime")?;
    let value = backend.handle(&request)?;
    let [Some(width), Some(height)] = [value[0].as_f64(), value[1].as_f64()] else {
        return Err("Invalid measured text bounds".into());
    };
    let extent = [width, height];
    if extent
        .iter()
        .any(|v| !v.is_finite() || !(0.0..=4_194_304.0).contains(v))
    {
        return Err("Invalid measured text bounds".into());
    }
    context.measurements.borrow_mut().insert(raw, extent);
    Ok(extent)
}

#[cfg(not(feature = "rust-host"))]
#[repr(C)]
struct TextMeasureApi {
    version: u32,
    bounds: unsafe extern "C" fn(*const u8, usize, *mut f64, *mut u8, usize) -> i32,
}

#[allow(dead_code)]
unsafe extern "C" fn bounds(
    input: *const u8,
    len: usize,
    output: *mut f64,
    error: *mut u8,
    capacity: usize,
) -> i32 {
    // Pointers refer to caller-owned buffers live for this call. Never let a
    // Rust unwind cross the C ABI, or a Lua longjmp enter a Rust stack frame.
    let result = std::panic::catch_unwind(|| {
        if input.is_null() || output.is_null() || len == 0 || len > MAX_REQUEST {
            return Err("Invalid text measurement request".into());
        }
        measure(std::slice::from_raw_parts(input, len))
    })
    .unwrap_or_else(|_| Err("Local text measurement failed".into()));
    match result {
        Ok(value) => {
            std::ptr::copy_nonoverlapping(value.as_ptr(), output, 2);
            1
        }
        Err(reason) => {
            if !error.is_null() && capacity > 0 {
                let count = reason.len().min(capacity - 1);
                std::ptr::copy_nonoverlapping(reason.as_ptr(), error, count);
                *error.add(count) = 0;
            }
            0
        }
    }
}

#[cfg(not(feature = "rust-host"))]
static API: TextMeasureApi = TextMeasureApi { version: 1, bounds };
#[cfg(not(feature = "rust-host"))]
extern "C" {
    fn local_luau_set_rust_text_measure_api(api: *const TextMeasureApi) -> i32;
}

#[cfg(not(feature = "rust-host"))]
pub(crate) fn install() {
    // The immutable static callback table outlives all native VM instances.
    assert_eq!(
        unsafe { local_luau_set_rust_text_measure_api(&API) },
        1,
        "native text measurement ABI registration failed"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_is_bounded_and_promotes_recent_reads() {
        let mut cache = Measurements::default();
        for i in 0..MAX_CACHE_ENTRIES {
            cache.insert(i.to_string().as_bytes(), [i as f64, 10.0]);
        }
        assert_eq!(cache.get(b"0"), Some([0.0, 10.0]));
        cache.insert(b"new", [5.0, 6.0]);
        assert_eq!(cache.get(b"1"), None);
        assert_eq!(cache.get(b"0"), Some([0.0, 10.0]));
        for i in 0..100 {
            cache.insert(&vec![i; MAX_REQUEST], [1.0, 2.0]);
            assert!(cache.bytes <= MAX_CACHE_BYTES);
            assert!(cache.entries.len() <= MAX_CACHE_ENTRIES);
        }
        assert!(cache.entries.capacity() <= 32);
    }

    #[test]
    fn duplicate_key_updates_in_place_and_cache_hit_skips_backend() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountingBackend(AtomicUsize);
        impl TextServiceBackend for CountingBackend {
            fn handle(&self, _request: &TextRequest) -> Result<serde_json::Value, String> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(serde_json::json!([42.0, 18.0]))
            }
        }
        let mut cache = Measurements::default();
        cache.insert(b"same", [1.0, 2.0]);
        let initial_bytes = cache.bytes;
        cache.insert(b"same", [3.0, 4.0]);
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.bytes, initial_bytes);
        assert_eq!(cache.get(b"same"), Some([3.0, 4.0]));

        let calls = Arc::new(CountingBackend(AtomicUsize::new(0)));
        let ctx = Context::new(Some(calls.clone()));
        let _scope = enter(&ctx);
        let raw = br#"{"request_id":1,"kind":"bounds","text":"hi","size":14,"width":200,"font":{"family":"rbxasset://fonts/families/GothamSSm.json","weight":400,"style":0}}"#;
        assert_eq!(measure(raw).unwrap(), [42.0, 18.0]);
        assert_eq!(measure(raw).unwrap(), [42.0, 18.0]);
        assert_eq!(calls.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn ffi_rejects_bad_inputs_without_writing_results_or_overflowing_error() {
        let mut output = [-1.0; 2];
        let mut error = [255u8; 5];
        assert_eq!(
            unsafe {
                bounds(
                    std::ptr::null(),
                    1,
                    output.as_mut_ptr(),
                    error.as_mut_ptr(),
                    4,
                )
            },
            0
        );
        assert_eq!(output, [-1.0; 2]);
        assert_eq!(error[3], 0);
        assert_eq!(error[4], 255);
        assert_eq!(
            unsafe {
                bounds(
                    b"{".as_ptr(),
                    1,
                    output.as_mut_ptr(),
                    std::ptr::null_mut(),
                    0,
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                bounds(
                    b"{}".as_ptr(),
                    MAX_REQUEST + 1,
                    output.as_mut_ptr(),
                    std::ptr::null_mut(),
                    0,
                )
            },
            0
        );
    }
}
