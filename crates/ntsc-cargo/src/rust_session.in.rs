// A pinned Rust future owns its inputs and any borrows into them. It advances
// only on resume, under an exclusive registry borrow; dropping the last
// Neutron handle drops suspended locals in normal Rust order.
const __NTSC_SESSION_TAG: &str = "ntsc:scoped-session:v1:__DEPENDENCY__";

#[derive(Clone, Default)]
pub(crate) struct __NtscExchange(std::sync::Arc<__NtscMailbox>);

#[derive(Default)]
struct __NtscMailbox {
    input: std::sync::atomic::AtomicI64,
    output: std::sync::Mutex<Option<i64>>,
}

impl __NtscExchange {
    pub(crate) fn input(&self) -> i64 {
        self.0.input.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) async fn yield_value(&self, value: i64) -> i64 {
        let mut first = true;
        std::future::poll_fn(|_| {
            if std::mem::take(&mut first) {
                *self.0.output.lock().unwrap() = Some(value);
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(self.input())
            }
        }).await
    }
}

struct __NtscSession {
    exchange: __NtscExchange,
    future: Option<std::pin::Pin<Box<dyn std::future::Future<Output = i64> + Send>>>,
}

#[allow(unsafe_code)]
fn __ntsc_with_session(handle: i64, f: impl FnOnce(&mut __NtscSession) -> i64) -> i64 {
    let ptr = unsafe { ntsc_shared_object_borrow_mut(handle, _ntsc_tag(__NTSC_SESSION_TAG)) };
    if ptr.is_null() {
        return unsafe { _ntsc_shared_mismatch(handle, __NTSC_SESSION_TAG, "Rust session") };
    }
    let _guard = _NtscObjectBorrow::Exclusive(handle);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(unsafe { &mut *ptr.cast() }))) {
        Ok(result) => result,
        Err(panic) => unsafe { _ntsc_panic_to_handle(panic) },
    }
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn __ntsc_session___DEPENDENCY___resume(handle: i64, input: i64) -> i64 {
    __ntsc_with_session(handle, |s| {
        let Some(mut future) = s.future.take() else {
            return unsafe { _ntsc_throw_text("Rust session already completed") };
        };
        s.exchange.0.input.store(input, std::sync::atomic::Ordering::Relaxed);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match future.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(value) => value,
            std::task::Poll::Pending => {
                let Some(yielded) = s.exchange.0.output.lock().unwrap().take() else {
                    return unsafe { _ntsc_throw_text("Rust session suspended outside session.yield_value()") };
                };
                s.future = Some(future);
                yielded
            }
        }
    })
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn __ntsc_session___DEPENDENCY___done(handle: i64) -> i64 {
    __ntsc_with_session(handle, |s| i64::from(s.future.is_none()))
}
