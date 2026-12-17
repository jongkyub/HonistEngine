//! The `honist` binary as a child process, with its settings in the child's environment and
//! nothing else there, and every line it writes kept for the test to read.

use std::ffi::OsStr;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// The variable that names another `honist` binary to run, which `tests/mutate.py` points at
/// the binary of each wrong version.
const BINARY_VAR: &str = "HONIST_BIN";

/// The binary under test: the one `HONIST_BIN` names, or the one cargo built with these tests.
fn binary() -> String {
    std::env::var(BINARY_VAR).unwrap_or_else(|_| env!("CARGO_BIN_EXE_honist").to_owned())
}

/// The longest a command that ends on its own, such as a refused start, may take: every provider
/// call ends within 2 seconds and every database connection attempt within 5.
pub const COMMAND_LIMIT: Duration = Duration::from_secs(30);

/// The message of the event `honist run` writes once it listens.
pub const LISTENING: &str = "listening";

#[derive(Default)]
struct Output {
    /// Every line of both streams, in the order the test read them.
    lines: Mutex<Vec<String>>,
    /// The lines of standard output only.
    stdout: Mutex<Vec<String>>,
    /// The lines of standard error only.
    stderr: Mutex<Vec<String>>,
    changed: Notify,
}

pub struct Engine {
    child: Child,
    pid: u32,
    output: Arc<Output>,
    readers: Vec<JoinHandle<()>>,
}

impl Engine {
    pub fn spawn(args: &[impl AsRef<OsStr>], env: &[(String, String)]) -> Self {
        Self::spawn_with_stdout(args, env, Stdio::piped())
    }

    /// Starts `honist` with `stdout` as its standard output; the test reads that stream only when
    /// it is a pipe to the test.
    fn spawn_with_stdout(
        args: &[impl AsRef<OsStr>],
        env: &[(String, String)],
        stdout: Stdio,
    ) -> Self {
        let mut command = Command::new(binary());
        command.args(args);
        Self::spawn_command(command, env, stdout)
    }

    /// Starts `command` with `env` alone and `stdout` as its standard output.
    fn spawn_command(mut command: Command, env: &[(String, String)], stdout: Stdio) -> Self {
        let mut child = command
            .env_clear()
            .envs(env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::piped())
            // Dropping the `Engine` stops this child by its PID.
            .kill_on_drop(true)
            .spawn()
            .expect("start honist");
        let pid = child.id().expect("pid");
        let output = Arc::new(Output::default());
        let mut readers = vec![read_lines(
            child.stderr.take().expect("stderr"),
            Arc::clone(&output),
            false,
        )];
        if let Some(stdout) = child.stdout.take() {
            readers.push(read_lines(stdout, Arc::clone(&output), true));
        }
        Self {
            child,
            pid,
            output,
            readers,
        }
    }

    /// Every line the child wrote so far, on standard output or standard error.
    pub fn lines(&self) -> Vec<String> {
        self.output.lines.lock().expect("lines").clone()
    }

    /// Every line the child wrote so far on standard output.
    pub fn stdout(&self) -> Vec<String> {
        self.output.stdout.lock().expect("stdout").clone()
    }

    /// Every line the child wrote so far on standard error, its log.
    pub fn stderr(&self) -> Vec<String> {
        self.output.stderr.lock().expect("stderr").clone()
    }

    /// Every line that is a JSON event.
    pub fn events(&self) -> Vec<Value> {
        events_of(&self.lines())
    }

    /// The events whose `alert` field is `alert`.
    pub fn alerts(&self, alert: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|event| field(event, "alert") == alert)
            .collect()
    }

    /// Waits until the child has written an event `matches` picks, and returns it.
    pub async fn wait_for(&self, limit: Duration, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + limit;
        loop {
            let changed = self.output.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(event) = self.events().into_iter().find(&matches) {
                return event;
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                panic!(
                    "no such event within {limit:?}; the child wrote:\n{}",
                    self.lines().join("\n")
                );
            }
        }
    }

    /// Waits for an event whose message is `message`.
    pub async fn wait_message(&self, limit: Duration, message: &str) -> Value {
        self.wait_for(limit, |event| field(event, "message") == message)
            .await
    }

    /// Waits for the `alert` alert.
    pub async fn wait_alert(&self, limit: Duration, alert: &str) -> Value {
        self.wait_for(limit, |event| field(event, "alert") == alert)
            .await
    }

    /// The address the engine listens on, from its `listening` event.
    pub async fn address(&self) -> String {
        let event = self.wait_message(COMMAND_LIMIT, LISTENING).await;
        field(&event, "address").to_owned()
    }

    /// Sends `signal` (`TERM`, `INT`) to the child, by its PID.
    pub fn signal(&self, signal: &str) {
        let status = std::process::Command::new("kill")
            .args(["-s", signal, &self.pid.to_string()])
            .status()
            .expect("kill");
        assert!(status.success(), "kill -s {signal} {}", self.pid);
    }

    /// Waits until the child exits and has closed its output.
    pub async fn exit(&mut self, limit: Duration) -> ExitStatus {
        let status = tokio::time::timeout(limit, self.child.wait())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "honist did not exit within {limit:?}; it wrote:\n{}",
                    self.lines().join("\n")
                )
            })
            .expect("wait");
        self.read_to_end().await;
        status
    }

    /// Waits until the child exits, and returns its status, or until it writes its `listening`
    /// event, and returns `None`: `honist run` listens once every start check has passed, and
    /// then runs until a signal stops it.
    pub async fn exit_unless_it_listens(&mut self, limit: Duration) -> Option<ExitStatus> {
        let output = Arc::clone(&self.output);
        let listens = async move {
            loop {
                let changed = output.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if events_of(&output.lines.lock().expect("lines"))
                    .iter()
                    .any(|event| field(event, "message") == LISTENING)
                {
                    return;
                }
                changed.await;
            }
        };
        let ended = tokio::time::timeout(limit, async {
            tokio::select! {
                status = self.child.wait() => Some(status.expect("wait")),
                () = listens => None,
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "honist neither exited nor listened within {limit:?}; it wrote:\n{}",
                self.lines().join("\n")
            )
        });
        if ended.is_some() {
            self.read_to_end().await;
        }
        ended
    }

    /// Waits until the child has closed its output and every line of it is kept.
    async fn read_to_end(&mut self) {
        for reader in self.readers.drain(..) {
            reader.await.expect("output reader");
        }
    }

    pub fn has_exited(&mut self) -> bool {
        self.child.try_wait().expect("try_wait").is_some()
    }
}

fn read_lines(
    stream: impl AsyncRead + Unpin + Send + 'static,
    output: Arc<Output>,
    is_stdout: bool,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let stream = if is_stdout {
                &output.stdout
            } else {
                &output.stderr
            };
            stream.lock().expect("stream").push(line.clone());
            output.lines.lock().expect("lines").push(line);
            output.changed.notify_waiters();
        }
    })
}

/// The lines that are JSON events.
fn events_of(lines: &[String]) -> Vec<Value> {
    lines
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// A field of a JSON event, or `""`.
pub fn field<'a>(event: &'a Value, name: &str) -> &'a str {
    event["fields"][name].as_str().unwrap_or_default()
}

/// The shell that starts `honist` with its standard output closed (`>&-`): `$0` is the binary.
const SHELL: &str = "/bin/sh";
const EXEC_WITH_STDOUT_SHUT: &str = "exec \"$0\" \"$@\" >&-";

/// Runs `honist` with `args` until it exits on its own, with its standard output closed (`>&-`),
/// in whose place Rust's runtime opens the null device before `main`.
pub async fn run_to_end_with_stdout_shut(
    args: &[impl AsRef<OsStr>],
    env: &[(String, String)],
) -> (ExitStatus, Engine) {
    let mut command = Command::new(SHELL);
    command
        .arg("-c")
        .arg(EXEC_WITH_STDOUT_SHUT)
        .arg(binary())
        .args(args);
    let mut engine = Engine::spawn_command(command, env, Stdio::null());
    let status = engine.exit(COMMAND_LIMIT).await;
    (status, engine)
}

/// Runs `honist` with `args` until it exits on its own, with `stdout` as its standard output, such
/// as the null device or a file.
pub async fn run_to_end_with_stdout(
    args: &[impl AsRef<OsStr>],
    env: &[(String, String)],
    stdout: Stdio,
) -> (ExitStatus, Engine) {
    let mut engine = Engine::spawn_with_stdout(args, env, stdout);
    let status = engine.exit(COMMAND_LIMIT).await;
    (status, engine)
}

/// Runs `honist` with `args` until it exits on its own, with a standard output whose reading end
/// is closed before the command starts, so every write to it fails.
pub async fn run_to_end_with_stdout_closed(
    args: &[impl AsRef<OsStr>],
    env: &[(String, String)],
) -> (ExitStatus, Engine) {
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    let mut engine = Engine::spawn_with_stdout(args, env, Stdio::from(writer));
    let status = engine.exit(COMMAND_LIMIT).await;
    (status, engine)
}

/// Runs `honist` with `args` until it exits on its own.
pub async fn run_to_end(
    args: &[impl AsRef<OsStr>],
    env: &[(String, String)],
) -> (ExitStatus, Engine) {
    let mut engine = Engine::spawn(args, env);
    let status = engine.exit(COMMAND_LIMIT).await;
    (status, engine)
}
