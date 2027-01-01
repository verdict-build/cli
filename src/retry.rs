//! The one retry policy for requests to Verdict, and the words for a network error.
//!
//! A request that is safe to repeat runs again after a network error, or when the service is busy.
//! The waits grow and have a random part, so that many clients do not come back at the same moment.

use std::hash::{BuildHasher, Hasher};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The time in which a request can start again, from its first failure.
const WINDOW: Duration = Duration::from_secs(60);
const FIRST_WAIT: Duration = Duration::from_millis(500);
const LONGEST_WAIT: Duration = Duration::from_secs(10);
/// An upload can take longer than the window before it fails. It always gets this many tries.
const UPLOAD_TRIES: u32 = 3;

/// The start of each error for a request that did not reach Verdict.
const UNREACHABLE: &str = "Could not reach Verdict";

/// The start of the error for an answer that stopped before its end.
const BROKEN: &str = "The connection to Verdict broke";

/// The error when the user stops the command during a wait.
pub const STOPPED: &str = "Benchmark cancelled (Ctrl-C).";

/// True for a network error between this computer and Verdict, also inside a longer text.
pub fn is_network_error(message: &str) -> bool {
    message.contains(UNREACHABLE) || message.contains(BROKEN)
}

/// The next step after a request that Verdict can have done, although it gave no good answer.
const CHECK_FIRST: &str = "Verdict can have the request, so check that before you try again.";

/// True when Verdict answered that it is busy or that it failed, after the last try.
pub fn is_service_error(message: &str) -> bool {
    !is_network_error(message) && message.contains("Could not ") && message.contains(" Tried ")
}

/// True when the same command can pass later, and to start it again does no harm.
///
/// A start of a run without an answer does no harm: a run that gets no files does not start and
/// costs nothing. When the run has its files, a second command starts and bills a second run.
pub fn can_retry(message: &str) -> bool {
    let run_exists = [
        "The upload for run",
        "The run continues",
        "The run is finished.",
    ];
    message.contains("interrupted by an infrastructure issue")
        || (is_network_error(message) || is_service_error(message))
            && !message.contains(CHECK_FIRST)
            && !run_exists.iter().any(|text| message.contains(text))
}

/// The error for a long answer, such as a log, that stopped before its end.
pub fn broken_download(error: &io::Error) -> String {
    format!(
        "{BROKEN} during the download: {}. Run the command again.",
        io_reason(error)
    )
}

/// True when `main` permits the line that says why a command waits.
static SHOW_WAITS: AtomicBool = AtomicBool::new(false);

/// Print one line on stderr when a request must wait. Off by default, so `verdict mcp` prints nothing.
pub fn show_waits(on: bool) {
    SHOW_WAITS.store(on, Ordering::Relaxed);
}

/// Why one try of a request failed.
pub enum Failure {
    /// The request itself is wrong, or the service refused it. The text is complete.
    Final(String),
    /// No connection, or no complete answer.
    Network {
        reason: String,
        /// The service can have the request, although no answer came.
        sent: bool,
    },
    /// The service is busy or not available for a short time.
    Busy {
        /// The text of the service, if it gave one.
        message: Option<String>,
        code: u16,
        retry_after: Option<Duration>,
    },
}

/// True when a second copy of the request does no harm.
///
/// - Reads and deletes do not depend on the number of requests.
/// - An upload writes the same bytes to the same place.
/// - `POST /v1/jobs` has an idempotency key: the service gives the same run again.
/// - A second cancel changes nothing. A second sign-in code replaces a code that nobody saw, and
///   the service gives the token of a sign-in one time only.
/// - A change of the label or the group of a run writes the same text again. To rename a group a
///   second time gives an error, because the old name is gone, so that runs one time.
///
/// Each other POST can make a second token, share link or checkout, so it runs one time.
pub fn is_repeatable(method: &str, path: &str) -> bool {
    match method {
        "GET" | "PUT" | "DELETE" => true,
        "PATCH" => path.starts_with("/v1/jobs/"),
        "POST" => {
            matches!(
                path,
                "/v1/jobs" | "/v1/auth/device/start" | "/v1/auth/device/poll"
            ) || (path.starts_with("/v1/jobs/")
                && (path.ends_with("/cancel") || path.ends_with("/bundle/complete")))
        }
        _ => false,
    }
}

/// What the request does, for the words "Could not reach Verdict to ...".
fn purpose(method: &str, path: &str) -> &'static str {
    let path = path.split('?').next().unwrap_or(path);
    let is = |part: &str| path.contains(part);
    match method {
        "PUT" => "upload the code",
        "POST" if is("/bundle/complete") => "upload the code",
        "POST" if path == "/v1/jobs" => "start the run",
        "POST" if is("/cancel") => "cancel the run",
        "POST" if is("/shares") => "create the share link",
        "DELETE" if is("/shares") => "remove the share link",
        "POST" if is("/tokens") => "create the token",
        "DELETE" if is("/tokens") => "revoke the token",
        "POST" if is("/billing/") => "open the checkout",
        "PATCH" if path == "/v1/groups" => "rename the group",
        "PATCH" => "change the label or the group",
        "POST" if is("/auth/logout") => "sign you out",
        "POST" if is("/auth/") => "sign you in",
        _ if path == "/v1/groups" => "list the groups",
        _ if path == "/v1/compare" => "compare the runs",
        _ if is("/shares") => "read the share links",
        _ if is("/tokens") => "read the tokens",
        _ if is("logs") => "read the log",
        _ if is("/artifacts") => "get the files of the run",
        _ if is("/receipts") => "read the report",
        _ if path == "/v1/jobs" => "list the runs",
        _ if is("/jobs/") => "read the run",
        _ if is("/plans") => "read the plans",
        _ if is("/billing") || is("/usage") => "read your credits",
        _ if is("/me") => "read your account",
        _ => "get the data",
    }
}

/// The reason of a network error in plain words, without the text of a library.
pub fn io_reason(error: &io::Error) -> String {
    use io::ErrorKind as Kind;
    let text = error.to_string().to_ascii_lowercase();
    if text.contains("certificate") || text.contains("tls") || text.contains("handshake") {
        return "the secure connection (TLS) failed".into();
    }
    match error.kind() {
        Kind::TimedOut | Kind::WouldBlock => "the request timed out",
        Kind::ConnectionRefused => "the connection was refused",
        Kind::ConnectionReset
        | Kind::ConnectionAborted
        | Kind::BrokenPipe
        | Kind::NotConnected
        | Kind::UnexpectedEof => "the connection closed before the full answer came",
        Kind::NetworkUnreachable | Kind::HostUnreachable | Kind::NetworkDown => {
            "there is no network connection"
        }
        _ if text.contains("timed out") => "the request timed out",
        _ => "the connection failed",
    }
    .into()
}

/// The reason of a transport error, and if the request can have reached the service.
pub fn transport_reason(error: &ureq::Transport) -> (String, bool) {
    use ureq::ErrorKind as Kind;
    let sent = !matches!(
        error.kind(),
        Kind::Dns | Kind::ConnectionFailed | Kind::ProxyConnect | Kind::ProxyUnauthorized
    );
    let reason = match error.kind() {
        Kind::Dns => "its address was not found (DNS)".to_string(),
        Kind::ProxyConnect | Kind::ProxyUnauthorized => "the proxy refused the connection".into(),
        Kind::BadStatus | Kind::BadHeader | Kind::TooManyRedirects => {
            "the answer did not come from Verdict".into()
        }
        _ => {
            let text = error.to_string().to_ascii_lowercase();
            let mut source = std::error::Error::source(error);
            let mut found = None;
            while let Some(cause) = source {
                found = cause.downcast_ref::<io::Error>().or(found);
                source = cause.source();
            }
            match found {
                _ if text.contains("certificate") || text.contains("tls") => {
                    "the secure connection (TLS) failed".into()
                }
                Some(cause) => io_reason(cause),
                None => "the connection failed".into(),
            }
        }
    };
    (reason, sent)
}

/// A line that waits for a live view, which prints it at a good place.
pub type HeldLine = Arc<Mutex<Option<String>>>;

/// How one client repeats its requests.
#[derive(Clone, Debug)]
pub struct Retry {
    /// `None`: each request runs one time.
    window: Option<Duration>,
    first_wait: Duration,
    /// The signals of the user, and the number that stops a wait.
    stop: Option<(Arc<AtomicUsize>, usize)>,
    held: Option<HeldLine>,
    /// One line is enough for one interruption, also when some uploads run at the same time.
    told: Arc<AtomicBool>,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            window: Some(WINDOW),
            first_wait: FIRST_WAIT,
            stop: None,
            held: None,
            told: Arc::default(),
        }
    }
}

impl Retry {
    pub fn never() -> Self {
        Self {
            window: None,
            ..Self::default()
        }
    }

    pub fn stopped_by(mut self, signals: Arc<AtomicUsize>, count: usize) -> Self {
        self.stop = Some((signals, count));
        self
    }

    pub fn hold_line(mut self, line: HeldLine) -> Self {
        self.held = Some(line);
        self
    }

    #[cfg(test)]
    pub fn fast(window: Duration) -> Self {
        Self {
            window: Some(window),
            first_wait: Duration::from_millis(5),
            ..Self::default()
        }
    }

    /// Run a request, and run it again while the policy permits it.
    pub fn run<T>(
        &self,
        method: &str,
        path: &str,
        mut request: impl FnMut() -> Result<T, Failure>,
    ) -> Result<T, String> {
        let window = self.window.filter(|_| is_repeatable(method, path));
        let started = Instant::now();
        let mut first_failure = None;
        let mut tries = 0u32;
        loop {
            tries += 1;
            let failure = match request() {
                Ok(answer) => {
                    self.told.store(false, Ordering::Relaxed);
                    return Ok(answer);
                }
                Err(Failure::Final(message)) => return Err(message),
                Err(failure) => failure,
            };
            let now = Instant::now();
            let failed_at = *first_failure.get_or_insert(now);
            let asked = match &failure {
                Failure::Busy { retry_after, .. } => *retry_after,
                _ => None,
            };
            let wait = self.wait_after(tries).max(asked.unwrap_or_default());
            let again = window.is_some_and(|window| {
                now + wait <= failed_at + window
                    || (method == "PUT" && tries < UPLOAD_TRIES && asked.is_none())
            });
            if !again {
                return Err(final_text(
                    method,
                    path,
                    &failure,
                    tries,
                    started.elapsed(),
                    asked,
                ));
            }
            if !self.told.swap(true, Ordering::Relaxed) {
                self.tell(&failure);
            }
            if self.sleep(wait) {
                return Err(STOPPED.into());
            }
        }
    }

    /// The wait after a number of tries: 0.5, 1, 2, 4, 8 and then 10 seconds, minus up to a quarter.
    fn wait_after(&self, tries: u32) -> Duration {
        let full = self
            .first_wait
            .saturating_mul(1 << (tries - 1).min(10))
            .min(LONGEST_WAIT);
        // Each `RandomState` has new random keys.
        let random = std::hash::RandomState::new().build_hasher().finish();
        full.mul_f64(1.0 - (random % 1000) as f64 / 4000.0)
    }

    fn tell(&self, failure: &Failure) {
        if !SHOW_WAITS.load(Ordering::Relaxed) {
            return;
        }
        let why = match failure {
            Failure::Network { reason, .. } => format!("{UNREACHABLE}: {reason}"),
            _ => "Verdict is busy".to_string(),
        };
        let line = format!("▸ Waiting     {why}. Trying again for about a minute...");
        match &self.held {
            Some(held) => *held.lock().unwrap_or_else(|e| e.into_inner()) = Some(line),
            None => {
                // A progress line without an end can be on the screen.
                if io::IsTerminal::is_terminal(&io::stderr()) {
                    crate::errp!("\r\x1b[2K");
                }
                crate::errln!("{line}");
            }
        }
    }

    /// Wait. Returns true when the user stopped the command.
    fn sleep(&self, wait: Duration) -> bool {
        let end = Instant::now() + wait;
        loop {
            if let Some((signals, count)) = &self.stop
                && signals.load(Ordering::SeqCst) >= *count
            {
                return true;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
    }
}

fn final_text(
    method: &str,
    path: &str,
    failure: &Failure,
    tries: u32,
    spent: Duration,
    asked: Option<Duration>,
) -> String {
    let purpose = purpose(method, path);
    let seconds = spent.as_secs().max(1);
    let unit = if seconds == 1 { "second" } else { "seconds" };
    let tried = if tries == 1 {
        "Tried one time.".to_string()
    } else {
        format!("Tried {tries} times in {seconds} {unit}.")
    };
    let later = match asked {
        Some(wait) => format!("Try again in {} seconds.", wait.as_secs().max(1)),
        None => "Try again in a few minutes.".to_string(),
    };
    match failure {
        Failure::Final(message) => message.clone(),
        Failure::Network { reason, sent } => {
            let next = if *sent && !is_repeatable(method, path) {
                CHECK_FIRST
            } else if reason.contains("TLS") {
                "Check the clock of this computer, and any proxy or VPN. Then try again."
            } else {
                "Check your network connection, and any firewall or VPN. Then try again."
            };
            format!("{UNREACHABLE} to {purpose}: {reason}. {tried} {next}")
        }
        // Verdict refuses a request before it does anything when there are too many (429).
        Failure::Busy { code, message, .. } if *code != 429 && !is_repeatable(method, path) => {
            let message = message.as_deref().unwrap_or("Verdict failed.");
            format!("Could not {purpose}: {message} {tried} {CHECK_FIRST}")
        }
        Failure::Busy {
            message: Some(message),
            ..
        } => format!("Could not {purpose}: {message} {tried} {later}"),
        Failure::Busy { code, .. } => format!(
            "{UNREACHABLE} to {purpose}: the service is not available at the moment (HTTP {code}). {tried} {later}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn network(sent: bool) -> Failure {
        Failure::Network {
            reason: "the connection was refused".into(),
            sent,
        }
    }

    fn busy(message: Option<&str>, retry_after: Option<u64>) -> Failure {
        Failure::Busy {
            message: message.map(String::from),
            code: 503,
            retry_after: retry_after.map(Duration::from_secs),
        }
    }

    /// Run a request that always fails. Returns the error and the number of tries.
    fn fail(retry: &Retry, method: &str, path: &str, failure: fn() -> Failure) -> (String, u32) {
        let mut tries = 0;
        let error = retry
            .run::<()>(method, path, || {
                tries += 1;
                Err(failure())
            })
            .unwrap_err();
        (error, tries)
    }

    #[test]
    fn the_waits_grow_and_fill_about_one_minute() {
        let retry = Retry::default();
        let waits: Vec<f64> = (1..=9).map(|n| retry.wait_after(n).as_secs_f64()).collect();
        for (wait, full) in waits
            .iter()
            .zip([0.5, 1.0, 2.0, 4.0, 8.0, 10.0, 10.0, 10.0, 10.0])
        {
            assert!(*wait <= full && *wait >= full * 0.74, "{waits:?}");
        }
        let total: f64 = waits.iter().sum();
        assert!((40.0..=60.0).contains(&total), "{total}");
        assert!((0..20).any(|_| retry.wait_after(1) != retry.wait_after(1)));
    }

    #[test]
    fn only_a_request_that_is_safe_runs_again() {
        for (method, path) in [
            ("GET", "/v1/me"),
            ("PUT", "/v1/jobs/run_1/bundle/parts/0"),
            ("DELETE", "/v1/tokens/1"),
            ("POST", "/v1/jobs"),
            ("POST", "/v1/jobs/run_1/cancel"),
            ("POST", "/v1/jobs/cancel"),
            ("POST", "/v1/jobs/run_1/bundle/complete"),
        ] {
            let retry = Retry::fast(Duration::from_millis(60));
            let (error, tries) = fail(&retry, method, path, || network(true));
            assert!(tries > 2, "{method} {path}: {tries}");
            assert!(error.contains(&format!("Tried {tries} times in 1 second.")));
            assert!(!error.contains("can have the request"), "{error}");
        }
        for path in [
            "/v1/tokens",
            "/v1/receipts/run_1/shares",
            "/v1/billing/checkout",
            "/v1/auth/logout",
        ] {
            let (error, tries) = fail(&Retry::default(), "POST", path, || network(true));
            assert_eq!(tries, 1, "{path}");
            assert!(error.contains("Tried one time."), "{error}");
            assert!(error.contains("Verdict can have the request"), "{error}");
            let (error, _) = fail(&Retry::default(), "POST", path, || network(false));
            assert!(!error.contains("can have the request"), "{error}");
        }
        assert_eq!(
            fail(&Retry::never(), "GET", "/v1/me", || network(true)).1,
            1
        );
    }

    #[test]
    fn the_last_error_says_what_failed_and_why() {
        let retry = Retry::fast(Duration::from_millis(30));
        let (error, _) = fail(&retry, "POST", "/v1/jobs", || network(false));
        assert!(
            error.starts_with(
                "Could not reach Verdict to start the run: the connection was refused. Tried "
            ),
            "{error}"
        );
        assert!(is_network_error(&error));
        let (error, _) = fail(&retry, "PUT", "/v1/jobs/run_1/bundle", || busy(None, None));
        assert!(error.contains("to upload the code: the service is not available"));
        assert!(is_network_error(&error));
        // The service answered, so this is not a network error.
        let text = || busy(Some("Too many requests."), None);
        let (error, _) = fail(&retry, "GET", "/v1/me", text);
        assert!(error.starts_with("Could not read your account: Too many requests. Tried "));
        assert!(!is_network_error(&error));
        assert!(is_service_error(&error) && can_retry(&error));
        // The token can exist, so a second command is not safe.
        let (error, tries) = fail(&retry, "POST", "/v1/tokens", text);
        assert_eq!(
            (error.as_str(), tries),
            (
                "Could not create the token: Too many requests. Tried one time. Verdict can have the request, so check that before you try again.",
                1
            )
        );
        assert!(is_service_error(&error) && !can_retry(&error));
    }

    #[test]
    fn a_new_start_is_not_safe_when_the_run_exists() {
        let lost = "Could not reach Verdict to read the run: the request timed out. Tried 9 times in 60 seconds.";
        assert!(can_retry(lost));
        for text in [
            format!("Lost connection while monitoring `run_1`. {lost} The run continues: x"),
            format!("The upload for run run_1 failed. {lost}"),
            format!("{lost} The run is finished. Get its result with x"),
            "Benchmark command cannot be empty.".into(),
            "Run failed: exit 1".into(),
        ] {
            assert!(!can_retry(&text), "{text}");
        }
        assert!(can_retry(
            "The run was interrupted by an infrastructure issue. You were not charged. Run it again."
        ));
    }

    #[test]
    fn a_retry_after_is_obeyed_or_told() {
        let started = Instant::now();
        let mut tries = 0;
        let answer = Retry::fast(Duration::from_secs(5)).run("GET", "/v1/me", || {
            tries += 1;
            if tries == 1 {
                return Err(busy(None, Some(1)));
            }
            Ok(tries)
        });
        assert_eq!(answer, Ok(2));
        assert!(started.elapsed() >= Duration::from_secs(1));

        // The service asks for more time than the policy has.
        let (error, tries) = fail(&Retry::default(), "PUT", "/v1/jobs/r/bundle", || {
            busy(None, Some(600))
        });
        assert_eq!(tries, 1);
        assert!(error.contains("Try again in 600 seconds."), "{error}");
    }

    #[test]
    fn an_upload_that_fails_late_gets_three_tries() {
        let retry = Retry::fast(Duration::ZERO);
        let path = "/v1/jobs/run_1/bundle";
        assert_eq!(fail(&retry, "PUT", path, || network(true)).1, 3);
        assert_eq!(fail(&retry, "GET", "/v1/me", || network(true)).1, 1);
    }

    #[test]
    fn a_signal_stops_the_wait() {
        let signals = Arc::new(AtomicUsize::new(1));
        let retry = Retry::default().stopped_by(Arc::clone(&signals), 1);
        let (error, tries) = fail(&retry, "POST", "/v1/jobs", || network(true));
        assert_eq!((error.as_str(), tries), (STOPPED, 1));
        assert!(!is_network_error(&error));
    }
}
