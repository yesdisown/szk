use clap::{Parser, Subcommand};
use percent_encoding::percent_decode_str;
use reqwest::StatusCode;
use reqwest::blocking::Client;
use reqwest::blocking::multipart::{Form, Part};
use reqwest::header::{ACCEPT, AUTHORIZATION};
use serde::Deserialize;
use serde_json::Value;
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::os::unix::process::parent_id;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use url::Url;

const BASE_URL: &str = "https://szkopul.edu.pl";

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Parser)]
#[command(
    name = "szk",
    version,
    about = "A Simple CLI for Szkopuł",
    long_about = "Submit solutions to Szkopuł from the terminal, wait for the verdict,\nand open the latest submission in your browser.",
    after_help = "Environment:\n  SZK_TOKEN  Szkopuł API token (see README)\n  NO_COLOR   Disable colored output",
    disable_help_subcommand = true,
    arg_required_else_help = true
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Submit a solution and wait for the verdict
    #[command(
        visible_alias = "s",
        long_about = "Submit a solution and wait for the verdict.\nUses the current task, or a task URL passed with -t."
    )]
    Submit(SubmitArgs),

    /// Set the current task for this terminal session
    #[command(
        visible_alias = "t",
        long_about = "Set the current task for this terminal session.\nIt stays set until replaced or until you score 100 points."
    )]
    Task(TaskArgs),

    /// Open the latest submission in the browser
    #[command(visible_alias = "o")]
    Open(OpenArgs),

    /// Print this message
    #[command(visible_alias = "h")]
    Help,
}

#[derive(clap::Args)]
struct SubmitArgs {
    /// Solution file to submit
    #[arg(value_name = "FILE")]
    file: PathBuf,

    /// Task URL
    #[arg(short = 't', long = "task", value_name = "TASK_URL")]
    task: Option<String>,

    /// Check interval
    #[arg(long, value_name = "DURATION", default_value = "100ms", value_parser = parse_duration)]
    interval: Duration,

    /// Maximum wait
    #[arg(long, value_name = "DURATION", default_value = "5m", value_parser = parse_duration)]
    timeout: Duration,
}

#[derive(clap::Args)]
struct TaskArgs {
    /// Task URL
    #[arg(value_name = "TASK_URL")]
    task_url: Option<String>,
}

#[derive(clap::Args)]
struct OpenArgs {
    /// Task URL
    #[arg(short = 't', long = "task", value_name = "TASK_URL")]
    task: Option<String>,
}

#[derive(Debug, Clone)]
struct TaskRef {
    contest: String,
    problem: String,
}

#[derive(Debug, Clone)]
struct Failure {
    message: String,
    exit_code: i32,
    retryable: bool,
}

impl Failure {
    fn usage(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: 2,
            retryable: false,
        }
    }

    fn runtime(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: 1,
            retryable: false,
        }
    }

    fn network(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: 1,
            retryable: true,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Style {
    color: bool,
}

impl Style {
    fn paint(self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn cyan(self, text: &str) -> String {
        self.paint("36", text)
    }

    fn red(self, text: &str) -> String {
        self.paint("31", text)
    }

    fn dim(self, text: &str) -> String {
        self.paint("2", text)
    }
}

#[derive(Clone)]
struct LiveState {
    phase: String,
    show_timer: bool,
}

struct LiveSpinner {
    state: Arc<std::sync::Mutex<LiveState>>,
    stop: Arc<AtomicBool>,
    print_lock: Arc<std::sync::Mutex<()>>,
    handle: Option<JoinHandle<()>>,
}

impl LiveSpinner {
    fn start(phase: String, show_timer: bool, started: Instant, style: Style) -> Self {
        let state = Arc::new(std::sync::Mutex::new(LiveState { phase, show_timer }));
        let stop = Arc::new(AtomicBool::new(false));
        let print_lock = Arc::new(std::sync::Mutex::new(()));

        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        let thread_lock = Arc::clone(&print_lock);

        let handle = thread::spawn(move || {
            let mut frame = 0usize;
            let stdout = io::stdout();
            while !thread_stop.load(Ordering::Relaxed) {
                let (phase, show_timer) = {
                    let guard = thread_state.lock().unwrap();
                    (guard.phase.clone(), guard.show_timer)
                };
                let spinner = style.cyan(SPINNER[frame % SPINNER.len()]);
                let line = if show_timer {
                    let elapsed = format_elapsed(started.elapsed());
                    format!("{spinner} {}", style.dim(&elapsed))
                } else {
                    format!("{spinner} {phase}")
                };
                {
                    let _guard = thread_lock.lock().unwrap();
                    let mut out = stdout.lock();
                    let _ = write!(out, "\r\x1b[2K{line}");
                    let _ = out.flush();
                }
                frame += 1;
                thread::sleep(Duration::from_millis(80));
            }
        });

        Self {
            state,
            stop,
            print_lock,
            handle: Some(handle),
        }
    }

    fn set_phase(&self, phase: &str, show_timer: bool) {
        let mut guard = self.state.lock().unwrap();
        guard.phase = phase.to_string();
        guard.show_timer = show_timer;
    }

    fn line(&self, text: &str) {
        let _guard = self.print_lock.lock().unwrap();
        let mut out = io::stdout().lock();
        let _ = write!(out, "\r\x1b[2K{text}\n");
        let _ = out.flush();
    }

    fn finish(mut self, text: &str) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let mut out = io::stdout().lock();
        let _ = write!(out, "\r\x1b[2K{text}\n");
        let _ = out.flush();
    }

    fn abort(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let mut out = io::stdout().lock();
        let _ = write!(out, "\r\x1b[2K");
        let _ = out.flush();
    }
}

struct Outcome {
    success: bool,
    partial: bool,
    label: String,
}

enum SubmissionState {
    Pending,
    Final(Outcome),
}

struct Ui {
    interactive: bool,
    style: Style,
    started: Instant,
    live: Option<LiveSpinner>,
    pretests_passed_printed: bool,
    pretests_failed_printed: bool,
}

impl Ui {
    fn new(started: Instant) -> Self {
        let tty = io::stdout().is_terminal();
        let term_dumb = env::var("TERM").map(|t| t == "dumb").unwrap_or(false);
        let interactive = tty && !term_dumb;
        let color = interactive && env::var_os("NO_COLOR").is_none();
        Self {
            interactive,
            style: Style { color },
            started,
            live: None,
            pretests_passed_printed: false,
            pretests_failed_printed: false,
        }
    }

    fn hyperlink(&self, url: &str, text: &str) -> String {
        if self.interactive {
            let link_text = self.style.cyan(text);
            format!("\x1b]8;;{url}\x1b\\{link_text}\x1b]8;;\x1b\\")
        } else {
            format!("{text}: {url}")
        }
    }

    fn start_upload(&mut self) {
        if self.interactive {
            let msg = "Submitting…".to_string();
            self.live = Some(LiveSpinner::start(msg, false, self.started, self.style));
        } else {
            println!("Submitting...");
        }
    }

    fn submitted(&mut self, id: &str, url: &str) {
        let line = self.hyperlink(url, &format!("Submission #{id}"));
        if self.interactive {
            if let Some(live) = &self.live {
                live.line(&line);
            }
        } else {
            println!("{line}");
        }
    }

    fn waiting(&mut self) {
        if self.interactive {
            if let Some(live) = &self.live {
                live.set_phase("", true);
            }
        } else {
            println!("Waiting for result...");
        }
    }

    fn announce_pretests(&mut self, passed: bool) {
        if passed {
            if self.pretests_passed_printed {
                return;
            }
            self.pretests_passed_printed = true;
        } else {
            if self.pretests_failed_printed {
                return;
            }
            self.pretests_failed_printed = true;
        }
        let text = if passed {
            "Pretests passed"
        } else {
            "Pretests failed"
        };
        if self.interactive {
            let line = if passed {
                self.style.dim(text)
            } else {
                self.style.red(text)
            };
            if let Some(live) = &self.live {
                live.line(&line);
            }
        } else {
            println!("{text}");
        }
    }

    fn finish(&mut self, outcome: &Outcome) {
        if self.interactive {
            let color = if outcome.success {
                "1;32"
            } else if outcome.partial {
                "1;33"
            } else {
                "1;31"
            };
            let line = self.style.paint(color, &outcome.label);
            if let Some(live) = self.live.take() {
                live.finish(&line);
            }
        } else {
            println!("{}", outcome.label);
        }
    }

    fn fail(&mut self, message: &str) {
        if let Some(live) = self.live.take() {
            live.abort();
        }
        if self.interactive {
            eprintln!("{}", self.style.paint("1;31", &format!("Error: {message}")));
        } else {
            eprintln!("Error: {}", message);
        }
    }
}

#[derive(Deserialize)]
struct SubmissionList {
    #[serde(default)]
    submissions: Vec<ApiSubmission>,
}

#[derive(Deserialize)]
struct ApiSubmission {
    id: Value,
    #[serde(default)]
    score: Option<f64>,
    #[serde(default)]
    status: Option<String>,
}

struct ApiClient {
    http: Client,
    base: Url,
    token: String,
}

impl ApiClient {
    fn new(token: String, base_url: &str) -> Result<Self, Failure> {
        let http = Client::builder()
            .timeout(Duration::from_secs(60))
            .user_agent(format!("szk/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| Failure::runtime(format!("Unexpected response from Szkopuł: {err}")))?;
        let base = Url::parse(base_url)
            .map_err(|err| Failure::runtime(format!("Unexpected response from Szkopuł: {err}")))?;
        Ok(Self { http, base, token })
    }

    fn endpoint(&self, segments: &[&str], trailing_slash: bool) -> Result<Url, Failure> {
        let mut url = self.base.clone();
        let base_display = url.to_string();
        {
            let mut parts = url.path_segments_mut().map_err(|_| {
                Failure::runtime(format!(
                    "Could not reach Szkopuł at {base_display}: invalid base URL"
                ))
            })?;
            parts.clear();
            for segment in segments {
                parts.push(segment);
            }
            if trailing_slash {
                parts.push("");
            }
        }
        Ok(url)
    }

    fn submission_url(&self, task: &TaskRef, id: &str) -> Result<Url, Failure> {
        self.endpoint(&["c", &task.contest, "s", id], true)
    }

    fn submit(&self, task: &TaskRef, filename: &str, data: &[u8]) -> Result<String, Failure> {
        let url = self.endpoint(&["api", "c", &task.contest, "submit", &task.problem], false)?;
        let part = Part::bytes(data.to_vec()).file_name(filename.to_string());
        let form = Form::new().part("file", part);
        let response = self
            .http
            .post(url.clone())
            .header(AUTHORIZATION, format!("Token {}", self.token))
            .header(ACCEPT, "application/json")
            .multipart(form)
            .send()
            .map_err(|err| Failure::network(format!("Could not reach Szkopuł at {url}: {err}")))?;
        let status = response.status();
        let body = response.text().unwrap_or_default();
        if !status.is_success() {
            return Err(map_api_error(status, &body, ErrorContext::Submit));
        }
        let text = body.trim();
        if text.is_empty() {
            return Err(Failure::runtime(
                "Szkopuł returned an empty submission response.",
            ));
        }
        let value: Value = serde_json::from_str(text)
            .map_err(|err| Failure::runtime(format!("Unexpected response from Szkopuł: {err}")))?;
        value_to_id(&value).ok_or_else(|| {
            Failure::runtime("Unexpected response from Szkopuł: missing submission ID.")
        })
    }

    fn list_submissions(&self, task: &TaskRef) -> Result<Vec<ApiSubmission>, Failure> {
        let url = self.endpoint(
            &[
                "api",
                "c",
                &task.contest,
                "problem_submission_list",
                &task.problem,
            ],
            true,
        )?;
        let response = self
            .http
            .get(url.clone())
            .header(AUTHORIZATION, format!("Token {}", self.token))
            .header(ACCEPT, "application/json")
            .send()
            .map_err(|err| Failure::network(format!("Could not reach Szkopuł at {url}: {err}")))?;
        let status = response.status();
        let body = response.text().unwrap_or_default();
        if !status.is_success() {
            let mut failure = map_api_error(status, &body, ErrorContext::List);
            if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
                failure.retryable = true;
            }
            return Err(failure);
        }
        let list: SubmissionList = serde_json::from_str(&body)
            .map_err(|err| Failure::runtime(format!("Could not parse Szkopuł response: {err}")))?;
        Ok(list.submissions)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ErrorContext {
    Submit,
    List,
}

fn map_api_error(status: StatusCode, body: &str, context: ErrorContext) -> Failure {
    let detail = api_error_detail(status, body);
    match status.as_u16() {
        401 => Failure::runtime("Invalid API token. Check SZK_TOKEN."),
        403 => Failure::runtime(format!("Szkopuł denied access: {detail}")),
        400 if context == ErrorContext::Submit => {
            Failure::runtime(format!("Submission rejected: {detail}"))
        }
        _ => Failure::runtime(format!(
            "Request failed: HTTP {}: {detail}",
            status.as_u16()
        )),
    }
}

fn api_error_detail(status: StatusCode, body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        if let Some(detail) = value.get("detail").and_then(Value::as_str) {
            if !detail.is_empty() {
                return detail.to_string();
            }
        }
        let mut messages = Vec::new();
        collect_error_strings(&value, &mut messages);
        if !messages.is_empty() {
            return messages.join(" ");
        }
        if let Ok(pretty) = serde_json::to_string(&value) {
            return pretty;
        }
    }
    let text = body.trim();
    if text.is_empty() {
        status
            .canonical_reason()
            .unwrap_or("unknown error")
            .to_string()
    } else {
        text.to_string()
    }
}

fn collect_error_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_error_strings(item, out);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_error_strings(item, out);
            }
        }
        _ => {}
    }
}

fn value_to_id(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn parse_task_url(input: &str) -> Result<TaskRef, Failure> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err(Failure::usage(
            "Invalid task URL: . Expected /c/<contest>/p/<problem>/.",
        ));
    }
    let path = if raw.contains("://") {
        Url::parse(raw)
            .map_err(|_| {
                Failure::usage(format!(
                    "Invalid task URL: {input}. Expected /c/<contest>/p/<problem>/."
                ))
            })?
            .path()
            .to_string()
    } else {
        raw.split(['?', '#']).next().unwrap_or("").to_string()
    };
    let parts: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();

    if parts.len() >= 2 && parts[0] == "problemset" && parts[1] == "problem" {
        return Err(Failure::usage(
            "Problemset task URLs are not supported yet. Use a contest task link: /c/<contest>/p/<problem>/.",
        ));
    }
    if parts.len() >= 4 && parts[0] == "c" && parts[2] == "p" {
        let contest = percent_decode_str(parts[1])
            .decode_utf8()
            .map(|s| s.to_string())
            .map_err(|_| {
                Failure::usage(format!(
                    "Invalid task URL: {input}. Expected /c/<contest>/p/<problem>/."
                ))
            })?;
        let problem = percent_decode_str(parts[3])
            .decode_utf8()
            .map(|s| s.to_string())
            .map_err(|_| {
                Failure::usage(format!(
                    "Invalid task URL: {input}. Expected /c/<contest>/p/<problem>/."
                ))
            })?;
        if !contest.is_empty() && !problem.is_empty() {
            return Ok(TaskRef { contest, problem });
        }
    }
    Err(Failure::usage(format!(
        "Invalid task URL: {input}. Expected /c/<contest>/p/<problem>/."
    )))
}

fn session_dir() -> PathBuf {
    let base = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(env::temp_dir);
    base.join("szk")
}

fn session_task_path() -> PathBuf {
    session_dir().join(format!("task-{}", parent_id()))
}

fn state_dir() -> PathBuf {
    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .unwrap_or_else(env::temp_dir);
    base.join("szk")
}

fn session_last_submission_path() -> PathBuf {
    state_dir().join("last-submission")
}

fn read_current_task() -> Option<TaskRef> {
    let content = fs::read_to_string(session_task_path()).ok()?;
    let mut lines = content.lines();
    let contest = lines.next()?.trim();
    let problem = lines.next()?.trim();
    if contest.is_empty() || problem.is_empty() {
        return None;
    }
    Some(TaskRef {
        contest: contest.to_string(),
        problem: problem.to_string(),
    })
}

fn save_current_task(task: &TaskRef) -> io::Result<()> {
    let path = session_task_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, format!("{}\n{}\n", task.contest, task.problem))
}

fn clear_current_task_if(task: &TaskRef) {
    if let Some(current) = read_current_task() {
        if current.contest == task.contest && current.problem == task.problem {
            let _ = fs::remove_file(session_task_path());
        }
    }
}

fn save_last_submission(url: &str) -> io::Result<()> {
    let path = session_last_submission_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, format!("{url}\n"))
}

fn read_last_submission() -> Option<String> {
    let legacy_global = session_dir().join("last-submission");
    let legacy_pid = session_dir().join(format!("last-{}", parent_id()));
    let content = fs::read_to_string(session_last_submission_path())
        .or_else(|_| fs::read_to_string(legacy_global))
        .or_else(|_| fs::read_to_string(legacy_pid))
        .ok()?;
    let url = content.trim();
    if url.is_empty() {
        None
    } else {
        Some(url.to_string())
    }
}

fn execute_task(args: TaskArgs) -> Result<(), Failure> {
    if let Some(url) = args.task_url.as_deref() {
        let task = parse_task_url(url)?;
        save_current_task(&task)
            .map_err(|err| Failure::runtime(format!("Could not save current task: {err}")))?;
    }
    Ok(())
}

fn parse_duration(raw: &str) -> Result<Duration, String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err("invalid duration: use e.g. 500ms, 1.5s, 30s, 5m, 1h".to_string());
    }
    let split = value
        .find(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
        .unwrap_or(value.len());
    let number_text = &value[..split];
    let unit = value[split..].trim();
    let number: f64 = number_text
        .parse()
        .map_err(|_| "invalid duration: use e.g. 500ms, 1.5s, 30s, 5m, 1h".to_string())?;
    if !number.is_finite() || number <= 0.0 {
        return Err("invalid duration: use e.g. 500ms, 1.5s, 30s, 5m, 1h".to_string());
    }
    let secs = match unit {
        "ms" => number / 1000.0,
        "s" => number,
        "m" => number * 60.0,
        "h" => number * 3600.0,
        _ => return Err("invalid duration: use e.g. 500ms, 1.5s, 30s, 5m, 1h".to_string()),
    };
    if !secs.is_finite() || secs <= 0.0 || secs > 7.0 * 24.0 * 3600.0 {
        return Err("invalid duration: use e.g. 500ms, 1.5s, 30s, 5m, 1h".to_string());
    }
    Ok(Duration::from_secs_f64(secs))
}

fn format_elapsed(duration: Duration) -> String {
    let total = duration.as_secs();
    format!("{}:{:02}", total / 60, total % 60)
}

fn format_timeout(duration: Duration) -> String {
    let secs = duration.as_secs_f64();
    if (secs % 60.0).abs() < 1e-9 && secs >= 60.0 {
        format!("{}m", (secs / 60.0) as u64)
    } else if (secs.fract()).abs() < 1e-9 {
        format!("{}s", secs as u64)
    } else {
        format!("{secs:.1}s")
    }
}

fn format_score(score: f64) -> String {
    if (score.fract()).abs() < 1e-9 {
        format!("{}", score.trunc() as i64)
    } else {
        format!("{score:.2}")
    }
}

fn status_label(code: &str) -> &'static str {
    match code {
        "?" => "Waiting",
        "INI" => "Pretests running",
        "INI_OK" => "Pretests passed",
        "INI_ERR" => "Pretests failed",
        "OK" | "OK100" => "Accepted",
        "OK0" => "Ok (0%)",
        "OK25" => "Ok (25%)",
        "OK50" => "Ok (50%)",
        "OK75" => "Ok (75%)",
        "WA" => "Wrong answer",
        "CE" => "Compilation error",
        "TLE" => "Time limit exceeded",
        "MLE" => "Memory limit exceeded",
        "OLE" => "Output limit exceeded",
        "RE" => "Runtime error",
        "RV" => "Verification error",
        "SE" => "Judge error",
        "IGN" => "Ignored",
        "FAILED" => "Judge failure",
        _ => "Unknown status",
    }
}

fn evaluate_submission(submission: &ApiSubmission) -> SubmissionState {
    let code = submission
        .status
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    if let Some(score) = submission.score {
        return SubmissionState::Final(Outcome {
            success: score >= 100.0,
            partial: score > 0.0 && score < 100.0,
            label: format!("Verdict: {} pts", format_score(score)),
        });
    }
    match code.as_str() {
        "?" | "INI" | "INI_OK" | "INI_ERR" | "" => SubmissionState::Pending,
        "CE" => SubmissionState::Final(Outcome {
            success: false,
            partial: false,
            label: "Verdict: Compilation error".to_string(),
        }),
        "SE" => SubmissionState::Final(Outcome {
            success: false,
            partial: false,
            label: "Verdict: Judge error".to_string(),
        }),
        other => SubmissionState::Final(Outcome {
            success: false,
            partial: false,
            label: format!("Verdict: {}", status_label(other)),
        }),
    }
}

fn pretests_result(code: &str) -> Option<bool> {
    match code {
        "INI_OK" | "OK" | "OK100" => Some(true),
        "INI_ERR" => Some(false),
        _ => None,
    }
}

fn poll_until_final(
    client: &ApiClient,
    task: &TaskRef,
    submission_id: &str,
    submission_url: &str,
    interval: Duration,
    timeout: Duration,
    deadline: Instant,
    ui: &mut Ui,
) -> Result<Outcome, Failure> {
    loop {
        if Instant::now() >= deadline {
            return Err(Failure::runtime(format!(
                "Timed out after {}. Submission #{}: {}",
                format_timeout(timeout),
                submission_id,
                submission_url
            )));
        }
        match client.list_submissions(task) {
            Ok(submissions) => {
                let found = submissions
                    .iter()
                    .find(|sub| value_to_id(&sub.id).as_deref() == Some(submission_id));
                match found {
                    Some(submission) => {
                        let code = submission
                            .status
                            .as_deref()
                            .unwrap_or("")
                            .trim()
                            .to_ascii_uppercase();
                        if let Some(passed) = pretests_result(&code) {
                            ui.announce_pretests(passed);
                        }
                        if let SubmissionState::Final(outcome) = evaluate_submission(submission) {
                            return Ok(outcome);
                        }
                    }
                    None => {
                        return Err(Failure::runtime(format!(
                            "Submission #{} not found in recent submissions.",
                            submission_id
                        )));
                    }
                }
            }
            Err(failure) => {
                if !failure.retryable {
                    return Err(failure);
                }
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            continue;
        }
        thread::sleep(interval.min(remaining));
    }
}

fn resolve_task(url: Option<&str>) -> Result<TaskRef, Failure> {
    match url {
        Some(url) => parse_task_url(url),
        None => read_current_task()
            .ok_or_else(|| Failure::usage("No current task. Use `szk t <url>` or `-t <url>`.")),
    }
}

fn require_token() -> Result<String, Failure> {
    env::var("SZK_TOKEN")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            Failure::runtime("SZK_TOKEN is not set. Set it to your Szkopuł API token (see README).")
        })
}

fn fetch_latest_submission_url(task: &TaskRef) -> Result<String, Failure> {
    let token = require_token()?;
    let client = ApiClient::new(token, BASE_URL)?;
    let submissions = client.list_submissions(task)?;
    let latest = submissions.first().ok_or_else(|| {
        Failure::runtime(format!(
            "No submissions found for {}/{}.",
            task.contest, task.problem
        ))
    })?;
    let id = value_to_id(&latest.id).ok_or_else(|| {
        Failure::runtime("Unexpected response from Szkopuł: missing submission ID.")
    })?;
    Ok(client.submission_url(task, &id)?.to_string())
}

fn execute_open(args: OpenArgs) -> Result<(), Failure> {
    let url = match args.task.as_deref() {
        Some(url) => fetch_latest_submission_url(&parse_task_url(url)?)?,
        None => match read_last_submission() {
            Some(url) => url,
            None => match read_current_task() {
                Some(task) => fetch_latest_submission_url(&task)?,
                None => return Err(Failure::runtime("No submission found.")),
            },
        },
    };
    Command::new("xdg-open")
        .arg(&url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| Failure::runtime(format!("Could not open browser: {err}")))?;
    Ok(())
}

fn execute_submit(args: SubmitArgs, ui: &mut Ui) -> Result<bool, Failure> {
    let task = resolve_task(args.task.as_deref())?;
    let metadata = fs::metadata(&args.file)
        .map_err(|_| Failure::usage(format!("Solution file not found: {}", args.file.display())))?;
    if metadata.is_dir() {
        return Err(Failure::usage(format!(
            "Solution path is a directory: {}",
            args.file.display()
        )));
    }
    if metadata.len() == 0 {
        return Err(Failure::usage(format!(
            "Solution file is empty: {}",
            args.file.display()
        )));
    }
    let data = fs::read(&args.file).map_err(|err| {
        Failure::usage(format!(
            "Could not read solution file {}: {err}",
            args.file.display()
        ))
    })?;
    let filename = args
        .file
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("solution")
        .to_string();
    let token = require_token()?;

    ui.start_upload();
    let client = ApiClient::new(token, BASE_URL)?;
    let submission_id = client.submit(&task, &filename, &data)?;
    let submission_url = client.submission_url(&task, &submission_id)?;
    let submission_url = submission_url.as_str().to_string();
    let _ = save_last_submission(&submission_url);
    ui.submitted(&submission_id, &submission_url);
    ui.waiting();

    let timeout = args.timeout;
    let deadline = Instant::now() + timeout;
    let outcome = poll_until_final(
        &client,
        &task,
        &submission_id,
        &submission_url,
        args.interval,
        timeout,
        deadline,
        ui,
    )?;
    ui.finish(&outcome);
    if outcome.success {
        clear_current_task_if(&task);
    }
    Ok(outcome.success)
}

const HELP_MAIN: &str = concat!(
    "szk ",
    env!("CARGO_PKG_VERSION"),
    "
A Simple CLI for Szkopuł

USAGE:
    szk <COMMAND> [OPTIONS]

COMMANDS:
    submit, s <FILE> [-t <URL>]  Submit a solution
    task, t <URL>                Set the current task
    open, o [-t <URL>]           Open the latest submission
    help, h                      Print this message

OPTIONS:
    -t, --task <URL>       Task URL (for submit and open)
        --interval <TIME>  Polling interval, e.g. 100ms, 5s [default: 100ms]
        --timeout <TIME>   Maximum wait, e.g. 5s, 5m [default: 5m]
    -h, --help             Print help
    -V, --version          Print version

EXAMPLES:
    szk t https://szkopul.edu.pl/c/<contest>/p/<problem>/
    szk s main.cpp
    szk s main.cpp -t https://szkopul.edu.pl/c/<contest>/p/<problem>/

ENVIRONMENT:
    SZK_TOKEN              Szkopuł API token
"
);

const HELP_SUBMIT: &str = "\
Submit a solution and wait for the verdict

USAGE:
    szk submit <FILE> [-t <URL>] [--interval <TIME>] [--timeout <TIME>]
    szk s <FILE> [-t <URL>] [--interval <TIME>] [--timeout <TIME>]

ARGS:
    <FILE>    Solution file to submit

OPTIONS:
    -t, --task <URL>       Task URL (defaults to current task)
        --interval <TIME>  Polling interval, e.g. 100ms, 5s [default: 100ms]
        --timeout <TIME>   Maximum wait, e.g. 5s, 5m [default: 5m]
    -h, --help             Print help
";

const HELP_TASK: &str = "\
Set the current task for this terminal session

USAGE:
    szk task <URL>
    szk t <URL>

ARGS:
    <URL>    Contest task URL

The task stays active until replaced or until you score 100 points.
";

const HELP_OPEN: &str = "\
Open the latest submission in the browser

USAGE:
    szk open [-t <URL>]
    szk o [-t <URL>]

OPTIONS:
    -t, --task <URL>    Task URL (defaults to last submission)
    -h, --help          Print help
";

fn command_help(name: &str) -> Option<&'static str> {
    match name {
        "submit" | "s" => Some(HELP_SUBMIT),
        "task" | "t" => Some(HELP_TASK),
        "open" | "o" => Some(HELP_OPEN),
        "help" | "h" => Some(HELP_MAIN),
        _ => None,
    }
}

fn handle_help() -> Option<i32> {
    let args: Vec<String> = env::args().skip(1).collect();
    let is_help_flag = |arg: &str| arg == "-h" || arg == "--help";

    if args.is_empty()
        || (args.len() == 1 && (args[0] == "help" || args[0] == "h" || is_help_flag(&args[0])))
    {
        print!("{HELP_MAIN}");
        return Some(0);
    }
    if args.len() == 2 && is_help_flag(&args[1]) {
        if let Some(text) = command_help(&args[0]) {
            print!("{text}");
            return Some(0);
        }
    }
    None
}

fn main() {
    if let Some(code) = handle_help() {
        std::process::exit(code);
    }
    let cli = Cli::parse();
    let code = match cli.command {
        Commands::Submit(args) => {
            let started = Instant::now();
            let mut ui = Ui::new(started);
            match execute_submit(args, &mut ui) {
                Ok(true) => 0,
                Ok(false) => 1,
                Err(failure) => {
                    ui.fail(&failure.message);
                    failure.exit_code
                }
            }
        }
        Commands::Task(args) => match execute_task(args) {
            Ok(()) => 0,
            Err(failure) => {
                eprintln!("Error: {}", failure.message);
                failure.exit_code
            }
        },
        Commands::Open(args) => match execute_open(args) {
            Ok(()) => 0,
            Err(failure) => {
                eprintln!("Error: {}", failure.message);
                failure.exit_code
            }
        },
        Commands::Help => {
            print!("{HELP_MAIN}");
            0
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn sub(status: &str, score: Option<f64>) -> ApiSubmission {
        ApiSubmission {
            id: Value::from(777),
            score,
            status: Some(status.to_string()),
        }
    }

    #[test]
    fn parses_task_urls() {
        let valid = [
            (
                "https://szkopul.edu.pl/c/sp221-klasa-7-202627/p/par/",
                "sp221-klasa-7-202627",
                "par",
            ),
            ("https://szkopul.edu.pl/c/demo/p/a?x=1#frag", "demo", "a"),
            ("/c/demo/p/a/", "demo", "a"),
            ("https://szkopul.edu.pl/c/demo/p/a/statement/", "demo", "a"),
        ];
        for (input, contest, problem) in valid {
            let task =
                parse_task_url(input).unwrap_or_else(|err| panic!("{input}: {}", err.message));
            assert_eq!(task.contest, contest);
            assert_eq!(task.problem, problem);
        }
        for invalid in [
            "",
            "https://szkopul.edu.pl/",
            "https://szkopul.edu.pl/c/demo/",
        ] {
            assert!(parse_task_url(invalid).is_err());
        }
        let err =
            parse_task_url("https://szkopul.edu.pl/problemset/problem/abc/site/").unwrap_err();
        assert!(err.message.contains("Problemset task URLs"));
    }

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("1.5s").unwrap(), Duration::from_millis(1500));
        assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        for invalid in ["", "0", "abc", "5x", "-2s"] {
            assert!(parse_duration(invalid).is_err());
        }
    }

    #[test]
    fn formats_times_and_scores() {
        assert_eq!(format_elapsed(Duration::from_secs(3)), "0:03");
        assert_eq!(format_elapsed(Duration::from_secs(65)), "1:05");
        assert_eq!(format_timeout(Duration::from_secs(300)), "5m");
        assert_eq!(format_score(100.0), "100");
        assert_eq!(format_score(62.5), "62.50");
    }

    #[test]
    fn evaluates_submission_states() {
        assert!(matches!(
            evaluate_submission(&sub("?", None)),
            SubmissionState::Pending
        ));
        assert!(matches!(
            evaluate_submission(&sub("INI_OK", None)),
            SubmissionState::Pending
        ));
        match evaluate_submission(&sub("INI_OK", Some(100.0))) {
            SubmissionState::Final(outcome) => {
                assert!(outcome.success);
                assert_eq!(outcome.label, "Verdict: 100 pts");
            }
            _ => panic!("expected final accepted"),
        }
        match evaluate_submission(&sub("INI_OK", Some(62.5))) {
            SubmissionState::Final(outcome) => {
                assert!(!outcome.success);
                assert_eq!(outcome.label, "Verdict: 62.50 pts");
            }
            _ => panic!("expected final not accepted"),
        }
        match evaluate_submission(&sub("CE", None)) {
            SubmissionState::Final(outcome) => {
                assert_eq!(outcome.label, "Verdict: Compilation error")
            }
            _ => panic!("expected final compilation error"),
        }
    }

    struct MockServer {
        addr: std::net::SocketAddr,
        handle: Option<JoinHandle<()>>,
        stop: Arc<AtomicBool>,
        captured: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl MockServer {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
            let captured_thread = Arc::clone(&captured);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_thread = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                let mut poll_count = 0;
                while !stop_thread.load(Ordering::Relaxed) {
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        Err(_) => return,
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut buf = Vec::new();
                    let mut temp = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = stream.read(&mut temp).unwrap();
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&temp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let lower = line.to_ascii_lowercase();
                            lower
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_length {
                        let n = stream.read(&mut temp).unwrap();
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&temp[..n]);
                    }
                    captured_thread.lock().unwrap().push(headers.clone());
                    let first_line = headers.lines().next().unwrap_or("");
                    let (body, content_type) = if first_line
                        .starts_with("POST /api/c/demo/submit/par ")
                    {
                        let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
                        captured_thread.lock().unwrap().push(body);
                        (String::from("777"), "application/json")
                    } else if first_line
                        .starts_with("GET /api/c/demo/problem_submission_list/par/ ")
                    {
                        poll_count += 1;
                        let (status, score) = match poll_count {
                            1 => ("?", Value::Null),
                            2 => ("INI_OK", Value::Null),
                            _ => ("INI_OK", Value::from(100)),
                        };
                        let body = format!(
                            "{{\"submissions\":[{{\"id\":777,\"date\":\"2026-12-29T10:00:00Z\",\"score\":{score},\"status\":\"{status}\"}}]}}"
                        );
                        (body, "application/json")
                    } else {
                        (
                            String::from("{\"detail\":\"not found\"}"),
                            "application/json",
                        )
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });
            Self {
                addr,
                handle: Some(handle),
                stop,
                captured,
            }
        }

        fn base_url(&self) -> String {
            format!("http://{}", self.addr)
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn submits_and_polls_until_final_score() {
        let server = MockServer::start();
        let client = ApiClient::new("secret-token".to_string(), &server.base_url()).unwrap();
        let task = TaskRef {
            contest: "demo".to_string(),
            problem: "par".to_string(),
        };
        let id = client
            .submit(&task, "main.cpp", b"int main(){return 0;}")
            .unwrap();
        assert_eq!(id, "777");
        {
            let captured = server.captured.lock().unwrap();
            let headers = &captured[0];
            assert!(
                headers.contains("authorization: Token secret-token")
                    || headers.contains("Authorization: Token secret-token")
            );
            assert!(captured[1].contains("main.cpp"));
            assert!(captured[1].contains("int main(){return 0;}"));
        }
        let url = client.submission_url(&task, &id).unwrap().to_string();
        let started = Instant::now();
        let mut ui = Ui::new(started);
        let outcome = poll_until_final(
            &client,
            &task,
            &id,
            &url,
            Duration::from_millis(10),
            Duration::from_secs(3),
            Instant::now() + Duration::from_secs(3),
            &mut ui,
        )
        .unwrap();
        assert!(outcome.success);
        assert_eq!(outcome.label, "Verdict: 100 pts");
    }
}
