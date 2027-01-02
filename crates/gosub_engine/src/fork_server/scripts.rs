//! Page scripts in a resident renderer.
//!
//! The renderer has one thread and may not start another, so no watchdog can end a
//! script from outside as the in-process script thread does. The bound is the process's
//! own alarm instead (`gosub_sandbox::arm_soft_deadline`): when a script's time is up its
//! handler asks the engine to end the script, and if that has not happened a moment
//! later the alarm ends the renderer, as it does for a render that never finishes.

use crate::engine::script::{self, unavailable, ScriptLimits};
use crate::engine::PageScripts;
use crate::fork_server::protocol::{
    clip_script_text, ScriptReport, ScriptSettings, MAX_SCRIPT_REPORTS, MAX_SCRIPT_TEXT,
};
use crate::net::resource_loader::ResourceLoader;
use crate::net::types::ResourceKind;
use gosub_html5::parser::ScriptSource;
use gosub_interface::script::{FetchedScript, ScriptError, ScriptTerminator};
use gosub_script_thread::{HostFactory, ScriptAlarm};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a script that was asked to stop has before the renderer ends itself.
const GRACE: Duration = Duration::from_secs(2);

/// The most a document's script heap may be, whatever the tab's setting: a renderer's
/// memory limit covers the page as well, and a heap that runs into it takes the process
/// down instead of the script.
const MAX_HEAP_BYTES: u64 = crate::fork_server::client::RENDERER_DATA_LIMIT / 4;

/// Reports kept below the wire's limit, so the closing notice and a result still fit.
const MAX_KEPT_REPORTS: usize = MAX_SCRIPT_REPORTS - 2;

/// How to end the script that is running, for [`expired`]. Only set while one runs.
static RUNNING: Mutex<Option<ScriptTerminator>> = Mutex::new(None);

/// The alarm's handler: runs in the middle of the script it is about. `try_lock`, since
/// it must not wait for anything; `RUNNING` is only locked while no alarm is armed.
///
/// Asking V8 to end a script is made for another thread, not for a signal handler on the
/// thread that runs it: V8 takes a lock for it. Should the script hold that lock at this
/// very moment the handler never returns, and the alarm's second expiry ends the renderer
/// - which is all it could do without the handler.
fn expired() {
    if let Some(running) = RUNNING.try_lock() {
        if let Some(terminator) = running.as_ref() {
            terminator.terminate();
        }
    }
}

/// What the scripts of a request reported, until it is sent.
#[derive(Default)]
pub(super) struct Reports(Vec<ScriptReport>);

impl Reports {
    /// Keeps `report`, up to what one exchange carries; says once that more was dropped.
    fn push(&mut self, report: ScriptReport) {
        match self.0.len() {
            n if n < MAX_KEPT_REPORTS => self.0.push(report),
            MAX_KEPT_REPORTS => self.0.push(ScriptReport::Console {
                level: gosub_interface::script::ConsoleLevel::Warn.into(),
                text: "more script output of this page was dropped".to_owned(),
                origin: String::new(),
            }),
            _ => {}
        }
    }

    /// The answer of a script the broker sent. Not through [`Self::push`]: it is what the
    /// request was for.
    pub(super) fn answer(&mut self, result: Result<serde_json::Value, ScriptError>) {
        self.0.push(match result.map(|value| value.to_string()) {
            Ok(json) if json.len() <= MAX_SCRIPT_TEXT => ScriptReport::Result { json },
            Ok(_) => error(&unavailable("the script's value is too large to report")),
            Err(e) => error(&e),
        });
    }

    pub(super) fn take(&mut self) -> Vec<ScriptReport> {
        std::mem::take(&mut self.0)
    }
}

fn error(error: &ScriptError) -> ScriptReport {
    ScriptReport::Error {
        message: clip_script_text(error.message.clone()),
        line: error.line,
        column: error.column,
    }
}

/// When the request being served runs out. The time its scripts take is theirs: what the
/// renderer does itself is held to `ends`, which moves on with each script, up to `at_last`.
pub(super) struct Deadlines {
    ends: Instant,
    at_last: Instant,
    script_started: Option<Instant>,
}

impl Deadlines {
    /// A request that began at `now` and may take `own` besides its scripts, and `in_all` with
    /// them.
    pub(super) fn new(now: Instant, own: Duration, in_all: Duration) -> Self {
        Self {
            ends: now + own,
            at_last: now + in_all,
            script_started: None,
        }
    }

    fn script_starts(&mut self, now: Instant) -> Duration {
        self.script_started = Some(now);
        self.at_last.saturating_duration_since(now)
    }

    /// What is left for the rest of the request.
    fn script_stopped(&mut self, now: Instant) -> Duration {
        if let Some(started) = self.script_started.take() {
            self.ends = (self.ends + now.saturating_duration_since(started)).min(self.at_last);
        }
        self.ends.saturating_duration_since(now)
    }
}

/// The bound on a script in this process: its own alarm, which for the rest of the request is
/// the request's deadline.
struct RendererAlarm {
    deadlines: Arc<Mutex<Deadlines>>,
}

impl ScriptAlarm for RendererAlarm {
    fn start(&self, limit: Duration, terminator: &ScriptTerminator) {
        *RUNNING.lock() = Some(terminator.clone());
        let left = self.deadlines.lock().script_starts(Instant::now());
        if gosub_sandbox::arm_soft_deadline(limit.min(left), GRACE, expired).is_err() {
            gosub_sandbox::exit_now(1);
        }
    }

    fn stop(&self) {
        let left = self.deadlines.lock().script_stopped(Instant::now());
        if gosub_sandbox::arm_deadline(left.max(Duration::from_millis(1))).is_err() {
            gosub_sandbox::exit_now(1);
        }
        *RUNNING.lock() = None;
    }
}

/// What the scripts of a document run with in this renderer. They report to `reports`, and
/// none runs past the last of `deadlines`.
pub(super) fn page_scripts<C: crate::html::RenderConfiguration>(
    settings: ScriptSettings,
    loader: Arc<dyn ResourceLoader>,
    reports: &Arc<Mutex<Reports>>,
    deadlines: &Arc<Mutex<Deadlines>>,
) -> PageScripts {
    let limits = ScriptLimits {
        heap_bytes: settings.heap_limit_bytes.min(MAX_HEAP_BYTES) as usize,
        single_threaded: true,
    };
    let origin = Arc::new(Mutex::new(String::new()));
    let (console, console_origin) = (Arc::clone(reports), Arc::clone(&origin));
    let host: HostFactory = Box::new(move || {
        // the renderer is not told the zone's user agent or languages (JS-14)
        let navigator = script::Navigator::new(crate::net::default_user_agent(None), None);
        script::page_host::<C>(
            limits,
            &navigator,
            Arc::new(move |level, text| {
                let origin = clip_script_text(console_origin.lock().clone());
                console.lock().push(ScriptReport::Console {
                    level: level.into(),
                    text: clip_script_text(text),
                    origin,
                });
            }),
            // the renderer keeps no storage (JS-14)
            None,
            // what its scripts ask of the tab does not leave the renderer yet (JS-14)
            None,
        )
    });
    let errors = Arc::clone(reports);
    PageScripts {
        host,
        limit: Duration::from_millis(settings.max_run_ms),
        origin,
        alarm: Box::new(RendererAlarm {
            deadlines: Arc::clone(deadlines),
        }),
        on_error: Arc::new(move |e| errors.lock().push(error(e))),
        sources: Arc::new(LoaderScripts(loader)),
    }
}

/// External scripts for a parse in this renderer: fetched through the broker, like the
/// page's stylesheets.
#[derive(Debug)]
struct LoaderScripts(Arc<dyn ResourceLoader>);

impl ScriptSource for LoaderScripts {
    fn fetch_blocking(&self, url: &str) -> Option<FetchedScript> {
        let fetched = self.0.fetch(url, ResourceKind::Script { blocking: true })?;

        Some(crate::engine::resource_pipeline::html::fetched_script(&fetched))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A script's time is not taken from what the request has for its own work, and no request
    /// outlasts its last deadline.
    #[test]
    fn a_script_does_not_use_up_the_requests_own_time() {
        let secs = Duration::from_secs;
        let start = Instant::now();
        let mut deadlines = Deadlines::new(start, secs(5), secs(20));
        assert_eq!(deadlines.script_stopped(start + secs(1)), secs(4), "none started");

        assert_eq!(deadlines.script_starts(start + secs(1)), secs(19));
        assert_eq!(deadlines.script_stopped(start + secs(11)), secs(4));
        assert_eq!(deadlines.script_stopped(start + secs(12)), secs(3));

        assert_eq!(deadlines.script_starts(start + secs(12)), secs(8));
        assert_eq!(deadlines.script_stopped(start + secs(19)), secs(1));
    }
}
