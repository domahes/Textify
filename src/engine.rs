//! Runs capture independently of any visible window. A new request replaces
//! the waiting request and invalidates any older result.

use std::io;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::WindowFromPoint;

use crate::capture::{read_capture, Capture};
use crate::config::Config;
use crate::win32;

pub(crate) struct CaptureRequest {
    pub point: POINT,
    pub config: Config,
    pub menu: bool,
    target: isize,
}

impl CaptureRequest {
    pub fn new(point: POINT, config: Config, menu: bool) -> Self {
        Self { point, config, menu, target: target_at(point) }
    }

    fn target_is_current(&self) -> bool {
        self.target == target_at(self.point)
    }
}

fn target_at(point: POINT) -> isize {
    let window = unsafe { WindowFromPoint(point) };
    win32::hwnd_to_isize(win32::get_root(window))
}

pub(crate) struct CaptureResponse {
    pub request: CaptureRequest,
    pub capture: Option<Capture>,
}

#[derive(Default)]
struct State {
    sequence: u64,
    pending: Option<CaptureRequest>,
    completed: Option<CaptureResponse>,
    stopped: bool,
}

pub(crate) struct CaptureEngine {
    state: Arc<Mutex<State>>,
    wake: SyncSender<()>,
}

impl CaptureEngine {
    pub fn start(notify: impl Fn() + Send + 'static) -> io::Result<Self> {
        Self::run(
            |request| read_capture(request.point, request.config.retrieval, request.menu),
            notify,
        )
    }

    fn run(
        read: impl Fn(&CaptureRequest) -> Option<Capture> + Send + 'static,
        notify: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let state = Arc::new(Mutex::new(State::default()));
        let worker = Arc::clone(&state);
        let (wake, receive) = mpsc::sync_channel(1);
        thread::Builder::new().name("textify-rs-capture".into()).spawn(move || {
            while receive.recv().is_ok() {
                let (sequence, pending) = {
                    let mut state = worker.lock().unwrap();
                    (state.sequence, state.pending.take())
                };
                let Some(request) = pending.filter(CaptureRequest::target_is_current) else {
                    continue;
                };
                let capture = read(&request);
                if !request.target_is_current() {
                    continue;
                }
                let mut state = worker.lock().unwrap();
                if !state.stopped && state.sequence == sequence {
                    state.completed = Some(CaptureResponse { request, capture });
                    notify();
                }
            }
        })?;
        Ok(Self { state, wake })
    }

    pub fn submit(&self, request: CaptureRequest) {
        {
            let mut state = self.state.lock().unwrap();
            state.sequence = state.sequence.wrapping_add(1);
            state.pending = Some(request);
            state.completed = None;
        }
        // A queued wake is enough to pick up the latest pending request.
        let _ = self.wake.try_send(());
    }

    pub fn take_result(&self) -> Option<CaptureResponse> {
        self.state.lock().unwrap().completed.take()
    }
}

impl Drop for CaptureEngine {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap();
        state.stopped = true;
        state.pending = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn publishes_only_the_latest_request_when_a_provider_is_busy() {
        let (started, first_started) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let (completed, notified) = mpsc::channel();
        let limit = Duration::from_secs(2);
        let engine = CaptureEngine::run(
            move |request| {
                if request.point.x == 1 {
                    started.send(()).unwrap();
                    resume.recv_timeout(limit).unwrap();
                }
                None
            },
            move || { let _ = completed.send(()); },
        ).unwrap();
        // Outside the virtual desktop, so changes in focus do not change the target.
        let request = |x| CaptureRequest::new(POINT { x, y: i32::MAX }, Config::default(), false);
        engine.submit(request(1));
        first_started.recv_timeout(limit).unwrap();
        engine.submit(request(2));
        engine.submit(request(3));
        release.send(()).unwrap();
        notified.recv_timeout(limit).unwrap();
        assert_eq!(engine.take_result().unwrap().request.point.x, 3);
        assert!(notified.try_recv().is_err());
    }
}
